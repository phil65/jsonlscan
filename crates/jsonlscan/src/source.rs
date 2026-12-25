//! Finding the files and reading them in chunks of whole lines.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::FileError;

/// How a scan finds and reads its files.
#[derive(Debug, Clone)]
pub struct Options {
    /// Worker threads; `None` for one per CPU (rayon's global pool).
    pub threads: Option<usize>,
    /// Files are split into chunks of about this many bytes, read in parallel. `None`: 256 KiB
    /// when reading (small reads stay in the CPU cache for the parser), 8 MiB with `mmap`
    /// (every mapping costs a system call and page-table setup).
    pub chunk_size: Option<usize>,
    /// Skip lines that can't match without parsing them (see the README); off only to rule
    /// it out when debugging.
    pub prefilter: bool,
    /// The file extensions taken from directories (without the dot); empty for every file.
    /// Files listed directly are always read.
    pub extensions: Vec<String>,
    /// Whether directories are searched recursively.
    pub recursive: bool,
    /// Map files instead of reading them (only `unsafe` code can turn it on).
    pub mmap: Mmap,
    /// Cooperative cancellation flag; when set to `true`, a running query stops promptly and
    /// returns [`crate::Error::Cancelled`].
    pub cancel: Option<Arc<AtomicBool>>,
}

impl PartialEq for Options {
    fn eq(&self, other: &Self) -> bool {
        self.threads == other.threads
            && self.chunk_size == other.chunk_size
            && self.prefilter == other.prefilter
            && self.extensions == other.extensions
            && self.recursive == other.recursive
            && self.mmap == other.mmap
            && match (&self.cancel, &other.cancel) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Eq for Options {}

/// Whether files are mapped into memory instead of read: no copy out of the page cache,
/// faster when many threads read cached files. Off by default; [`Mmap::on`] is `unsafe`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mmap(bool);

impl Mmap {
    /// Read files (the default).
    pub const OFF: Self = Self(false);

    /// Map files.
    ///
    /// # Safety
    /// While a scan runs, no process may truncate the files or change bytes already in them
    /// (appending is fine). Reading a mapped page past a file's new end kills the process
    /// (SIGBUS), and bytes changing under a mapping break Rust's aliasing rules.
    #[must_use]
    pub const unsafe fn on() -> Self {
        Self(true)
    }

    /// Whether files are mapped.
    #[must_use]
    pub const fn is_on(self) -> bool {
        self.0
    }
}

impl Options {
    /// The chunk size in effect.
    #[must_use]
    pub fn effective_chunk_size(&self) -> usize {
        self.chunk_size
            .unwrap_or(if self.mmap.is_on() {
                8 * 1024 * 1024
            } else {
                256 * 1024
            })
            .max(1)
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            threads: None,
            chunk_size: None,
            prefilter: true,
            extensions: vec!["jsonl".to_owned()],
            recursive: true,
            mmap: Mmap::OFF,
            cancel: None,
        }
    }
}

/// The files of a scan.
pub(crate) struct Sources {
    /// Display paths, by file index.
    pub names: Vec<String>,
    pub paths: Vec<PathBuf>,
    pub sizes: Vec<u64>,
    pub errors: Vec<FileError>,
}

impl Sources {
    /// Expand `inputs`: files as they are, directories to their files (sorted by name).
    pub(crate) fn expand(inputs: &[PathBuf], options: &Options) -> Self {
        let mut sources = Self {
            names: Vec::new(),
            paths: Vec::new(),
            sizes: Vec::new(),
            errors: Vec::new(),
        };
        let mut seen = HashSet::new();
        for input in inputs {
            if options.is_cancelled() {
                break;
            }
            match std::fs::metadata(input) {
                Ok(meta) if meta.is_dir() => sources.walk(input, options, &mut seen),
                Ok(meta) if meta.is_file() => sources.add(input.clone(), meta.len(), &mut seen),
                // A pipe or device has no size to split into chunks.
                Ok(_) => sources.error(
                    input,
                    &io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a regular file (pipes and devices can't be read in chunks)",
                    ),
                ),
                Err(e) => sources.error(input, &e),
            }
        }
        sources
    }

    /// Add a file, unless it was added by another path (relative and absolute, or a symlink).
    fn add(&mut self, path: PathBuf, size: u64, seen: &mut HashSet<PathBuf>) {
        if seen.insert(std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone())) {
            self.names.push(path.to_string_lossy().into_owned());
            self.paths.push(path);
            self.sizes.push(size);
        }
    }

    fn error(&mut self, path: &Path, error: &io::Error) {
        self.errors.push(FileError {
            path: path.to_string_lossy().into_owned(),
            message: error.to_string(),
        });
    }

    fn walk(&mut self, dir: &Path, options: &Options, seen: &mut HashSet<PathBuf>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => return self.error(dir, &e),
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            if options.is_cancelled() {
                return;
            }
            let path = entry.path();
            // Symlinked directories aren't followed (they could loop); symlinked files are.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if options.recursive {
                    self.walk(&path, options, seen);
                }
                continue;
            }
            let wanted = options.extensions.is_empty()
                || path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| options.extensions.iter().any(|x| x.eq_ignore_ascii_case(e)));
            if !wanted {
                continue;
            }
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => self.add(path, meta.len(), seen),
                Ok(_) => {}
                Err(e) => self.error(&path, &e),
            }
        }
    }

    /// The chunks to read: every file split into ranges of about `chunk_size` bytes.
    pub(crate) fn chunks(&self, chunk_size: usize) -> Vec<ChunkTask> {
        let chunk_size = chunk_size as u64;
        let mut tasks = Vec::new();
        for (file, &size) in self.sizes.iter().enumerate() {
            let file = u32::try_from(file).expect("fewer than 2^32 files");
            let mut start = 0;
            while start < size {
                let end = (start + chunk_size).min(size);
                tasks.push(ChunkTask { file, start, end });
                start = end;
            }
        }
        tasks
    }
}

/// A byte range of a file. It owns the lines that start in it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChunkTask {
    pub file: u32,
    pub start: u64,
    pub end: u64,
}

/// Where a chunk's bytes live.
enum Bytes {
    /// Read into memory.
    Read(Vec<u8>),
    /// Mapped from the file ([`Mmap::on`]).
    Mapped(memmap2::Mmap),
}

/// The bytes of a chunk: the owned lines, plus the rest of the last one.
pub(crate) struct ChunkData {
    bytes: Bytes,
    /// Where the first owned line starts in `buf`.
    first_line: usize,
    /// Lines starting at or after this position in `buf` belong to the next chunk.
    owned_end: usize,
    /// The file offset of `buf[0]`.
    base: u64,
}

/// The first read past a chunk, to finish its last line (doubling while the line goes on):
/// a typical line ends within it, and copying more is waste.
const EXTEND_STEP: usize = 8 * 1024;

/// A mapping covers the chunk plus this much, for its last line; a longer last line is mapped
/// again up to the end of the file.
const MAP_MARGIN: u64 = 1024 * 1024;

fn read_full(file: &mut File, buf: &mut Vec<u8>, want: usize) -> io::Result<usize> {
    let before = buf.len();
    file.by_ref().take(want as u64).read_to_end(buf)?;
    Ok(buf.len() - before)
}

fn too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::OutOfMemory,
        "a line doesn't fit in the address space",
    )
}

/// Where the first line owned by a chunk starts in `buf`, which begins one byte before the
/// chunk when `lead` is 1. `None` when the previous chunk's last line runs through the whole
/// owned range `..owned_end`.
fn first_line_start(buf: &[u8], lead: usize, owned_end: usize) -> Option<usize> {
    if lead == 0 || buf[0] == b'\n' {
        return Some(lead);
    }
    let pos = memchr::memchr(b'\n', &buf[lead..owned_end])?;
    let start = lead + pos + 1;
    (start < owned_end).then_some(start)
}

/// Read the lines `task` owns. `None` when no line starts in it.
pub(crate) fn read_chunk(
    path: &Path,
    task: ChunkTask,
    mmap: bool,
) -> io::Result<Option<ChunkData>> {
    if mmap {
        return map_chunk(path, task);
    }
    let mut file = File::open(path)?;
    // One byte before the chunk tells whether a line starts at its first byte.
    let from = task.start.saturating_sub(1);
    file.seek(SeekFrom::Start(from))?;
    let span = usize::try_from(task.end - from).map_err(|_| too_large())?;
    let mut buf = Vec::with_capacity(span + EXTEND_STEP);
    let got = read_full(&mut file, &mut buf, span)?;
    let lead = usize::from(task.start > 0);
    if got <= lead {
        // Empty, or the file shrank below the chunk.
        return Ok(None);
    }
    // Before reading on: a chunk inside one long line owns nothing.
    let Some(first_line) = first_line_start(&buf, lead, got) else {
        return Ok(None);
    };
    // Finish the last owned line, which may run past the chunk.
    if got == span && buf.last() != Some(&b'\n') {
        let mut step = EXTEND_STEP;
        loop {
            let at = buf.len();
            let n = read_full(&mut file, &mut buf, step)?;
            if n == 0 || memchr::memchr(b'\n', &buf[at..]).is_some() {
                break;
            }
            step = step.saturating_mul(2);
        }
    }
    Ok(Some(ChunkData {
        bytes: Bytes::Read(buf),
        first_line,
        owned_end: got,
        base: from,
    }))
}

/// Map `from..to` of `file`.
fn map_range(file: &File, from: u64, to: u64) -> io::Result<memmap2::Mmap> {
    let len = usize::try_from(to - from).map_err(|_| too_large())?;
    // SAFETY: the caller opted in with `Mmap::on`, whose contract is that nobody
    // truncates or rewrites the file while it is scanned. Bytes appended after `to` aren't
    // mapped.
    let map = unsafe {
        memmap2::MmapOptions::new()
            .offset(from)
            .len(len)
            .map(file)?
    };
    #[cfg(unix)]
    {
        // A hint only: reading ahead helps a front-to-back scan.
        let _ = map.advise(memmap2::Advice::Sequential);
    }
    Ok(map)
}

fn map_chunk(path: &Path, task: ChunkTask) -> io::Result<Option<ChunkData>> {
    let file = File::open(path)?;
    // The size now, not when the files were listed: mapping past the end faults on access.
    let size = file.metadata()?.len();
    let from = task.start.saturating_sub(1);
    if from >= size {
        return Ok(None);
    }
    let mut to = size.min(task.end.saturating_add(MAP_MARGIN));
    let mut map = map_range(&file, from, to)?;
    let lead = usize::from(task.start > 0);
    let owned_end = usize::try_from(task.end.min(size) - from).map_err(|_| too_large())?;
    if owned_end <= lead {
        return Ok(None);
    }
    let Some(first_line) = first_line_start(&map, lead, owned_end) else {
        return Ok(None);
    };
    // The last owned line must end inside the mapping (or at the end of the file).
    let tail = (owned_end - 1).max(first_line);
    if to < size && memchr::memchr(b'\n', &map[tail..]).is_none() {
        to = size;
        map = map_range(&file, from, to)?;
    }
    Ok(Some(ChunkData {
        bytes: Bytes::Mapped(map),
        first_line,
        owned_end,
        base: from,
    }))
}

impl ChunkData {
    fn buf(&self) -> &[u8] {
        match &self.bytes {
            Bytes::Read(buf) => buf,
            Bytes::Mapped(map) => map,
        }
    }

    /// The owned lines: (offset of the line in the file, text without the line break).
    pub(crate) fn lines(&self) -> impl Iterator<Item = (u64, &[u8])> {
        let mut pos = self.first_line;
        std::iter::from_fn(move || {
            if pos >= self.owned_end {
                return None;
            }
            let buf = self.buf();
            let start = pos;
            let end = memchr::memchr(b'\n', &buf[start..]).map_or(buf.len(), |i| start + i);
            pos = end + 1;
            let mut line = &buf[start..end];
            if let [rest @ .., b'\r'] = line {
                line = rest;
            }
            Some((self.base + start as u64, line))
        })
    }

    /// Where the last owned line ends in `buf` (at its line break, or the end of the data).
    fn owned_lines_end(&self) -> usize {
        let buf = self.buf();
        let tail = (self.owned_end - 1).max(self.first_line);
        memchr::memchr(b'\n', &buf[tail..]).map_or(buf.len(), |i| tail + i)
    }

    /// The bytes of the owned lines, without the last line break (for searching).
    pub(crate) fn owned_bytes(&self) -> &[u8] {
        &self.buf()[self.first_line..self.owned_lines_end()]
    }

    /// How many bytes of the file the owned lines take, line breaks included.
    pub(crate) fn owned_len(&self) -> u64 {
        let end = self.owned_lines_end();
        (end - self.first_line + usize::from(end < self.buf().len())) as u64
    }
}

/// How many lines start in `task` (for line numbers): positions `p` in the range where `p` is
/// 0 or follows a line break.
pub(crate) fn count_line_starts(path: &Path, task: ChunkTask) -> io::Result<u64> {
    let mut file = File::open(path)?;
    let from = task.start.saturating_sub(1);
    file.seek(SeekFrom::Start(from))?;
    // Bytes from..end-1: a break at p makes p+1 a line start, which must be < end.
    let want = usize::try_from(task.end - 1 - from).map_err(|_| too_large())?;
    let mut buf = Vec::with_capacity(want);
    read_full(&mut file, &mut buf, want)?;
    let breaks = memchr::memchr_iter(b'\n', &buf).count() as u64;
    Ok(breaks + u64::from(task.start == 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn chunk_lines(content: &[u8], chunk_size: usize) -> Vec<(u64, String)> {
        let read = chunk_lines_with(content, chunk_size, false);
        let mapped = chunk_lines_with(content, chunk_size, true);
        assert_eq!(
            read, mapped,
            "read and mmap differ at chunk size {chunk_size}"
        );
        read
    }

    fn chunk_lines_with(content: &[u8], chunk_size: usize, mmap: bool) -> Vec<(u64, String)> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content).unwrap();
        let sources = Sources::expand(&[file.path().to_path_buf()], &Options::default());
        let mut lines = Vec::new();
        let mut starts = 0;
        for task in sources.chunks(chunk_size) {
            starts += count_line_starts(file.path(), task).unwrap();
            if let Some(chunk) = read_chunk(file.path(), task, mmap).unwrap() {
                lines.extend(
                    chunk
                        .lines()
                        .map(|(o, l)| (o, String::from_utf8(l.to_vec()).unwrap())),
                );
            }
        }
        // Every physical line is counted once (a final break opens no new line).
        let physical = if content.is_empty() {
            0
        } else {
            content.split(|b| *b == b'\n').count() as u64 - u64::from(content.ends_with(b"\n"))
        };
        assert_eq!(starts, physical, "line starts for chunk size {chunk_size}");
        lines
    }

    #[test]
    fn every_line_is_read_once_at_any_chunk_size() {
        let content = b"{\"a\":1}\n\n{\"b\":22}\r\n{\"c\":333}\nlast";
        let expected = chunk_lines(content, 1 << 20);
        assert_eq!(
            expected,
            [
                (0, "{\"a\":1}".to_owned()),
                (8, String::new()),
                (9, "{\"b\":22}".to_owned()),
                (19, "{\"c\":333}".to_owned()),
                (29, "last".to_owned())
            ]
        );
        for size in 1..content.len() + 2 {
            assert_eq!(chunk_lines(content, size), expected, "chunk size {size}");
        }
    }

    #[test]
    fn trailing_newline_and_empty_file() {
        assert_eq!(chunk_lines(b"x\n", 1), [(0, "x".to_owned())]);
        assert!(chunk_lines(b"", 4).is_empty());
        assert_eq!(
            chunk_lines(b"\n\n", 1),
            [(0, String::new()), (1, String::new())]
        );
    }

    #[test]
    fn owned_bytes_cover_whole_lines() {
        let content = b"aa\nbbbb\ncc\n";
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content).unwrap();
        let sources = Sources::expand(&[file.path().to_path_buf()], &Options::default());
        for mmap in [false, true] {
            let parts: Vec<String> = sources
                .chunks(4)
                .into_iter()
                .filter_map(|t| read_chunk(file.path(), t, mmap).unwrap())
                .map(|c| String::from_utf8(c.owned_bytes().to_vec()).unwrap())
                .collect();
            assert_eq!(parts, ["aa\nbbbb", "cc"], "mmap: {mmap}");
        }
    }

    #[test]
    fn a_file_is_added_once_by_whatever_path() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        std::fs::write(logs.join("a.jsonl"), "{}\n").unwrap();
        std::fs::write(logs.join("b.jsonl"), "{}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("b.jsonl", logs.join("latest.jsonl")).unwrap();
        let inputs = [
            logs.join("b.jsonl"),
            logs.clone(),
            logs.join("..").join("logs"),
            dir.path().join("logs/../logs/a.jsonl"),
        ];
        let sources = Sources::expand(&inputs, &Options::default());
        assert_eq!(sources.paths, [logs.join("b.jsonl"), logs.join("a.jsonl")]);
        assert!(sources.errors.is_empty());
    }

    #[test]
    fn directories_expand_sorted_with_extension_filter() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        for name in ["b.jsonl", "a.jsonl", "c.txt", "sub/d.JSONL"] {
            std::fs::write(dir.path().join(name), "{}\n").unwrap();
        }
        let sources = Sources::expand(
            &[dir.path().to_path_buf(), dir.path().join("c.txt")],
            &Options::default(),
        );
        let names: Vec<_> = sources
            .paths
            .iter()
            .map(|p| {
                p.strip_prefix(dir.path())
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(names, ["a.jsonl", "b.jsonl", "sub/d.JSONL", "c.txt"]);
        let flat = Options {
            recursive: false,
            ..Options::default()
        };
        assert_eq!(
            Sources::expand(&[dir.path().to_path_buf()], &flat)
                .paths
                .len(),
            2
        );
        let missing = Sources::expand(&[dir.path().join("nope")], &Options::default());
        assert_eq!(missing.errors.len(), 1);
    }
}
