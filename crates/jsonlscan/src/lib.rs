//! Parallel filter, projection and aggregation over JSON Lines files.
//!
//! `jsonlscan` answers questions about many (or very large) JSONL files without turning every
//! line into a document: a byte prefilter skips lines that can't match, the lines that pass
//! are parsed only as far as the fields the query reads ([`sonic_rs::get_many`]), and files
//! are read in chunks on all cores. Results are small: the selected values of matching lines
//! ([`scan`]), one row per group ([`aggregate`]), or the files containing a text ([`search`]).
//!
//! ```no_run
//! use std::path::PathBuf;
//! use jsonlscan::{AggOp, Aggregate, AggregateQuery, Expr, Options};
//!
//! let mut query = AggregateQuery::default();
//! query.filter = Some(Expr::field("type").is_in(["user", "assistant"]));
//! query.group_by.insert("file".into(), Expr::File);
//! query.aggregate.insert("messages".into(), Aggregate::count());
//! query.aggregate.insert("first".into(), Aggregate::of(AggOp::Min, Expr::field("timestamp")));
//! let table = jsonlscan::aggregate(&[PathBuf::from("sessions")], &query, &Options::default())?;
//! for row in &table.rows {
//!     println!("{row:?}");
//! }
//! # Ok::<(), jsonlscan::Error>(())
//! ```

mod agg;
mod error;
mod exec;
mod extract;
mod fsum;
mod path;
mod plan;
mod query;
mod source;
mod value;

pub use error::{Error, FileError, SpecError};
pub use exec::{Matches, Stats, Table, aggregate, scan, search};
pub use path::{FieldPath, Segment};
pub use query::{AggOp, Aggregate, AggregateQuery, Expr, Predicate, SelectQuery};
pub use source::{Mmap, Options};
#[doc(hidden)]
pub use value::deserialize_json_text;
pub use value::{Value, ValueType};
