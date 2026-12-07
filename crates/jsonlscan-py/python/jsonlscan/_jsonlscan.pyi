# The native module (Rust, PyO3). Use the functions of `jsonlscan` instead.

from typing import Any

__version__: str

type _Stats = dict[str, Any]
type _Table = tuple[tuple[str, ...], list[tuple[Any, ...]], _Stats]

def scan(
    paths: list[str],
    spec: dict[str, Any],
    *,
    threads: int | None = None,
    chunk_size: int | None = None,
    prefilter: bool = True,
    extensions: list[str] = ...,
    recursive: bool = True,
    mmap: bool = False,
) -> _Table: ...
def aggregate(
    paths: list[str],
    spec: dict[str, Any],
    *,
    threads: int | None = None,
    chunk_size: int | None = None,
    prefilter: bool = True,
    extensions: list[str] = ...,
    recursive: bool = True,
    mmap: bool = False,
) -> _Table: ...
def search(
    paths: list[str],
    needle: bytes,
    *,
    threads: int | None = None,
    chunk_size: int | None = None,
    extensions: list[str] = ...,
    recursive: bool = True,
    mmap: bool = False,
) -> tuple[list[str], _Stats]: ...
