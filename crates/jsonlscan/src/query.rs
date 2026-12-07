//! Queries: which lines match, what to take from them, how to combine it.
//!
//! Every type here (de)serializes to the JSON spec described in the README, so the same query
//! can come from Rust, Python, Node or the command line.

use indexmap::IndexMap;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

use crate::error::SpecError;
use crate::path::{FieldPath, Segment};
use crate::value::{Value, ValueType};

/// A value computed for a line.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// The value at a path; missing when the line doesn't have it.
    Field(FieldPath),
    /// The path of the file the line is in (as listed or found in a directory).
    File,
    /// The line's number in its file, from 1 (empty lines count).
    Line,
    /// The byte offset of the line's start in its file.
    Offset,
    /// The line's text (without the line break).
    Raw,
    /// Characters `start..end` of a string (other values: missing).
    Slice {
        /// The string.
        expr: Box<Expr>,
        /// First character (0-based).
        start: usize,
        /// End (exclusive); `None` for the rest of the string.
        end: Option<usize>,
    },
}

impl Expr {
    /// The value at `path` (string form, see [`FieldPath`]).
    ///
    /// # Panics
    /// When `path` is invalid; use [`FieldPath::parse`] with [`Expr::Field`] for untrusted
    /// input.
    #[must_use]
    pub fn field(path: &str) -> Self {
        Self::Field(FieldPath::from(path))
    }

    /// Characters `start..end` of this string.
    #[must_use]
    pub fn slice(self, start: usize, end: Option<usize>) -> Self {
        Self::Slice {
            expr: Box::new(self),
            start,
            end,
        }
    }

    /// `self == value`
    #[must_use]
    pub fn eq(self, value: impl Into<Value>) -> Predicate {
        Predicate::Eq {
            expr: self,
            value: value.into(),
        }
    }

    /// `self != value` (false when the value is missing)
    #[must_use]
    pub fn ne(self, value: impl Into<Value>) -> Predicate {
        Predicate::Ne {
            expr: self,
            value: value.into(),
        }
    }

    /// `self < value`
    #[must_use]
    pub fn lt(self, value: impl Into<Value>) -> Predicate {
        Predicate::Lt {
            expr: self,
            value: value.into(),
        }
    }

    /// `self <= value`
    #[must_use]
    pub fn lte(self, value: impl Into<Value>) -> Predicate {
        Predicate::Lte {
            expr: self,
            value: value.into(),
        }
    }

    /// `self > value`
    #[must_use]
    pub fn gt(self, value: impl Into<Value>) -> Predicate {
        Predicate::Gt {
            expr: self,
            value: value.into(),
        }
    }

    /// `self >= value`
    #[must_use]
    pub fn gte(self, value: impl Into<Value>) -> Predicate {
        Predicate::Gte {
            expr: self,
            value: value.into(),
        }
    }

    /// `self` equals one of `values`.
    #[must_use]
    pub fn is_in<V: Into<Value>>(self, values: impl IntoIterator<Item = V>) -> Predicate {
        Predicate::In {
            expr: self,
            values: values.into_iter().map(Into::into).collect(),
        }
    }

    /// The line has this value (`null` included).
    #[must_use]
    pub fn exists(self) -> Predicate {
        Predicate::Exists { expr: self }
    }

    /// The value has this JSON type.
    #[must_use]
    pub fn is_type(self, value_type: ValueType) -> Predicate {
        Predicate::IsType {
            expr: self,
            value_type,
        }
    }

    /// A string containing `needle`.
    #[must_use]
    pub fn contains(self, needle: impl Into<String>) -> Predicate {
        Predicate::Contains {
            expr: self,
            value: needle.into(),
        }
    }

    /// A string starting with `prefix`.
    #[must_use]
    pub fn starts_with(self, prefix: impl Into<String>) -> Predicate {
        Predicate::StartsWith {
            expr: self,
            value: prefix.into(),
        }
    }

    /// A string ending with `suffix`.
    #[must_use]
    pub fn ends_with(self, suffix: impl Into<String>) -> Predicate {
        Predicate::EndsWith {
            expr: self,
            value: suffix.into(),
        }
    }

    pub(crate) fn uses_line(&self) -> bool {
        match self {
            Self::Line => true,
            Self::Slice { expr, .. } => expr.uses_line(),
            _ => false,
        }
    }
}

/// The object form of an expression.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ExprRepr {
    Field {
        path: FieldPath,
    },
    File,
    Line,
    Offset,
    Raw,
    Slice {
        expr: Expr,
        #[serde(default)]
        start: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end: Option<usize>,
    },
}

impl Serialize for Expr {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            // The string form when it can say it (no empty keys), else the list form.
            Self::Field(path) => {
                // The string form can't start with an index or hold an empty key.
                let plain = matches!(path.segments().first(), Some(Segment::Key(_)))
                    && path
                        .segments()
                        .iter()
                        .all(|s| !matches!(s, Segment::Key(k) if k.is_empty()));
                if plain {
                    serializer.serialize_str(&path.to_string())
                } else {
                    path.serialize(serializer)
                }
            }
            Self::File => ExprRepr::File.serialize(serializer),
            Self::Line => ExprRepr::Line.serialize(serializer),
            Self::Offset => ExprRepr::Offset.serialize(serializer),
            Self::Raw => ExprRepr::Raw.serialize(serializer),
            Self::Slice { expr, start, end } => ExprRepr::Slice {
                expr: (**expr).clone(),
                start: *start,
                end: *end,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Expr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        match raw {
            serde_json::Value::String(_) | serde_json::Value::Array(_) => {
                serde_json::from_value::<FieldPath>(raw)
                    .map(Self::Field)
                    .map_err(de::Error::custom)
            }
            serde_json::Value::Object(_) => {
                let repr = serde_json::from_value::<ExprRepr>(raw).map_err(de::Error::custom)?;
                Ok(match repr {
                    ExprRepr::Field { path } => Self::Field(path),
                    ExprRepr::File => Self::File,
                    ExprRepr::Line => Self::Line,
                    ExprRepr::Offset => Self::Offset,
                    ExprRepr::Raw => Self::Raw,
                    ExprRepr::Slice { expr, start, end } => Self::Slice {
                        expr: Box::new(expr),
                        start,
                        end,
                    },
                })
            }
            other => Err(de::Error::custom(format!(
                "an expression is a field path (string or list) or an object with \"kind\", got {other}"
            ))),
        }
    }
}

/// A condition on a line.
///
/// Comparisons are false when the value is missing (`ne` too: use `not` + `eq` to include
/// lines without the field) and when the two sides can't be compared (a string and a number).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Predicate {
    /// Equal.
    Eq {
        /// The value of the line.
        expr: Expr,
        /// What it is compared with (a scalar).
        value: Value,
    },
    /// Not equal.
    Ne {
        /// The value of the line.
        expr: Expr,
        /// What it is compared with (a scalar).
        value: Value,
    },
    /// Less than.
    Lt {
        /// The value of the line.
        expr: Expr,
        /// What it is compared with (a scalar).
        value: Value,
    },
    /// Less than or equal.
    Lte {
        /// The value of the line.
        expr: Expr,
        /// What it is compared with (a scalar).
        value: Value,
    },
    /// Greater than.
    Gt {
        /// The value of the line.
        expr: Expr,
        /// What it is compared with (a scalar).
        value: Value,
    },
    /// Greater than or equal.
    Gte {
        /// The value of the line.
        expr: Expr,
        /// What it is compared with (a scalar).
        value: Value,
    },
    /// Equal to one of the values.
    In {
        /// The value of the line.
        expr: Expr,
        /// The candidates (scalars).
        values: Vec<Value>,
    },
    /// The value is present (`null` counts as present).
    Exists {
        /// The value of the line.
        expr: Expr,
    },
    /// The value has this JSON type.
    IsType {
        /// The value of the line.
        expr: Expr,
        /// The type.
        #[serde(rename = "type")]
        value_type: ValueType,
    },
    /// A string containing `value`.
    Contains {
        /// The value of the line.
        expr: Expr,
        /// The substring.
        value: String,
    },
    /// A string starting with `value`.
    StartsWith {
        /// The value of the line.
        expr: Expr,
        /// The prefix.
        value: String,
    },
    /// A string ending with `value`.
    EndsWith {
        /// The value of the line.
        expr: Expr,
        /// The suffix.
        value: String,
    },
    /// All of them (true when empty).
    And {
        /// The conditions.
        args: Vec<Predicate>,
    },
    /// Any of them (false when empty).
    Or {
        /// The conditions.
        args: Vec<Predicate>,
    },
    /// The opposite.
    Not {
        /// The condition.
        arg: Box<Predicate>,
    },
    /// The line's text contains `value` (bytes, no parsing).
    LineContains {
        /// The text.
        value: String,
    },
}

impl Predicate {
    /// Both.
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        match self {
            Self::And { mut args } => {
                args.push(other);
                Self::And { args }
            }
            first => Self::And {
                args: vec![first, other],
            },
        }
    }

    /// Either.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        match self {
            Self::Or { mut args } => {
                args.push(other);
                Self::Or { args }
            }
            first => Self::Or {
                args: vec![first, other],
            },
        }
    }

    /// The opposite.
    #[must_use]
    pub fn negate(self) -> Self {
        Self::Not {
            arg: Box::new(self),
        }
    }

    /// The line contains `text`.
    #[must_use]
    pub fn line_contains(text: impl Into<String>) -> Self {
        Self::LineContains { value: text.into() }
    }

    /// Check the parts a parser can't: comparisons need scalars.
    pub(crate) fn validate(&self) -> Result<(), SpecError> {
        let scalar = |value: &Value| {
            if value.is_json() {
                Err(SpecError::new(
                    "comparisons take scalars (null, booleans, numbers, strings), not arrays or objects",
                ))
            } else {
                Ok(())
            }
        };
        match self {
            Self::Eq { value, .. }
            | Self::Ne { value, .. }
            | Self::Lt { value, .. }
            | Self::Lte { value, .. }
            | Self::Gt { value, .. }
            | Self::Gte { value, .. } => scalar(value),
            Self::In { values, .. } => values.iter().try_for_each(scalar),
            Self::And { args } | Self::Or { args } => args.iter().try_for_each(Self::validate),
            Self::Not { arg } => arg.validate(),
            Self::LineContains { value } if value.is_empty() => {
                Err(SpecError::new("line_contains needs a non-empty value"))
            }
            _ => Ok(()),
        }
    }
}

/// How an [`Aggregate`] combines the values of a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AggOp {
    /// The number of lines; with an expression, of lines where it is present and not null.
    Count,
    /// The sum of the numbers (other values are skipped); 0 when there are none.
    Sum,
    /// The smallest present, non-null value (booleans < numbers < strings < arrays/objects).
    Min,
    /// The largest present, non-null value (same order as `min`).
    Max,
    /// The first present, non-null value in file order.
    First,
    /// The last present, non-null value in file order.
    Last,
    /// The distinct present, non-null values, in the order they first appear.
    Distinct,
}

/// One aggregated column: `op` over `expr`, for the lines of the group that match `where`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Aggregate {
    /// How values are combined.
    pub op: AggOp,
    /// The value (required except for `count`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr: Option<Expr>,
    /// Only lines matching this (on top of the query's `where`).
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<Predicate>,
}

impl Aggregate {
    /// The number of lines.
    #[must_use]
    pub fn count() -> Self {
        Self {
            op: AggOp::Count,
            expr: None,
            filter: None,
        }
    }

    /// `op` over `expr`.
    #[must_use]
    pub fn of(op: AggOp, expr: Expr) -> Self {
        Self {
            op,
            expr: Some(expr),
            filter: None,
        }
    }

    /// Only for lines matching `filter`.
    #[must_use]
    pub fn filter(mut self, filter: Predicate) -> Self {
        self.filter = Some(filter);
        self
    }

    pub(crate) fn validate(&self, name: &str) -> Result<(), SpecError> {
        if self.op != AggOp::Count && self.expr.is_none() {
            return Err(SpecError::new(format!(
                "aggregate {name:?}: {:?} needs an expr",
                self.op
            )));
        }
        if let Some(filter) = &self.filter {
            filter.validate()?;
        }
        Ok(())
    }
}

/// Rows: the selected values of every matching line, in file order.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectQuery {
    /// Which lines (all when `None`).
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<Predicate>,
    /// The columns, by name.
    pub select: IndexMap<String, Expr>,
}

impl SelectQuery {
    /// Check what serde can't.
    ///
    /// # Errors
    /// Without columns, or with a comparison against an array or object.
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.select.is_empty() {
            return Err(SpecError::new("select needs at least one column"));
        }
        if let Some(filter) = &self.filter {
            filter.validate()?;
        }
        Ok(())
    }
}

/// Groups: lines grouped by the `group_by` values, each group with its aggregates.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateQuery {
    /// Which lines (all when `None`).
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<Predicate>,
    /// The group keys, by name; empty for one group of all lines. A line with a missing key
    /// value is grouped under `null`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub group_by: IndexMap<String, Expr>,
    /// The aggregates, by name.
    pub aggregate: IndexMap<String, Aggregate>,
}

impl AggregateQuery {
    /// Check what serde can't.
    ///
    /// # Errors
    /// Without aggregates, with a name used twice, or an invalid aggregate or condition.
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.aggregate.is_empty() {
            return Err(SpecError::new("aggregate needs at least one aggregate"));
        }
        if let Some(name) = self
            .group_by
            .keys()
            .find(|k| self.aggregate.contains_key(*k))
        {
            return Err(SpecError::new(format!(
                "{name:?} is both a group key and an aggregate"
            )));
        }
        if let Some(filter) = &self.filter {
            filter.validate()?;
        }
        for (name, agg) in &self.aggregate {
            agg.validate(name)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicate_spec_round_trips() {
        let spec = r#"{"op":"and","args":[
            {"op":"in","expr":"type","values":["user","assistant"]},
            {"op":"not","arg":{"op":"eq","expr":{"kind":"field","path":["a.b"]},"value":true}},
            {"op":"is_type","expr":"message.content","type":"string"},
            {"op":"line_contains","value":"x"}
        ]}"#;
        let pred: Predicate = serde_json::from_str(spec).unwrap();
        let again: Predicate =
            serde_json::from_str(&serde_json::to_string(&pred).unwrap()).unwrap();
        assert_eq!(pred, again);
    }

    #[test]
    fn unknown_fields_and_ops_are_rejected() {
        assert!(
            serde_json::from_str::<Predicate>(r#"{"op":"eq","expr":"a","value":1,"x":2}"#).is_err()
        );
        assert!(
            serde_json::from_str::<Predicate>(r#"{"op":"like","expr":"a","value":"b"}"#).is_err()
        );
        assert!(serde_json::from_str::<Expr>(r#"{"kind":"nope"}"#).is_err());
        assert!(serde_json::from_str::<Expr>("3").is_err());
    }

    #[test]
    fn expressions_parse_from_all_forms() {
        let e: Expr = serde_json::from_str(r#""a.b[1]""#).unwrap();
        assert_eq!(e, Expr::field("a.b[1]"));
        let e: Expr = serde_json::from_str(r#"{"kind":"slice","expr":"ts","end":10}"#).unwrap();
        assert_eq!(e, Expr::field("ts").slice(0, Some(10)));
        let e: Expr = serde_json::from_str(r#"{"kind":"file"}"#).unwrap();
        assert_eq!(e, Expr::File);
        // Every form survives a round trip, a leading index included.
        for spec in [
            r#"[0, "text"]"#,
            r#"["", "a"]"#,
            r#""a.b[2]""#,
            r#"["a.b", 0]"#,
        ] {
            let e: Expr = serde_json::from_str(spec).unwrap();
            let again: Expr = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
            assert_eq!(e, again, "{spec}");
        }
    }

    #[test]
    fn validation_catches_what_serde_cannot() {
        let q: AggregateQuery =
            serde_json::from_str(r#"{"aggregate":{"s":{"op":"sum"}}}"#).unwrap();
        assert!(q.validate().is_err());
        let q: AggregateQuery =
            serde_json::from_str(r#"{"group_by":{"n":"a"},"aggregate":{"n":{"op":"count"}}}"#)
                .unwrap();
        assert!(q.validate().is_err());
        let q: SelectQuery = serde_json::from_str(
            r#"{"where":{"op":"eq","expr":"a","value":[1]},"select":{"a":"a"}}"#,
        )
        .unwrap();
        assert!(q.validate().is_err());
        let q: SelectQuery = serde_json::from_str(r#"{"select":{}}"#).unwrap();
        assert!(q.validate().is_err());
    }
}
