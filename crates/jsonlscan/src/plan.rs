//! A query compiled for execution: the fields to extract, predicates on extracted values,
//! and the byte prefilter that skips lines without parsing them.

use std::borrow::Cow;
use std::cmp::Ordering;

use memchr::memmem::Finder;
use sonic_rs::{LazyValue, PointerNode, PointerTree};

use crate::error::SpecError;
use crate::path::{FieldPath, Segment};
use crate::query::{Expr, Predicate};
use crate::value::{Val, ValRef, Value, ValueType, compare};

/// The fields a query reads, each at a slot of the per-line value list.
pub(crate) struct Fields {
    paths: Vec<FieldPath>,
    /// The paths as sonic-rs pointers, for looking them up one by one.
    pointers: Vec<Vec<PointerNode>>,
    tree: PointerTree,
}

/// A node of the path trie used to check that no position is used both as an object key and
/// as an array index (sonic-rs's tree can't hold both).
#[derive(Default)]
struct TrieNode {
    keys: Vec<(String, TrieNode)>,
    indices: Vec<(usize, TrieNode)>,
}

impl TrieNode {
    fn insert(&mut self, segments: &[Segment], path: &FieldPath) -> Result<(), SpecError> {
        let Some((first, rest)) = segments.split_first() else {
            return Ok(());
        };
        let child = match first {
            Segment::Key(key) => {
                if !self.indices.is_empty() {
                    return Err(conflict(path));
                }
                if let Some(pos) = self.keys.iter().position(|(k, _)| k == key) {
                    &mut self.keys[pos].1
                } else {
                    self.keys.push((key.clone(), Self::default()));
                    &mut self.keys.last_mut().expect("just pushed").1
                }
            }
            Segment::Index(index) => {
                if !self.keys.is_empty() {
                    return Err(conflict(path));
                }
                if let Some(pos) = self.indices.iter().position(|(i, _)| i == index) {
                    &mut self.indices[pos].1
                } else {
                    self.indices.push((*index, Self::default()));
                    &mut self.indices.last_mut().expect("just pushed").1
                }
            }
        };
        child.insert(rest, path)
    }
}

fn conflict(path: &FieldPath) -> SpecError {
    SpecError::new(format!(
        "field {path}: one query can't use the same position both as an object key and as an array index"
    ))
}

impl Fields {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            pointers: Vec::new(),
            tree: PointerTree::new(),
        }
    }

    /// The slot of `path`, adding it if new.
    fn slot(&mut self, path: &FieldPath) -> usize {
        if let Some(pos) = self.paths.iter().position(|p| p == path) {
            return pos;
        }
        self.paths.push(path.clone());
        self.paths.len() - 1
    }

    fn build(mut self) -> Result<Self, SpecError> {
        let mut trie = TrieNode::default();
        for path in &self.paths {
            trie.insert(path.segments(), path)?;
        }
        self.pointers = self
            .paths
            .iter()
            .map(|path| {
                path.segments()
                    .iter()
                    .map(|s| match s {
                        Segment::Key(k) => PointerNode::Key(k.clone().into()),
                        Segment::Index(i) => PointerNode::Index(*i),
                    })
                    .collect()
            })
            .collect();
        let mut tree = PointerTree::new();
        for nodes in &self.pointers {
            tree.add_path(nodes.iter());
        }
        self.tree = tree;
        Ok(self)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Extract the fields of a line. `None` when the line isn't valid JSON.
    pub(crate) fn extract<'a>(&self, line: &'a [u8]) -> Option<Vec<Option<LazyValue<'a>>>> {
        match sonic_rs::get_many(line, &self.tree) {
            Ok(values) => Some(values),
            // `get_many` also fails when a path runs into the wrong type (a key looked up in a
            // string, array or null, or a line that isn't an object), not only on invalid
            // JSON. Tell the two apart, then look the paths up one by one: a mismatch is a
            // missing value.
            Err(_) => {
                sonic_rs::from_slice::<serde::de::IgnoredAny>(line).ok()?;
                Some(
                    self.pointers
                        .iter()
                        .map(|nodes| sonic_rs::get(line, nodes.iter()).ok())
                        .collect(),
                )
            }
        }
    }
}

/// A compiled expression.
#[derive(Debug, Clone)]
pub(crate) enum CExpr {
    Slot(usize),
    File,
    Line,
    Offset,
    Raw,
    Slice {
        expr: Box<CExpr>,
        start: usize,
        end: Option<usize>,
    },
}

/// A compiled predicate.
#[derive(Debug, Clone)]
pub(crate) enum CPred {
    Cmp {
        expr: CExpr,
        value: Val,
        accept: fn(Ordering) -> bool,
    },
    In {
        expr: CExpr,
        values: Vec<Val>,
    },
    Exists(CExpr),
    IsType(CExpr, ValueType),
    Contains(CExpr, String),
    StartsWith(CExpr, String),
    EndsWith(CExpr, String),
    And(Vec<CPred>),
    Or(Vec<CPred>),
    Not(Box<CPred>),
    LineContains(Box<Finder<'static>>),
}

/// What is known about the line being evaluated.
pub(crate) struct LineCtx<'a> {
    pub line: &'a [u8],
    pub file: u32,
    /// 1-based; 0 when the query doesn't use line numbers.
    pub line_no: u64,
    pub offset: u64,
    pub slots: &'a [Option<ValRef<'a>>],
}

impl LineCtx<'_> {
    fn raw(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(self.line)
    }
}

impl CExpr {
    pub(crate) fn eval<'a>(&self, ctx: &'a LineCtx<'a>) -> Option<ValRef<'a>> {
        match self {
            Self::Slot(i) => ctx.slots[*i].clone(),
            Self::File => Some(ValRef::File(ctx.file)),
            Self::Line => Some(ValRef::Int(i64::try_from(ctx.line_no).unwrap_or(i64::MAX))),
            Self::Offset => Some(ValRef::Int(i64::try_from(ctx.offset).unwrap_or(i64::MAX))),
            Self::Raw => Some(ValRef::Str(ctx.raw())),
            Self::Slice { expr, start, end } => {
                let value = expr.eval(ctx)?;
                let ValRef::Str(text) = value else {
                    return None;
                };
                Some(ValRef::Str(slice_chars(text, *start, *end)))
            }
        }
    }
}

/// Characters `start..end` (clamped to the string).
fn slice_chars(text: Cow<'_, str>, start: usize, end: Option<usize>) -> Cow<'_, str> {
    let byte_at = |s: &str, n: usize| s.char_indices().nth(n).map_or(s.len(), |(i, _)| i);
    let from = byte_at(&text, start);
    let to = end.map_or(text.len(), |e| {
        if e <= start { from } else { byte_at(&text, e) }
    });
    match text {
        Cow::Borrowed(s) => Cow::Borrowed(&s[from..to]),
        Cow::Owned(s) => Cow::Owned(s[from..to].to_owned()),
    }
}

impl CPred {
    pub(crate) fn eval(&self, ctx: &LineCtx<'_>) -> bool {
        match self {
            Self::Cmp {
                expr,
                value,
                accept,
            } => expr
                .eval(ctx)
                .is_some_and(|v| compare(&v, &value.as_ref()).is_some_and(accept)),
            Self::In { expr, values } => expr.eval(ctx).is_some_and(|v| {
                values
                    .iter()
                    .any(|candidate| compare(&v, &candidate.as_ref()) == Some(Ordering::Equal))
            }),
            Self::Exists(expr) => expr.eval(ctx).is_some(),
            Self::IsType(expr, value_type) => expr
                .eval(ctx)
                .is_some_and(|v| v.value_type() == Some(*value_type)),
            Self::Contains(expr, needle) => str_test(expr, ctx, |s| s.contains(needle.as_str())),
            Self::StartsWith(expr, prefix) => {
                str_test(expr, ctx, |s| s.starts_with(prefix.as_str()))
            }
            Self::EndsWith(expr, suffix) => str_test(expr, ctx, |s| s.ends_with(suffix.as_str())),
            Self::And(args) => args.iter().all(|p| p.eval(ctx)),
            Self::Or(args) => args.iter().any(|p| p.eval(ctx)),
            Self::Not(arg) => !arg.eval(ctx),
            Self::LineContains(finder) => finder.find(ctx.line).is_some(),
        }
    }
}

fn str_test(expr: &CExpr, ctx: &LineCtx<'_>, test: impl Fn(&str) -> bool) -> bool {
    expr.eval(ctx).is_some_and(|v| v.as_str().is_some_and(test))
}

/// Builds the compiled parts of one query, sharing field slots between them.
pub(crate) struct Compiler {
    fields: Fields,
    uses_line: bool,
}

impl Compiler {
    pub(crate) fn new() -> Self {
        Self {
            fields: Fields::new(),
            uses_line: false,
        }
    }

    pub(crate) fn expr(&mut self, expr: &Expr) -> CExpr {
        self.uses_line |= expr.uses_line();
        match expr {
            Expr::Field(path) => CExpr::Slot(self.fields.slot(path)),
            Expr::File => CExpr::File,
            Expr::Line => CExpr::Line,
            Expr::Offset => CExpr::Offset,
            Expr::Raw => CExpr::Raw,
            Expr::Slice { expr, start, end } => CExpr::Slice {
                expr: Box::new(self.expr(expr)),
                start: *start,
                end: *end,
            },
        }
    }

    pub(crate) fn pred(&mut self, pred: &Predicate) -> CPred {
        let cmp = |this: &mut Self, expr: &Expr, value: &Value, accept: fn(Ordering) -> bool| {
            CPred::Cmp {
                expr: this.expr(expr),
                value: Val::from_value(value),
                accept,
            }
        };
        match pred {
            Predicate::Eq { expr, value } => cmp(self, expr, value, Ordering::is_eq),
            Predicate::Ne { expr, value } => cmp(self, expr, value, Ordering::is_ne),
            Predicate::Lt { expr, value } => cmp(self, expr, value, Ordering::is_lt),
            Predicate::Lte { expr, value } => cmp(self, expr, value, Ordering::is_le),
            Predicate::Gt { expr, value } => cmp(self, expr, value, Ordering::is_gt),
            Predicate::Gte { expr, value } => cmp(self, expr, value, Ordering::is_ge),
            Predicate::In { expr, values } => CPred::In {
                expr: self.expr(expr),
                values: values.iter().map(Val::from_value).collect(),
            },
            Predicate::Exists { expr } => CPred::Exists(self.expr(expr)),
            Predicate::IsType { expr, value_type } => CPred::IsType(self.expr(expr), *value_type),
            Predicate::Contains { expr, value } => CPred::Contains(self.expr(expr), value.clone()),
            Predicate::StartsWith { expr, value } => {
                CPred::StartsWith(self.expr(expr), value.clone())
            }
            Predicate::EndsWith { expr, value } => CPred::EndsWith(self.expr(expr), value.clone()),
            Predicate::And { args } => CPred::And(args.iter().map(|p| self.pred(p)).collect()),
            Predicate::Or { args } => CPred::Or(args.iter().map(|p| self.pred(p)).collect()),
            Predicate::Not { arg } => CPred::Not(Box::new(self.pred(arg))),
            Predicate::LineContains { value } => {
                CPred::LineContains(Box::new(Finder::new(value.as_bytes()).into_owned()))
            }
        }
    }

    /// The fields to extract, and whether line numbers are needed.
    pub(crate) fn finish(self) -> Result<(Fields, bool), SpecError> {
        Ok((self.fields.build()?, self.uses_line))
    }
}

/// Byte strings a line must contain to possibly match: all groups, any member of each.
pub(crate) struct Prefilter {
    groups: Vec<Vec<Finder<'static>>>,
}

impl Prefilter {
    /// The requirements `pred` implies. Only text that every JSON writer puts down
    /// byte-for-byte is used: printable ASCII without `"`, `\` and `/`, which no writer has a
    /// reason to escape (`ensure_ascii` escapes non-ASCII, some escape `/`).
    pub(crate) fn new(pred: &Predicate) -> Self {
        let mut groups: Vec<Vec<Vec<u8>>> = requirements(pred);
        // Longer literals are rarer: check those groups first.
        groups.sort_by_key(|g| std::cmp::Reverse(g.iter().map(Vec::len).min().unwrap_or(0)));
        Self {
            groups: groups
                .into_iter()
                .map(|g| g.iter().map(|lit| Finder::new(lit).into_owned()).collect())
                .collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub(crate) fn passes(&self, line: &[u8]) -> bool {
        self.groups
            .iter()
            .all(|group| group.iter().any(|f| f.find(line).is_some()))
    }
}

fn literal_safe(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b) && !matches!(b, b'"' | b'\\' | b'/'))
}

/// The key of a plain field expression, as it appears in the line (`"key"`).
fn key_literal(expr: &Expr) -> Option<Vec<u8>> {
    let Expr::Field(path) = expr else {
        // A slice of a field still needs the field.
        return match expr {
            Expr::Slice { expr, .. } => key_literal(expr),
            _ => None,
        };
    };
    let key = path.last_key()?;
    literal_safe(key).then(|| format!("\"{key}\"").into_bytes())
}

fn string_literal(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::String(s) if literal_safe(s) => Some(format!("\"{s}\"").into_bytes()),
        _ => None,
    }
}

/// AND of OR-groups of byte strings.
fn requirements(pred: &Predicate) -> Vec<Vec<Vec<u8>>> {
    let with_key = |expr: &Expr, mut groups: Vec<Vec<Vec<u8>>>| {
        if let Some(key) = key_literal(expr) {
            groups.push(vec![key]);
        }
        groups
    };
    let plain_field = |expr: &Expr| matches!(expr, Expr::Field(_));
    match pred {
        Predicate::Eq { expr, value } => {
            let value_group = if plain_field(expr) {
                string_literal(value).map(|l| vec![l])
            } else {
                None
            };
            with_key(expr, value_group.into_iter().collect())
        }
        Predicate::In { expr, values } => {
            let literals: Option<Vec<Vec<u8>>> = if plain_field(expr) {
                values.iter().map(string_literal).collect()
            } else {
                None
            };
            let value_group = literals.filter(|l| !l.is_empty());
            with_key(expr, value_group.into_iter().collect())
        }
        Predicate::Ne { expr, .. }
        | Predicate::Lt { expr, .. }
        | Predicate::Lte { expr, .. }
        | Predicate::Gt { expr, .. }
        | Predicate::Gte { expr, .. }
        | Predicate::Exists { expr }
        | Predicate::IsType { expr, .. } => with_key(expr, Vec::new()),
        Predicate::Contains { expr, value }
        | Predicate::StartsWith { expr, value }
        | Predicate::EndsWith { expr, value } => {
            // The raw line contains the text as is; a field's string contains it unescaped,
            // which is the same bytes when the text is literal-safe.
            let literal = match (expr, pred) {
                (Expr::Raw, _) if !value.is_empty() => Some(value.as_bytes().to_vec()),
                (Expr::Field(_), Predicate::StartsWith { .. }) if literal_safe(value) => {
                    Some(format!("\"{value}").into_bytes())
                }
                (Expr::Field(_), Predicate::EndsWith { .. }) if literal_safe(value) => {
                    Some(format!("{value}\"").into_bytes())
                }
                (Expr::Field(_) | Expr::Slice { .. }, Predicate::Contains { .. })
                    if literal_safe(value) =>
                {
                    Some(value.as_bytes().to_vec())
                }
                _ => None,
            };
            with_key(expr, literal.map(|l| vec![l]).into_iter().collect())
        }
        Predicate::And { args } => args.iter().flat_map(requirements).collect(),
        Predicate::Or { args } => {
            // Any branch may match: one group with a requirement of each branch. Only when
            // every branch has one.
            if args.is_empty() {
                return Vec::new();
            }
            let mut group = Vec::new();
            for arg in args {
                let reqs = requirements(arg);
                let Some(first) = reqs.into_iter().next() else {
                    return Vec::new();
                };
                group.extend(first);
            }
            vec![group]
        }
        Predicate::Not { .. } => Vec::new(),
        Predicate::LineContains { value } => vec![vec![value.as_bytes().to_vec()]],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lits(pred: &Predicate) -> Vec<Vec<String>> {
        requirements(pred)
            .into_iter()
            .map(|g| {
                g.into_iter()
                    .map(|l| String::from_utf8(l).unwrap())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn equality_requires_key_and_value() {
        let p = Expr::field("type").is_in(["user", "assistant"]);
        assert_eq!(
            lits(&p),
            [vec!["\"user\"", "\"assistant\""], vec!["\"type\""]]
        );
    }

    #[test]
    fn unsafe_text_gives_no_literal() {
        let p = Expr::field("a").eq("é");
        assert_eq!(lits(&p), [vec!["\"a\""]]);
        let p = Expr::field("a").eq("x/y");
        assert_eq!(lits(&p), [vec!["\"a\""]]);
        // Numbers can be written in several ways.
        let p = Expr::field("n").eq(3_i64);
        assert_eq!(lits(&p), [vec!["\"n\""]]);
    }

    #[test]
    fn or_needs_every_branch_and_not_gives_nothing() {
        let p = Expr::field("a").eq("x").or(Expr::field("b").exists());
        assert_eq!(lits(&p), [vec!["\"x\"", "\"b\""]]);
        let p = Expr::field("a").eq("x").or(Expr::Line.gt(3_i64));
        assert!(lits(&p).is_empty());
        let p = Expr::field("a").eq("x").negate();
        assert!(lits(&p).is_empty());
    }

    #[test]
    fn slices_keep_chars() {
        assert_eq!(
            slice_chars(Cow::Borrowed("2026-12-07T01"), 0, Some(10)),
            "2026-12-07"
        );
        assert_eq!(slice_chars(Cow::Borrowed("äöü"), 1, Some(2)), "ö");
        assert_eq!(slice_chars(Cow::Borrowed("abc"), 5, None), "");
        assert_eq!(slice_chars(Cow::Borrowed("abc"), 2, Some(1)), "");
    }

    #[test]
    fn key_and_index_at_one_position_conflict() {
        let mut c = Compiler::new();
        c.expr(&Expr::field("a.b"));
        c.expr(&Expr::field("a[0]"));
        assert!(c.finish().is_err());
        let mut c = Compiler::new();
        c.expr(&Expr::field("a.b"));
        c.expr(&Expr::field("a"));
        c.expr(&Expr::field("a.c[1]"));
        assert!(c.finish().is_ok());
    }
}
