//! Node.js / Bun bindings: `scan`, `aggregate` and `search`, as promises (run on libuv's thread
//! pool, the scan itself on rayon's) and as blocking `*Sync` variants.

mod cell;
mod spec;

use std::path::PathBuf;

use cell::Cell;
use jsonlscan::{AggregateQuery, Options, SelectQuery, Stats, Table};
use napi::bindgen_prelude::AsyncTask;
use napi::{Env, Error, Result, Status, Task};
use napi_derive::napi;
use spec::Spec;

/// How files are found and read.
#[napi(object)]
#[derive(Default)]
pub struct ScanOptions {
    /// Worker threads (default: one per CPU).
    pub threads: Option<u32>,
    /// Bytes per chunk (default: 256 KiB, 8 MiB with `mmap`).
    pub chunk_size: Option<u32>,
    /// Skip lines that can't match without parsing them (default true).
    pub prefilter: Option<bool>,
    /// File extensions taken from directories (default `["jsonl"]`; `[]` or `["*"]` for every
    /// file). Files listed directly are always read.
    pub extensions: Option<Vec<String>>,
    /// Search subdirectories (default true).
    pub recursive: Option<bool>,
    /// Map files instead of reading them: faster, but only for files nobody truncates or
    /// rewrites while they are scanned (appending is fine); a mapped read past a file's new
    /// end kills the process.
    pub mmap: Option<bool>,
}

/// A file that couldn't be read.
#[napi(object)]
pub struct FileError {
    pub path: String,
    pub message: String,
}

/// What a query read.
#[napi(object)]
pub struct ScanStats {
    pub files: i64,
    pub bytes: i64,
    pub lines: i64,
    pub skipped: i64,
    pub parsed: i64,
    pub invalid: i64,
    pub matched: i64,
    pub errors: Vec<FileError>,
}

/// Columns and rows; values are JSON values (unsafe integers as `BigInt`s), rows are arrays in
/// column order.
#[napi(object, object_from_js = false)]
pub struct ScanTable {
    pub columns: Vec<String>,
    #[napi(ts_type = "unknown[][]")]
    pub rows: Vec<Vec<Cell>>,
    pub stats: ScanStats,
}

/// The files containing a text.
#[napi(object)]
pub struct SearchMatches {
    pub files: Vec<String>,
    pub stats: ScanStats,
}

fn to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn stats(stats: Stats) -> ScanStats {
    ScanStats {
        files: to_i64(stats.files),
        bytes: to_i64(stats.bytes),
        lines: to_i64(stats.lines),
        skipped: to_i64(stats.skipped),
        parsed: to_i64(stats.parsed),
        invalid: to_i64(stats.invalid),
        matched: to_i64(stats.matched),
        errors: stats
            .errors
            .into_iter()
            .map(|e| FileError {
                path: e.path,
                message: e.message,
            })
            .collect(),
    }
}

fn table(table: Table) -> ScanTable {
    ScanTable {
        columns: table.columns,
        rows: table
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(Cell).collect())
            .collect(),
        stats: stats(table.stats),
    }
}

fn options(options: Option<ScanOptions>) -> Options {
    let o = options.unwrap_or_default();
    let defaults = Options::default();
    let extensions = o.extensions.map_or(defaults.extensions, |e| {
        if e.iter().any(|x| x == "*") {
            Vec::new()
        } else {
            e.into_iter()
                .map(|x| x.trim_start_matches('.').to_owned())
                .collect()
        }
    });
    Options {
        threads: o.threads.map(|t| t as usize),
        chunk_size: o.chunk_size.map(|c| c as usize),
        prefilter: o.prefilter.unwrap_or(defaults.prefilter),
        extensions,
        recursive: o.recursive.unwrap_or(defaults.recursive),
        // SAFETY: `mmap: true` is the caller's opt-in; `ScanOptions::mmap` states the contract.
        mmap: if o.mmap.unwrap_or(false) {
            unsafe { jsonlscan::Mmap::on() }
        } else {
            defaults.mmap
        },
        cancel: None,
    }
}

fn invalid(error: impl std::fmt::Display) -> Error {
    Error::new(Status::InvalidArg, error.to_string())
}

fn run_error(error: jsonlscan::Error) -> Error {
    match error {
        jsonlscan::Error::Spec(e) => invalid(e),
        other => Error::new(Status::GenericFailure, other.to_string()),
    }
}

enum Job {
    Scan(Spec),
    Aggregate(Spec),
}

/// A query run on libuv's thread pool.
pub struct QueryTask {
    paths: Vec<PathBuf>,
    job: Option<Job>,
    options: Options,
}

fn query<T: serde::de::DeserializeOwned>(spec: Spec) -> Result<T> {
    match spec {
        Spec::Json(value) => {
            serde_json::from_value(value).map_err(|e| invalid(format!("invalid query: {e}")))
        }
        Spec::OutOfRange => Err(invalid("invalid query: integer out of range")),
    }
}

fn run(paths: &[PathBuf], job: Job, options: &Options) -> Result<Table> {
    match job {
        Job::Scan(spec) => {
            let query: SelectQuery = query(spec)?;
            jsonlscan::scan(paths, &query, options).map_err(run_error)
        }
        Job::Aggregate(spec) => {
            let query: AggregateQuery = query(spec)?;
            jsonlscan::aggregate(paths, &query, options).map_err(run_error)
        }
    }
}

impl Task for QueryTask {
    type Output = Table;
    type JsValue = ScanTable;

    fn compute(&mut self) -> Result<Table> {
        let job = self
            .job
            .take()
            .ok_or_else(|| Error::new(Status::GenericFailure, "task ran twice"))?;
        run(&self.paths, job, &self.options)
    }

    fn resolve(&mut self, _env: Env, output: Table) -> Result<ScanTable> {
        Ok(table(output))
    }
}

/// A search run on libuv's thread pool.
pub struct SearchTask {
    paths: Vec<PathBuf>,
    needle: String,
    options: Options,
}

impl Task for SearchTask {
    type Output = jsonlscan::Matches;
    type JsValue = SearchMatches;

    fn compute(&mut self) -> Result<jsonlscan::Matches> {
        jsonlscan::search(&self.paths, self.needle.as_bytes(), &self.options).map_err(run_error)
    }

    fn resolve(&mut self, _env: Env, output: jsonlscan::Matches) -> Result<SearchMatches> {
        Ok(SearchMatches {
            files: output.files,
            stats: stats(output.stats),
        })
    }
}

fn paths(paths: Vec<String>) -> Vec<PathBuf> {
    paths.into_iter().map(PathBuf::from).collect()
}

/// The selected values of every line matching `spec.where`, in file order.
#[napi(ts_return_type = "Promise<ScanTable>")]
pub fn scan(
    paths: Vec<String>,
    #[napi(ts_arg_type = "SelectSpec")] spec: Spec,
    options: Option<ScanOptions>,
) -> AsyncTask<QueryTask> {
    AsyncTask::new(QueryTask {
        paths: self::paths(paths),
        job: Some(Job::Scan(spec)),
        options: self::options(options),
    })
}

/// Group the lines matching `spec.where` and aggregate each group.
#[napi(ts_return_type = "Promise<ScanTable>")]
pub fn aggregate(
    paths: Vec<String>,
    #[napi(ts_arg_type = "AggregateSpec")] spec: Spec,
    options: Option<ScanOptions>,
) -> AsyncTask<QueryTask> {
    AsyncTask::new(QueryTask {
        paths: self::paths(paths),
        job: Some(Job::Aggregate(spec)),
        options: self::options(options),
    })
}

/// The files containing `needle` (bytes, no parsing).
#[napi(ts_return_type = "Promise<SearchMatches>")]
pub fn search(
    paths: Vec<String>,
    needle: String,
    options: Option<ScanOptions>,
) -> AsyncTask<SearchTask> {
    AsyncTask::new(SearchTask {
        paths: self::paths(paths),
        needle,
        options: self::options(options),
    })
}

/// `scan`, blocking.
#[napi]
pub fn scan_sync(
    paths: Vec<String>,
    #[napi(ts_arg_type = "SelectSpec")] spec: Spec,
    options: Option<ScanOptions>,
) -> Result<ScanTable> {
    run(
        &self::paths(paths),
        Job::Scan(spec),
        &self::options(options),
    )
    .map(table)
}

/// `aggregate`, blocking.
#[napi]
pub fn aggregate_sync(
    paths: Vec<String>,
    #[napi(ts_arg_type = "AggregateSpec")] spec: Spec,
    options: Option<ScanOptions>,
) -> Result<ScanTable> {
    run(
        &self::paths(paths),
        Job::Aggregate(spec),
        &self::options(options),
    )
    .map(table)
}

/// `search`, blocking.
#[napi]
pub fn search_sync(
    paths: Vec<String>,
    needle: String,
    options: Option<ScanOptions>,
) -> Result<SearchMatches> {
    let matches = jsonlscan::search(
        &self::paths(paths),
        needle.as_bytes(),
        &self::options(options),
    )
    .map_err(run_error)?;
    Ok(SearchMatches {
        files: matches.files,
        stats: stats(matches.stats),
    })
}
