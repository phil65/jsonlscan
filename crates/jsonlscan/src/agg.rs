//! Aggregate states: updated line by line, merged chunk by chunk in file order.

use std::cmp::Ordering;

use indexmap::IndexSet;

use crate::fsum::ExactSum;
use crate::query::AggOp;
use crate::value::{Val, ValKey, ValRef, Value, total_cmp};

/// The running state of one aggregate in one group.
#[derive(Debug, Clone)]
pub(crate) enum AggState {
    Count(u64),
    Sum {
        ints: i128,
        floats: ExactSum,
        has_float: bool,
    },
    Min(Option<Val>),
    Max(Option<Val>),
    First(Option<Val>),
    Last(Option<Val>),
    Distinct(IndexSet<Val>),
}

impl AggState {
    pub(crate) fn new(op: AggOp) -> Self {
        match op {
            AggOp::Count => Self::Count(0),
            AggOp::Sum => Self::Sum {
                ints: 0,
                floats: ExactSum::default(),
                has_float: false,
            },
            AggOp::Min => Self::Min(None),
            AggOp::Max => Self::Max(None),
            AggOp::First => Self::First(None),
            AggOp::Last => Self::Last(None),
            AggOp::Distinct => Self::Distinct(IndexSet::new()),
        }
    }

    /// Add a line's value. `counted` is for `count` without an expression: every line.
    pub(crate) fn update(&mut self, value: Option<ValRef<'_>>, counted: bool) {
        let present = value.filter(|v| !matches!(v, ValRef::Null));
        match self {
            Self::Count(n) => {
                if counted || present.is_some() {
                    *n += 1;
                }
            }
            Self::Sum {
                ints,
                floats,
                has_float,
            } => match present {
                Some(ValRef::Int(i)) => *ints += i128::from(i),
                Some(ValRef::UInt(u)) => *ints += i128::from(u),
                Some(ValRef::Float(f)) => {
                    floats.add(f);
                    *has_float = true;
                }
                _ => {}
            },
            Self::Min(best) => {
                if let Some(v) = present
                    && best
                        .as_ref()
                        .is_none_or(|b| total_cmp(&v, &b.as_ref()) == Ordering::Less)
                {
                    *best = Some(v.to_owned());
                }
            }
            Self::Max(best) => {
                if let Some(v) = present
                    && best
                        .as_ref()
                        .is_none_or(|b| total_cmp(&v, &b.as_ref()) == Ordering::Greater)
                {
                    *best = Some(v.to_owned());
                }
            }
            Self::First(first) => {
                if first.is_none()
                    && let Some(v) = present
                {
                    *first = Some(v.to_owned());
                }
            }
            Self::Last(last) => {
                if let Some(v) = present {
                    *last = Some(v.to_owned());
                }
            }
            Self::Distinct(set) => {
                // Look up borrowed before cloning: most lines repeat a known value.
                if let Some(v) = present
                    && !set.contains(&ValKey(&v))
                {
                    set.insert(v.to_owned());
                }
            }
        }
    }

    /// Fold in the state of a later chunk.
    pub(crate) fn merge(&mut self, later: Self) {
        match (self, later) {
            (Self::Count(a), Self::Count(b)) => *a += b,
            (
                Self::Sum {
                    ints,
                    floats,
                    has_float,
                },
                Self::Sum {
                    ints: i2,
                    floats: f2,
                    has_float: h2,
                },
            ) => {
                *ints += i2;
                floats.merge(f2);
                *has_float |= h2;
            }
            (Self::Min(a), Self::Min(b)) => {
                if let Some(b) = b
                    && a.as_ref()
                        .is_none_or(|x| total_cmp(&b.as_ref(), &x.as_ref()) == Ordering::Less)
                {
                    *a = Some(b);
                }
            }
            (Self::Max(a), Self::Max(b)) => {
                if let Some(b) = b
                    && a.as_ref()
                        .is_none_or(|x| total_cmp(&b.as_ref(), &x.as_ref()) == Ordering::Greater)
                {
                    *a = Some(b);
                }
            }
            (Self::First(a), Self::First(b)) => {
                if a.is_none() {
                    *a = b;
                }
            }
            (Self::Last(a), Self::Last(b)) => {
                if b.is_some() {
                    *a = b;
                }
            }
            (Self::Distinct(a), Self::Distinct(b)) => a.extend(b),
            _ => unreachable!("states of one aggregate have one kind"),
        }
    }

    pub(crate) fn finish(self, files: &[String]) -> Value {
        match self {
            Self::Count(n) => Value::from(n),
            Self::Sum {
                ints,
                floats,
                has_float,
            } => {
                if has_float {
                    // The integers enter the exact sum as two exact parts.
                    let mut total = floats;
                    let high = ints as f64;
                    total.add(high);
                    total.add((ints - high as i128) as f64);
                    Value::Float(total.value())
                } else if let Ok(i) = i64::try_from(ints) {
                    Value::Int(i)
                } else if let Ok(u) = u64::try_from(ints) {
                    Value::UInt(u)
                } else {
                    Value::Float(ints as f64)
                }
            }
            Self::Min(v) | Self::Max(v) | Self::First(v) | Self::Last(v) => {
                v.map_or(Value::Null, |v| v.into_value(files))
            }
            Self::Distinct(set) => {
                Value::List(set.into_iter().map(|v| v.into_value(files)).collect())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn feed(op: AggOp, values: &[Option<ValRef<'_>>]) -> AggState {
        let mut state = AggState::new(op);
        for v in values {
            state.update(v.clone(), false);
        }
        state
    }

    /// Any split of the input, merged in order, gives the same result as one pass.
    fn split_invariant(op: AggOp, values: &[Option<ValRef<'_>>]) {
        let whole = feed(op, values).finish(&[]);
        for cut in 0..=values.len() {
            let mut left = feed(op, &values[..cut]);
            left.merge(feed(op, &values[cut..]));
            assert_eq!(left.finish(&[]), whole, "{op:?} split at {cut}");
        }
    }

    #[test]
    fn merges_match_a_single_pass() {
        let values = [
            Some(ValRef::Int(3)),
            None,
            Some(ValRef::Null),
            Some(ValRef::Float(0.5)),
            Some(ValRef::Str(Cow::Borrowed("b"))),
            Some(ValRef::Int(-7)),
            Some(ValRef::Str(Cow::Borrowed("a"))),
            Some(ValRef::Int(3)),
        ];
        for op in [
            AggOp::Count,
            AggOp::Sum,
            AggOp::Min,
            AggOp::Max,
            AggOp::First,
            AggOp::Last,
            AggOp::Distinct,
        ] {
            split_invariant(op, &values);
        }
        assert_eq!(feed(AggOp::Count, &values).finish(&[]), Value::Int(6));
        assert_eq!(feed(AggOp::Sum, &values).finish(&[]), Value::Float(-0.5));
        assert_eq!(feed(AggOp::Min, &values).finish(&[]), Value::Int(-7));
        assert_eq!(
            feed(AggOp::Max, &values).finish(&[]),
            Value::String("b".into())
        );
        assert_eq!(feed(AggOp::First, &values).finish(&[]), Value::Int(3));
        assert_eq!(feed(AggOp::Last, &values).finish(&[]), Value::Int(3));
        assert_eq!(
            feed(AggOp::Distinct, &values).finish(&[]),
            Value::List(vec![
                Value::Int(3),
                Value::Float(0.5),
                "b".into(),
                Value::Int(-7),
                "a".into()
            ])
        );
    }

    #[test]
    fn integer_sums_stay_exact() {
        let big = [Some(ValRef::UInt(u64::MAX)), Some(ValRef::UInt(u64::MAX))];
        assert_eq!(
            feed(AggOp::Sum, &big).finish(&[]),
            Value::Float(2.0 * u64::MAX as f64)
        );
        let fits = [Some(ValRef::Int(i64::MAX)), Some(ValRef::Int(1))];
        assert_eq!(
            feed(AggOp::Sum, &fits).finish(&[]),
            Value::UInt(i64::MAX as u64 + 1)
        );
        assert_eq!(feed(AggOp::Sum, &[]).finish(&[]), Value::Int(0));
    }
}
