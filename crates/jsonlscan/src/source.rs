//! Finding the files and reading them in chunks of whole lines.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::FileError;

/// How a scan finds and reads its files.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Map files into memory instead of reading them: no copy out of the page cache, faster
    /// when many threads read cached files. Only for files nobody truncates while they are
    /// scanned (appending is fine): reading a mapped page past a file's new end kills the
    /// process (SIGBUS).
    pub mmap: bool,
}

impl Options {
    /// The chunk size in effect.
    #[must_use]
    pub fn effective_chunk_size(&self) -> usize {
        self.chunk_size
            .unwrap_or(if self.mmap {
                8 * 1024 * 1024
            } else {
                256 * 1024
            })
            .max(1)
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
            mmap: false,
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
            match std::fs::metadata(input) {
                Ok(meta) if meta.is_dir() => sources.walk(input, options, &mut seen),
                Ok(meta) => sources.add(input.clone(), meta.len(), &mut seen),
                Err(e) => sources.error(input, &e),
            }
        }
        sources
    }

    fn add(&mut self, path: PathBuf, size: u64, seen: &mut HashSet<PathBuf>) {
        if seen.insert(path.clone()) {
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
    /// Mapped from the file ([`Options::mmap`]).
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

const EXTEND_STEP: usize = 64 * 1024;

fn read_full(file: &mut File, buf: &mut Vec<u8>, want: usize) -> io::Result<usize> {
    let before = buf.len();
    file.by_ref().take(want as u64).read_to_end(buf)?;
    Ok(buf.len() - before)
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
    let span = usize::try_from(task.end - from).expect("chunk fits in memory");
    let mut buf = Vec::with_capacity(span + EXTEND_STEP);
    let got = read_full(&mut file, &mut buf, span)?;
    let lead = usize::from(task.start > 0);
    if got <= lead {
        // Empty, or the file shrank below the chunk.
        return Ok(None);
    }
    // Finish the last owned line, which may run past the chunk.
    if got == span && buf.last() != Some(&b'\n') {
        loop {
            let at = buf.len();
            let n = read_full(&mut file, &mut buf, EXTEND_STEP)?;
            if n == 0 || memchr::memchr(b'\n', &buf[at..]).is_some() {
                break;
            }
        }
    }
    Ok(ChunkData::new(Bytes::Read(buf), lead, got, from))
}

fn map_chunk(path: &Path, task: ChunkTask) -> io::Result<Option<ChunkData>> {
    let file = File::open(path)?;
    // The size now, not when the files were listed: mapping past the end faults on access.
    let size = file.metadata()?.len();
    let from = task.start.saturating_sub(1);
    if from >= size {
        return Ok(None);
    }
    let len = usize::try_from(size - from).expect("file fits in the address space");
    // SAFETY: the map is only read. If another process truncates the file while it is
    // mapped, reading past the new end faults (SIGBUS); `Options::mmap` documents this and is
    // off by default.
    let map = unsafe {
        memmap2::MmapOptions::new()
            .offset(from)
            .len(len)
            .map(&file)?
    };
    #[cfg(unix)]
    {
        // A hint only: reading ahead helps a front-to-back scan.
        let _ = map.advise(memmap2::Advice::Sequential);
    }
    let lead = usize::from(task.start > 0);
    let owned = usize::try_from(task.end - from)
        .expect("chunk fits in memory")
        .min(len);
    if owned <= lead {
        return Ok(None);
    }
    Ok(ChunkData::new(Bytes::Mapped(map), lead, owned, from))
}

impl ChunkData {
    /// A chunk whose bytes start one byte before the task when `lead` is 1, with `owned_end`
    /// bytes of the task's range (plus `lead`) available.
    fn new(bytes: Bytes, lead: usize, owned_end: usize, base: u64) -> Option<Self> {
        let mut chunk = Self {
            bytes,
            first_line: lead,
            owned_end,
            base,
        };
        if lead == 1 && chunk.buf()[0] != b'\n' {
            // The previous chunk's last line runs into this one: skip to the next line.
            match memchr::memchr(b'\n', &chunk.buf()[lead..]) {
                Some(pos) if lead + pos + 1 < owned_end => chunk.first_line = lead + pos + 1,
                _ => return None,
            }
        }
        Some(chunk)
    }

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

    /// The bytes of the owned lines (for searching without splitting lines).
    pub(crate) fn owned_bytes(&self) -> &[u8] {
        // The last owned line ends at the first line break at or after `owned_end - 1`.
        let buf = self.buf();
        let tail = self.owned_end.saturating_sub(1).max(self.first_line);
        let end = memchr::memchr(b'\n', &buf[tail..]).map_or(buf.len(), |i| tail + i);
        &buf[self.first_line..end]
    }
}

/// How many lines start in `task` (for line numbers): positions `p` in the range where `p` is
/// 0 or follows a line break.
pub(crate) fn count_line_starts(path: &Path, task: ChunkTask) -> io::Result<u64> {
    let mut file = File::open(path)?;
    let from = task.start.saturating_sub(1);
    file.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    // Bytes from..end-1: a break at p makes p+1 a line start, which must be < end.
    let want = usize::try_from(task.end - 1 - from).expect("chunk fits in memory");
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
