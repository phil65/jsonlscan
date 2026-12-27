//! A query compiled for execution: the fields to extract, predicates on extracted values,
//! and the byte prefilter that skips lines without parsing them.

use std::borrow::Cow;
use std::cmp::Ordering;

use memchr::memmem::Finder;
use sonic_rs::LazyValue;

use crate::extract::PathTree;
use crate::path::FieldPath;
use crate::query::{Expr, Predicate};
use crate::value::{Val, ValRef, Value, ValueType, compare};

/// The fields a query reads, each at a slot of the per-line value list.
pub(crate) struct Fields {
    paths: Vec<FieldPath>,
    tree: PathTree,
}

impl Fields {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            tree: PathTree::default(),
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

    fn build(mut self) -> Self {
        self.tree = PathTree::new(&self.paths);
        self
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Extract the fields of a line, validating all of it. `None` when it isn't valid JSON.
    pub(crate) fn extract<'a>(&self, line: &'a [u8]) -> Option<Vec<Option<LazyValue<'a>>>> {
        self.tree.extract(line)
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
    /// The path of the file the line is in.
    pub file: &'a str,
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
            Self::File => Some(ValRef::Str(Cow::Borrowed(ctx.file))),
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
                .is_some_and(|v| v.value_type() == *value_type),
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
    pub(crate) fn finish(self) -> (Fields, bool) {
        (self.fields.build(), self.uses_line)
    }
}

/// One check of the prefilter: the line contains any of these literals. One SIMD `memmem`
/// pass per literal beats a multi-pattern search here: JSON literals start with `"`, the most
/// common byte, which defeats Aho-Corasick's prefilter (measured 2x slower), while `memmem`
/// looks for the literal's rarest byte.
struct Check(Vec<Finder<'static>>);

/// Byte strings a line must contain to possibly match: every check, any literal of each.
pub(crate) struct Prefilter {
    checks: Vec<Check>,
}

impl Prefilter {
    /// The requirements `pred` implies, only from text every JSON writer puts down byte for
    /// byte ([`literal_safe`]).
    pub(crate) fn new(pred: &Predicate) -> Self {
        let mut groups = requirements(pred);
        for group in &mut groups {
            group.literals.sort();
            group.literals.dedup();
        }
        let mut seen = std::collections::HashSet::new();
        groups.retain(|g| seen.insert(g.literals.clone()));
        // Values before keys (a key is on most lines, a value rarely), then rarer (longer)
        // literals first. A line fails on the first check it misses.
        groups.sort_by_key(|g| {
            (
                g.key,
                std::cmp::Reverse(g.literals.iter().map(Vec::len).min().unwrap_or(0)),
            )
        });

        let checks = groups
            .into_iter()
            .filter(|g| !g.literals.is_empty())
            .map(|g| {
                Check(
                    g.literals
                        .iter()
                        .map(|l| Finder::new(l).into_owned())
                        .collect(),
                )
            })
            .collect();
        Self { checks }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }

    pub(crate) fn passes(&self, line: &[u8]) -> bool {
        self.checks
            .iter()
            .all(|Check(finders)| finders.iter().any(|f| f.find(line).is_some()))
    }
}

/// Text every JSON writer puts down byte for byte: ASCII letters, digits, space and the
/// punctuation no common writer escapes. Left out: `"` and `\` (always escaped), `/` (PHP),
/// `<`, `>`, `&` (Go, Rails, Gson), `=` and `'` (Gson), `+` and `` ` `` (.NET); non-ASCII
/// (Python's `ensure_ascii`).
fn literal_safe(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b' ' | b'!'
                        | b'#'
                        | b'$'
                        | b'%'
                        | b'('
                        | b')'
                        | b'*'
                        | b','
                        | b'-'
                        | b'.'
                        | b':'
                        | b';'
                        | b'?'
                        | b'@'
                        | b'['
                        | b']'
                        | b'^'
                        | b'_'
                        | b'{'
                        | b'|'
                        | b'}'
                        | b'~'
                )
        })
}

/// Whether the value of `expr` is (part of) a field's string.
fn field_based(expr: &Expr) -> bool {
    match expr {
        Expr::Field(_) => true,
        Expr::Slice { expr, .. } => field_based(expr),
        _ => false,
    }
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

/// Bytes a line must contain: any of `literals`.
#[derive(Debug)]
struct Group {
    literals: Vec<Vec<u8>>,
    /// Whether this is a field's key (on most lines) rather than a value.
    key: bool,
}

impl Group {
    fn value(literals: Vec<Vec<u8>>) -> Self {
        Self {
            literals,
            key: false,
        }
    }
}

/// The requirements of a predicate: all groups.
fn requirements(pred: &Predicate) -> Vec<Group> {
    // The field's key comes after the value: an `or` takes each branch's first group.
    let with_key = |expr: &Expr, value: Option<Vec<Vec<u8>>>| {
        let mut groups: Vec<Group> = value.into_iter().map(Group::value).collect();
        if let Some(key) = key_literal(expr) {
            groups.push(Group {
                literals: vec![key],
                key: true,
            });
        }
        groups
    };
    let plain_field = |expr: &Expr| matches!(expr, Expr::Field(_));
    match pred {
        Predicate::Eq { expr, value } => {
            let literal = if plain_field(expr) {
                string_literal(value)
            } else {
                None
            };
            with_key(expr, literal.map(|l| vec![l]))
        }
        Predicate::In { expr, values } => {
            let literals: Option<Vec<Vec<u8>>> = if plain_field(expr) {
                values.iter().map(string_literal).collect()
            } else {
                None
            };
            with_key(expr, literals.filter(|l| !l.is_empty()))
        }
        Predicate::Ne { expr, .. }
        | Predicate::Lt { expr, .. }
        | Predicate::Lte { expr, .. }
        | Predicate::Gt { expr, .. }
        | Predicate::Gte { expr, .. }
        | Predicate::Exists { expr }
        | Predicate::IsType { expr, .. } => with_key(expr, None),
        Predicate::Contains { expr, value }
        | Predicate::StartsWith { expr, value }
        | Predicate::EndsWith { expr, value } => {
            // The raw line contains the text as is (except U+FFFD, which `from_utf8_lossy`
            // also produces from invalid UTF-8 bytes); a field's string contains it unescaped,
            // which is the same bytes when the text is literal-safe.
            let literal = match (expr, pred) {
                (Expr::Raw, _) if !value.is_empty() && !value.contains('\u{FFFD}') => {
                    Some(value.as_bytes().to_vec())
                }
                (Expr::Field(_), Predicate::StartsWith { .. }) if literal_safe(value) => {
                    Some(format!("\"{value}").into_bytes())
                }
                (Expr::Field(_), Predicate::EndsWith { .. }) if literal_safe(value) => {
                    Some(format!("{value}\"").into_bytes())
                }
                (_, Predicate::Contains { .. }) if field_based(expr) && literal_safe(value) => {
                    Some(value.as_bytes().to_vec())
                }
                _ => None,
            };
            with_key(expr, literal.map(|l| vec![l]))
        }
        Predicate::And { args } => args.iter().flat_map(requirements).collect(),
        Predicate::Or { args } => {
            // Any branch may match: one group with the first requirement of each branch. Only
            // when every branch has one.
            if args.is_empty() {
                return Vec::new();
            }
            let mut merged = Group {
                literals: Vec::new(),
                key: true,
            };
            for arg in args {
                let Some(first) = requirements(arg).into_iter().next() else {
                    return Vec::new();
                };
                merged.literals.extend(first.literals);
                merged.key &= first.key;
            }
            vec![merged]
        }
        Predicate::Not { .. } => Vec::new(),
        Predicate::LineContains { value } => vec![Group::value(vec![value.as_bytes().to_vec()])],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lits(pred: &Predicate) -> Vec<Vec<String>> {
        requirements(pred)
            .into_iter()
            .map(|g| {
                g.literals
                    .into_iter()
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
        // Go, Gson and .NET escape these.
        for text in ["a<b", "a&b", "a=b", "it's", "a+b", "`x`"] {
            assert_eq!(lits(&Expr::field("a").eq(text)), [vec!["\"a\""]], "{text}");
        }
        // Not from the line: no literal.
        assert!(lits(&Expr::File.slice(0, Some(4)).contains("logs")).is_empty());
        // Numbers can be written in several ways.
        let p = Expr::field("n").eq(3_i64);
        assert_eq!(lits(&p), [vec!["\"n\""]]);
        // Raw predicates with U+FFFD can match invalid UTF-8 bytes via from_utf8_lossy.
        for pred in [
            Expr::Raw.contains("\u{FFFD}"),
            Expr::Raw.starts_with("\u{FFFD}"),
            Expr::Raw.ends_with("x\u{FFFD}"),
        ] {
            assert!(lits(&pred).is_empty());
        }
        assert_eq!(lits(&Expr::Raw.contains("hello")), [vec!["hello"]]);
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
    fn values_are_checked_before_keys() {
        let p = Expr::field("message_type")
            .eq("ab")
            .and(Expr::field("ts").gte("2026"));
        let prefilter = Prefilter::new(&p);
        // "ab" (value) first, though the keys are longer; "ts" once though implied twice.
        assert_eq!(prefilter.checks.len(), 3);
        assert!(prefilter.passes(br#"{"message_type":"ab","ts":"2027"}"#));
        assert!(!prefilter.passes(br#"{"message_type":"cd","ts":"2027"}"#));
        let p = Expr::field("type").is_in(["user", "assistant"]);
        let prefilter = Prefilter::new(&p);
        assert_eq!(prefilter.checks[0].0.len(), 2);
        assert!(prefilter.passes(br#"{"type":"assistant"}"#));
        assert!(!prefilter.passes(br#"{"type":"system"}"#));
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
}
