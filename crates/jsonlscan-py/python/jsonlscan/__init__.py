"""Parallel filter, projection and aggregation over JSON Lines files.

A Rust core reads files in chunks on all cores, skips lines that can't match without parsing
them, and parses the rest only as far as the fields a query reads. Results are small: the
selected values of matching lines (:func:`scan`), one row per group (:func:`aggregate`), or the
files containing a text (:func:`search`). The interpreter is released while a query runs.

Example:
    >>> import jsonlscan as js
    >>> table = js.aggregate(
    ...     "~/.claude/projects",
    ...     where=js.field("type").is_in(["user", "assistant"]),
    ...     group_by={"file": js.file()},
    ...     aggregate={"messages": js.count(), "last": js.max("timestamp")},
    ... )  # doctest: +SKIP
"""

import os
from dataclasses import dataclass
from dataclasses import field as dataclass_field
from pathlib import Path
from typing import TYPE_CHECKING, Any

from jsonlscan import _jsonlscan
from jsonlscan._builders import (
    Aggregate,
    AggregateLike,
    Expr,
    ExprLike,
    JsonValue,
    Predicate,
    PredicateLike,
    Scalar,
    ValueType,
    aggregate_spec,
    all_of,
    any_of,
    count,
    distinct,
    expr_spec,
    field,
    file,
    first,
    last,
    line,
    line_contains,
    max,
    min,
    offset,
    predicate_spec,
    raw,
    sum,
)

if TYPE_CHECKING:
    from collections.abc import Iterable, Iterator, Mapping, Sequence

__version__: str = _jsonlscan.__version__

type PathLike = str | os.PathLike[str]

__all__ = [
    "Aggregate",
    "AggregateLike",
    "Expr",
    "ExprLike",
    "FileError",
    "JsonValue",
    "Matches",
    "PathLike",
    "Predicate",
    "PredicateLike",
    "Scalar",
    "Stats",
    "Table",
    "ValueType",
    "aggregate",
    "all_of",
    "any_of",
    "count",
    "distinct",
    "field",
    "file",
    "first",
    "last",
    "line",
    "line_contains",
    "max",
    "min",
    "offset",
    "query",
    "raw",
    "scan",
    "search",
    "sum",
]


@dataclass(frozen=True, slots=True)
class FileError:
    """A file (or directory) that couldn't be read, completely or at all."""

    path: str
    message: str


@dataclass(frozen=True, slots=True)
class Stats:
    """What a query read. Problems with files and lines are counted here, not raised."""

    files: int
    """Files read (or tried)."""
    bytes: int
    """Bytes of the lines read."""
    lines: int
    """Non-blank lines."""
    skipped: int
    """Lines the prefilter skipped without parsing (they can't match)."""
    parsed: int
    """Lines parsed."""
    invalid: int
    """Parsed lines that aren't valid JSON (left out)."""
    matched: int
    """Lines matching ``where``."""
    errors: tuple[FileError, ...] = dataclass_field(default=())
    """Files that couldn't be read."""

    @classmethod
    def _from_native(cls, raw: dict[str, Any]) -> Stats:
        errors = tuple(FileError(path, message) for path, message in raw.pop("errors"))
        return cls(**raw, errors=errors)


@dataclass(frozen=True, slots=True)
class Table:
    """Named columns and rows of values (arrays and objects as lists and dicts)."""

    columns: tuple[str, ...]
    rows: list[tuple[Any, ...]]
    """In file order; groups in the order their first line appears."""
    stats: Stats

    def __len__(self) -> int:
        return len(self.rows)

    def __iter__(self) -> Iterator[tuple[Any, ...]]:
        return iter(self.rows)

    def dicts(self) -> list[dict[str, Any]]:
        """The rows as dicts."""
        columns = self.columns
        return [dict(zip(columns, row, strict=True)) for row in self.rows]

    def column(self, name: str) -> list[Any]:
        """The values of one column."""
        try:
            index = self.columns.index(name)
        except ValueError:
            msg = f"no column {name!r} (columns: {', '.join(self.columns)})"
            raise KeyError(msg) from None
        return [row[index] for row in self.rows]


@dataclass(frozen=True, slots=True)
class Matches:
    """The files containing a text."""

    files: list[str]
    stats: Stats


def _paths(paths: PathLike | Iterable[PathLike]) -> list[str]:
    if isinstance(paths, (str, os.PathLike)):
        paths = [paths]
    return [str(Path(p).expanduser()) for p in paths]


def _options(
    threads: int | None,
    chunk_size: int | None,
    extensions: str | Sequence[str] | None,
    recursive: bool,
    mmap: bool,
) -> dict[str, Any]:
    if isinstance(extensions, str):
        # An empty one stays an empty list: every file.
        extensions = [extensions] if extensions else []
    return {
        "threads": threads,
        "chunk_size": chunk_size,
        # None or "*": every file in directories.
        "extensions": []
        if extensions is None or "*" in extensions
        else [e.lstrip(".") for e in extensions],
        "recursive": recursive,
        "mmap": mmap,
    }


def scan(
    paths: PathLike | Iterable[PathLike],
    select: Mapping[str, ExprLike],
    *,
    where: PredicateLike | None = None,
    threads: int | None = None,
    chunk_size: int | None = None,
    prefilter: bool = True,
    extensions: str | Sequence[str] | None = ("jsonl",),
    recursive: bool = True,
    mmap: bool = False,
) -> Table:
    """The selected values of every line matching ``where``, in file order.

    Args:
        paths: Files and directories (searched for ``extensions``; ``~`` is expanded).
        select: The columns: name -> expression.
        where: Which lines (all when ``None``).
        threads: Worker threads (default: one per CPU).
        chunk_size: Bytes per chunk (default: 256 KiB, 8 MiB with ``mmap``).
        prefilter: Skip lines that can't match without parsing them.
        extensions: File extensions taken from directories (one or several); ``None`` for
            every file.
        recursive: Search subdirectories.
        mmap: Map files instead of reading them: faster, but only for files nobody truncates
            or rewrites while they are scanned (appending is fine); a mapped read past a file's
            new end kills the process.

    Returns:
        A table with one row per matching line; missing values are ``None``.

    Raises:
        ValueError: The query is invalid.
    """
    spec: dict[str, JsonValue] = {"select": {name: expr_spec(e) for name, e in select.items()}}
    if where is not None:
        spec["where"] = predicate_spec(where)
    columns, rows, stats = _jsonlscan.scan(
        _paths(paths),
        spec,
        prefilter=prefilter,
        **_options(threads, chunk_size, extensions, recursive, mmap),
    )
    return Table(columns, rows, Stats._from_native(stats))


def aggregate(
    paths: PathLike | Iterable[PathLike],
    aggregate: Mapping[str, AggregateLike],
    *,
    group_by: Mapping[str, ExprLike] | None = None,
    where: PredicateLike | None = None,
    threads: int | None = None,
    chunk_size: int | None = None,
    prefilter: bool = True,
    extensions: str | Sequence[str] | None = ("jsonl",),
    recursive: bool = True,
    mmap: bool = False,
) -> Table:
    """Group the lines matching ``where`` and aggregate each group.

    Args:
        paths: Files and directories (searched for ``extensions``; ``~`` is expanded).
        aggregate: The aggregates: name -> aggregate.
        group_by: The group keys: name -> expression; ``None`` for one group of all lines. A
            missing key value groups under ``None``.
        where: Which lines (all when ``None``).
        threads: Worker threads (default: one per CPU).
        chunk_size: Bytes per chunk (default: 256 KiB, 8 MiB with ``mmap``).
        prefilter: Skip lines that can't match without parsing them.
        extensions: File extensions taken from directories (one or several); ``None`` for
            every file.
        recursive: Search subdirectories.
        mmap: Map files instead of reading them (see :func:`scan`).

    Returns:
        A table with the group keys, then the aggregates, one row per group in the order the
        groups first appear.

    Raises:
        ValueError: The query is invalid.
    """
    spec: dict[str, JsonValue] = {
        "aggregate": {name: aggregate_spec(a) for name, a in aggregate.items()}
    }
    if group_by:
        spec["group_by"] = {name: expr_spec(e) for name, e in group_by.items()}
    if where is not None:
        spec["where"] = predicate_spec(where)
    columns, rows, stats = _jsonlscan.aggregate(
        _paths(paths),
        spec,
        prefilter=prefilter,
        **_options(threads, chunk_size, extensions, recursive, mmap),
    )
    return Table(columns, rows, Stats._from_native(stats))


def query(
    paths: PathLike | Iterable[PathLike],
    spec: Mapping[str, JsonValue],
    *,
    threads: int | None = None,
    chunk_size: int | None = None,
    prefilter: bool = True,
    extensions: str | Sequence[str] | None = ("jsonl",),
    recursive: bool = True,
    mmap: bool = False,
) -> Table:
    """Run a whole JSON spec: with ``"aggregate"`` an aggregation, else a scan."""
    native = _jsonlscan.aggregate if "aggregate" in spec else _jsonlscan.scan
    columns, rows, stats = native(
        _paths(paths),
        dict(spec),
        prefilter=prefilter,
        **_options(threads, chunk_size, extensions, recursive, mmap),
    )
    return Table(columns, rows, Stats._from_native(stats))


def search(
    paths: PathLike | Iterable[PathLike],
    needle: str | bytes,
    *,
    threads: int | None = None,
    chunk_size: int | None = None,
    extensions: str | Sequence[str] | None = ("jsonl",),
    recursive: bool = True,
    mmap: bool = False,
) -> Matches:
    """The files with a line containing ``needle`` (bytes, no parsing), in listing order.

    Raises:
        ValueError: ``needle`` is empty or contains a line break.
    """
    data = needle.encode() if isinstance(needle, str) else needle
    files, stats = _jsonlscan.search(
        _paths(paths), data, **_options(threads, chunk_size, extensions, recursive, mmap)
    )
    return Matches(files, Stats._from_native(stats))
