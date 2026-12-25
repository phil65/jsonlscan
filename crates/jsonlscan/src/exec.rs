//! Running queries over files in parallel.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use indexmap::IndexMap;
use memchr::memmem::Finder;
use rayon::prelude::*;
use serde::Serialize;

use crate::agg::AggState;
use crate::error::{Error, FileError, SpecError};
use crate::plan::{CExpr, CPred, Compiler, Fields, LineCtx, Prefilter};
use crate::query::{AggOp, AggregateQuery, SelectQuery};
use crate::source::{ChunkData, ChunkTask, Options, Sources, count_line_starts, read_chunk};
use crate::value::{GroupKey, GroupKeyRef, Val, ValRef, Value};

/// What a scan read. Problems with files and lines are counted here; they don't fail it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Stats {
    /// Files read (or tried).
    pub files: u64,
    /// Bytes of the lines read.
    pub bytes: u64,
    /// Non-blank lines.
    pub lines: u64,
    /// Lines the prefilter skipped without parsing (they can't match).
    pub skipped: u64,
    /// Lines parsed (only lines that passed the prefilter, and only when the query reads
    /// fields).
    pub parsed: u64,
    /// Parsed lines that aren't valid JSON (left out).
    pub invalid: u64,
    /// Lines matching `where`.
    pub matched: u64,
    /// Files (or directories) that couldn't be read, completely or at all.
    pub errors: Vec<FileError>,
}

impl Stats {
    fn merge(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.lines += other.lines;
        self.skipped += other.skipped;
        self.parsed += other.parsed;
        self.invalid += other.invalid;
        self.matched += other.matched;
        self.errors.extend(other.errors);
    }

    fn finish(&mut self, files: usize, mut listing_errors: Vec<FileError>) {
        self.files = files as u64;
        listing_errors.append(&mut self.errors);
        // A file split in chunks reports its error once.
        let mut seen = std::collections::HashSet::new();
        listing_errors.retain(|e| seen.insert(e.path.clone()));
        self.errors = listing_errors;
    }
}

/// The result of [`scan`] and [`aggregate`]: named columns and rows of values.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Table {
    /// The column names: the `select` names, or the `group_by` names then the aggregate names.
    pub columns: Vec<String>,
    /// The rows, in file order (groups: in the order they first appear).
    pub rows: Vec<Vec<Value>>,
    /// What was read.
    pub stats: Stats,
}

/// The result of [`search`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Matches {
    /// The files containing the text, in listing order.
    pub files: Vec<String>,
    /// What was read (`lines` etc. stay 0: lines aren't split).
    pub stats: Stats,
}

/// Process ID that initialized rayon's global pool (0 = not yet used).
/// After `fork()`, a child inherits the initialized global pool without its worker threads, so
/// running parallel work on it would deadlock; forked children use a fresh local pool instead.
static GLOBAL_POOL_PID: AtomicU32 = AtomicU32::new(0);

/// Run `body` on rayon's global pool or on a pool of `threads` threads.
fn in_pool<T: Send>(threads: Option<usize>, body: impl FnOnce() -> T + Send) -> Result<T, Error> {
    let n = match threads {
        Some(0) => return Err(SpecError::new("threads must be at least 1").into()),
        Some(n) => n,
        None => {
            let pid = std::process::id();
            let owner = match GLOBAL_POOL_PID.compare_exchange(
                0,
                pid,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => pid,
                Err(existing) => existing,
            };
            if owner == pid {
                return Ok(body());
            }
            // rayon's default, as for the global pool (`RAYON_NUM_THREADS`, or one per CPU)
            0
        }
    };
    Ok(rayon::ThreadPoolBuilder::new()
        .num_threads(n)
        .build()?
        .install(body))
}

/// The compiled parts every line goes through.
struct LinePlan {
    fields: Fields,
    filter: Option<CPred>,
    prefilter: Option<Prefilter>,
    uses_line: bool,
}

impl LinePlan {
    /// Evaluate every owned line of `chunk`; `on_match` gets the matching ones.
    fn run_chunk(
        &self,
        chunk: &ChunkData,
        file: &str,
        first_line_no: u64,
        cancel: Option<&AtomicBool>,
        stats: &mut Stats,
        mut on_match: impl FnMut(&LineCtx<'_>),
    ) {
        stats.bytes += chunk.owned_len();
        'lines: for (line_no, (offset, mut line)) in (first_line_no + 1..).zip(chunk.lines()) {
            if line_no & 1023 == 0 && cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return;
            }
            if offset == 0 {
                line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            stats.lines += 1;
            if let Some(prefilter) = &self.prefilter
                && !prefilter.passes(line)
            {
                stats.skipped += 1;
                continue;
            }
            let lazies;
            let slots: Vec<Option<ValRef<'_>>> = if self.fields.is_empty() {
                Vec::new()
            } else {
                stats.parsed += 1;
                let Some(extracted) = self.fields.extract(line) else {
                    stats.invalid += 1;
                    continue;
                };
                lazies = extracted;
                let mut slots = Vec::with_capacity(lazies.len());
                for lazy in &lazies {
                    match lazy {
                        Some(lv) => {
                            let Some(val) = ValRef::from_lazy(lv) else {
                                stats.invalid += 1;
                                continue 'lines;
                            };
                            slots.push(Some(val));
                        }
                        None => slots.push(None),
                    }
                }
                slots
            };
            let ctx = LineCtx {
                line,
                file,
                line_no: if self.uses_line { line_no } else { 0 },
                offset,
                slots: &slots,
            };
            if self.filter.as_ref().is_none_or(|f| f.eval(&ctx)) {
                stats.matched += 1;
                on_match(&ctx);
            }
        }
    }
}

/// The chunks of `sources`, each with the number of lines before it in its file (when line
/// numbers are needed).
fn plan_chunks(
    sources: &Sources,
    options: &Options,
    uses_line: bool,
) -> (Vec<(ChunkTask, u64)>, Vec<FileError>) {
    let tasks = sources.chunks(options.effective_chunk_size());
    if !uses_line {
        return (tasks.into_iter().map(|t| (t, 0)).collect(), Vec::new());
    }
    let counts: Vec<Result<u64, FileError>> = tasks
        .par_iter()
        .map(|t| {
            if options.is_cancelled() {
                return Ok(0);
            }
            count_line_starts(&sources.paths[t.file as usize], *t).map_err(|e| FileError {
                path: sources.names[t.file as usize].clone(),
                message: e.to_string(),
            })
        })
        .collect();
    let mut errors = Vec::new();
    let mut before = 0;
    let mut current_file = u32::MAX;
    let mut out = Vec::with_capacity(tasks.len());
    for (task, count) in tasks.into_iter().zip(counts) {
        if task.file != current_file {
            current_file = task.file;
            before = 0;
        }
        out.push((task, before));
        match count {
            Ok(n) => before += n,
            Err(e) => errors.push(e),
        }
    }
    (out, errors)
}

fn file_error(sources: &Sources, file: u32, error: &std::io::Error) -> FileError {
    FileError {
        path: sources.names[file as usize].clone(),
        message: error.to_string(),
    }
}

fn compile_filter(
    compiler: &mut Compiler,
    filter: Option<&crate::query::Predicate>,
    options: &Options,
) -> (Option<CPred>, Option<Prefilter>) {
    let compiled = filter.map(|f| compiler.pred(f));
    let prefilter = filter
        .filter(|_| options.prefilter)
        .map(Prefilter::new)
        .filter(|p| !p.is_empty());
    (compiled, prefilter)
}

/// The selected values of every line matching the query, in file order.
///
/// `paths` are files or directories (searched for `options.extensions`).
///
/// # Errors
/// When the query is invalid or the thread pool can't start; unreadable files and invalid
/// lines are only counted in the stats.
pub fn scan(paths: &[PathBuf], query: &SelectQuery, options: &Options) -> Result<Table, Error> {
    query.validate()?;
    let mut compiler = Compiler::new();
    let (filter, prefilter) = compile_filter(&mut compiler, query.filter.as_ref(), options);
    let columns: Vec<CExpr> = query.select.values().map(|e| compiler.expr(e)).collect();
    let (fields, uses_line) = compiler.finish();
    let plan = LinePlan {
        fields,
        filter,
        prefilter,
        uses_line,
    };
    let sources = Sources::expand(paths, options);
    if options.is_cancelled() {
        return Err(Error::Cancelled);
    }

    let (rows, mut stats) = in_pool(options.threads, || {
        let (tasks, count_errors) = plan_chunks(&sources, options, plan.uses_line);
        let cancel = options.cancel.as_deref();
        let parts: Vec<(Vec<Vec<Val>>, Stats)> = tasks
            .par_iter()
            .map(|(task, before)| {
                let mut stats = Stats::default();
                let mut rows = Vec::new();
                if options.is_cancelled() {
                    return (rows, stats);
                }
                match read_chunk(
                    &sources.paths[task.file as usize],
                    *task,
                    options.mmap.is_on(),
                ) {
                    Ok(Some(chunk)) => plan.run_chunk(
                        &chunk,
                        &sources.names[task.file as usize],
                        *before,
                        cancel,
                        &mut stats,
                        |ctx| {
                            rows.push(
                                columns
                                    .iter()
                                    .map(|c| c.eval(ctx).map_or(Val::Null, |v| v.to_owned()))
                                    .collect(),
                            );
                        },
                    ),
                    Ok(None) => {}
                    Err(e) => stats.errors.push(file_error(&sources, task.file, &e)),
                }
                (rows, stats)
            })
            .collect();
        let mut stats = Stats {
            errors: count_errors,
            ..Stats::default()
        };
        let mut rows = Vec::with_capacity(parts.iter().map(|(r, _)| r.len()).sum());
        for (part_rows, part_stats) in parts {
            rows.extend(part_rows);
            stats.merge(part_stats);
        }
        (rows, stats)
    })?;
    if options.is_cancelled() {
        return Err(Error::Cancelled);
    }
    stats.finish(sources.names.len(), sources.errors);
    let rows = rows
        .into_iter()
        .map(|row: Vec<Val>| row.into_iter().map(Val::into_value).collect())
        .collect();
    Ok(Table {
        columns: query.select.keys().cloned().collect(),
        rows,
        stats,
    })
}

/// One compiled aggregate.
struct CAgg {
    op: AggOp,
    expr: Option<CExpr>,
    filter: Option<CPred>,
}

type Groups = IndexMap<GroupKey, Vec<AggState>>;

fn merge_groups(mut left: (Groups, Stats), right: (Groups, Stats)) -> (Groups, Stats) {
    let (groups, stats) = &mut left;
    for (key, states) in right.0 {
        match groups.get_mut(&key) {
            Some(existing) => {
                for (state, later) in existing.iter_mut().zip(states) {
                    state.merge(later);
                }
            }
            None => {
                groups.insert(key, states);
            }
        }
    }
    stats.merge(right.1);
    left
}

/// Group the lines matching the query and aggregate each group.
///
/// Groups come in the order their first line appears (files in listing order, lines in file
/// order); `first` and `last` follow the same order.
///
/// # Errors
/// When the query is invalid or the thread pool can't start; unreadable files and invalid
/// lines are only counted in the stats.
pub fn aggregate(
    paths: &[PathBuf],
    query: &AggregateQuery,
    options: &Options,
) -> Result<Table, Error> {
    query.validate()?;
    let mut compiler = Compiler::new();
    let (filter, prefilter) = compile_filter(&mut compiler, query.filter.as_ref(), options);
    let keys: Vec<CExpr> = query.group_by.values().map(|e| compiler.expr(e)).collect();
    let aggs: Vec<CAgg> = query
        .aggregate
        .values()
        .map(|a| CAgg {
            op: a.op,
            expr: a.expr.as_ref().map(|e| compiler.expr(e)),
            filter: a.filter.as_ref().map(|f| compiler.pred(f)),
        })
        .collect();
    let (fields, uses_line) = compiler.finish();
    let plan = LinePlan {
        fields,
        filter,
        prefilter,
        uses_line,
    };
    let sources = Sources::expand(paths, options);
    if options.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let new_states = || aggs.iter().map(|a| AggState::new(a.op)).collect::<Vec<_>>();

    let (groups, mut stats) = in_pool(options.threads, || {
        let (tasks, count_errors) = plan_chunks(&sources, options, plan.uses_line);
        let cancel = options.cancel.as_deref();
        let (groups, mut stats) = tasks
            .par_iter()
            // One group map per run of chunks a thread takes (not per chunk): `fold` goes
            // through each run in order.
            .fold(
                || (Groups::new(), Stats::default()),
                |(mut groups, mut stats), (task, before)| {
                    if options.is_cancelled() {
                        return (groups, stats);
                    }
                    match read_chunk(
                        &sources.paths[task.file as usize],
                        *task,
                        options.mmap.is_on(),
                    ) {
                        Ok(Some(chunk)) => {
                            plan.run_chunk(
                                &chunk,
                                &sources.names[task.file as usize],
                                *before,
                                cancel,
                                &mut stats,
                                |ctx| {
                                    let key_values: Vec<Option<ValRef<'_>>> =
                                        keys.iter().map(|k| k.eval(ctx)).collect();
                                    let lookup = GroupKeyRef(&key_values);
                                    let states = match groups.get_index_of(&lookup) {
                                        Some(i) => &mut groups[i],
                                        None => groups
                                            .entry(lookup.to_owned())
                                            .or_insert_with(new_states),
                                    };
                                    for (state, agg) in states.iter_mut().zip(&aggs) {
                                        if agg.filter.as_ref().is_some_and(|f| !f.eval(ctx)) {
                                            continue;
                                        }
                                        let value = agg.expr.as_ref().and_then(|e| e.eval(ctx));
                                        state.update(value, agg.expr.is_none());
                                    }
                                },
                            );
                        }
                        Ok(None) => {}
                        Err(e) => stats.errors.push(file_error(&sources, task.file, &e)),
                    }
                    (groups, stats)
                },
            )
            // rayon's `reduce` combines adjacent results left to right (it needs `op` to be
            // associative, not commutative): groups keep the order of their first line.
            .reduce(|| (Groups::new(), Stats::default()), merge_groups);
        stats.errors.splice(0..0, count_errors);
        (groups, stats)
    })?;
    if options.is_cancelled() {
        return Err(Error::Cancelled);
    }
    stats.finish(sources.names.len(), sources.errors);

    let mut groups = groups;
    if keys.is_empty() && groups.is_empty() {
        groups.insert(GroupKey(Box::new([])), new_states());
    }
    let rows = groups
        .into_iter()
        .map(|(key, states)| {
            key.0
                .into_vec()
                .into_iter()
                .map(Val::into_value)
                .chain(states.into_iter().map(AggState::finish))
                .collect()
        })
        .collect();
    let columns = query
        .group_by
        .keys()
        .chain(query.aggregate.keys())
        .cloned()
        .collect();
    Ok(Table {
        columns,
        rows,
        stats,
    })
}

/// The files with a line containing `needle` (bytes, no parsing), in listing order.
///
/// # Errors
/// When `needle` is empty or contains a line break, or the thread pool can't start.
pub fn search(paths: &[PathBuf], needle: &[u8], options: &Options) -> Result<Matches, Error> {
    if needle.is_empty() {
        return Err(SpecError::new("search needs a non-empty needle").into());
    }
    // Lines are searched one by one (a chunk holds whole lines, not their breaks).
    if needle.contains(&b'\n') {
        return Err(SpecError::new("a search needle can't contain a line break").into());
    }
    let finder = Finder::new(needle);
    let sources = Sources::expand(paths, options);
    if options.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let found: Vec<AtomicBool> = sources
        .names
        .iter()
        .map(|_| AtomicBool::new(false))
        .collect();
    let mut stats = in_pool(options.threads, || {
        sources
            .chunks(options.effective_chunk_size())
            .par_iter()
            .map(|task| {
                let mut stats = Stats::default();
                if options.is_cancelled() {
                    return stats;
                }
                // Another chunk of this file found it already.
                if found[task.file as usize].load(Ordering::Relaxed) {
                    return stats;
                }
                match read_chunk(
                    &sources.paths[task.file as usize],
                    *task,
                    options.mmap.is_on(),
                ) {
                    Ok(Some(chunk)) => {
                        stats.bytes += chunk.owned_len();
                        if finder.find(chunk.owned_bytes()).is_some() {
                            found[task.file as usize].store(true, Ordering::Relaxed);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => stats.errors.push(file_error(&sources, task.file, &e)),
                }
                stats
            })
            .reduce(Stats::default, |mut a, b| {
                a.merge(b);
                a
            })
    })?;
    if options.is_cancelled() {
        return Err(Error::Cancelled);
    }
    stats.finish(sources.names.len(), sources.errors);
    let files = sources
        .names
        .iter()
        .zip(&found)
        .filter(|(_, f)| f.load(Ordering::Relaxed))
        .map(|(name, _)| name.clone())
        .collect();
    Ok(Matches { files, stats })
}
