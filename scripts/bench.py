"""Compare jsonlscan with Python + orjson on real JSONL files (e.g. ~/.claude/projects).

The query: per file, the number of user and assistant entries, the first and last timestamp
and four token sums. Both sides must give the same result; the script stops if they don't.

    cd crates/jsonlscan-py && uv run --group bench python ../../scripts/bench.py ~/.claude/projects
"""

import argparse
import os
import re
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

import jsonlscan as js

if TYPE_CHECKING:
    from collections.abc import Callable
import orjson

TOKENS = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
CHAT_LINE = re.compile(rb'"type"\s*:\s*"(?:user|assistant)"')

type Row = tuple[Any, ...]


def python_one(path: str) -> Row | None:
    users = assistants = 0
    first = last = None
    tokens: list[float] = [0, 0, 0, 0]
    with open(path, "rb") as f:  # noqa: PTH123
        for line in f:
            if not CHAT_LINE.search(line):
                continue
            try:
                entry = orjson.loads(line)
            except orjson.JSONDecodeError:
                continue
            kind = entry.get("type")
            if kind == "user":
                users += 1
            elif kind == "assistant":
                assistants += 1
                usage = (entry.get("message") or {}).get("usage") or {}
                for i, key in enumerate(TOKENS):
                    value = usage.get(key)
                    if isinstance(value, int | float) and not isinstance(value, bool):
                        tokens[i] += value
            else:
                continue
            if isinstance(ts := entry.get("timestamp"), str):
                first = ts if first is None or ts < first else first
                last = ts if last is None or ts > last else last
    if users + assistants == 0:
        return None
    return (path, users, assistants, first, last, *tokens)


def python_all(files: list[str]) -> list[Row]:
    return [row for path in files if (row := python_one(path)) is not None]


def jsonlscan_all(files: list[str], **options: Any) -> list[Row]:
    assistant = js.field("type").eq("assistant")
    table = js.aggregate(
        files,
        {
            "users": js.count(where=js.field("type").eq("user")),
            "assistants": js.count(where=assistant),
            "first": js.min("timestamp"),
            "last": js.max("timestamp"),
            **{key: js.sum(f"message.usage.{key}", where=assistant) for key in TOKENS},
        },
        group_by={"file": js.file()},
        where=js.field("type").is_in(["user", "assistant"]),
        **options,
    )
    return table.rows


def timed(name: str, run: Callable[[], list[Row]], repeat: int) -> list[Row]:
    best = float("inf")
    result: list[Row] = []
    for _ in range(repeat):
        start = time.perf_counter()
        result = run()
        best = min(best, time.perf_counter() - start)
    print(f"{name:<34} {best:7.2f} s")
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description="Compare jsonlscan with Python + orjson.")
    parser.add_argument("dir", type=Path)
    parser.add_argument("--repeat", type=int, default=3, help="runs per variant (best counts)")
    parser.add_argument(
        "--settled",
        type=float,
        default=600,
        help="leave out files modified in the last SECONDS (they change during the runs)",
    )
    args = parser.parse_args()
    cutoff = time.time() - args.settled
    files = sorted(
        str(p) for p in args.dir.expanduser().rglob("*.jsonl") if p.stat().st_mtime < cutoff
    )
    size = sum(Path(f).stat().st_size for f in files)
    print(f"{len(files)} files, {size / 1e9:.2f} GB, {os.cpu_count()} CPUs\n")

    reference = timed("python + orjson, 1 thread", lambda: python_all(files), args.repeat)
    expected = sorted(reference)
    cpus = os.cpu_count() or 1
    variants: list[tuple[str, dict[str, Any]]] = [
        ("jsonlscan, 1 thread", {"threads": 1}),
        (f"jsonlscan, {min(8, cpus)} threads", {"threads": min(8, cpus)}),
        (f"jsonlscan, {cpus} threads", {}),
        (f"jsonlscan, {min(8, cpus)} threads, mmap", {"threads": min(8, cpus), "mmap": True}),
    ]
    for name, options in variants:
        rows = timed(name, lambda options=options: jsonlscan_all(files, **options), args.repeat)
        if sorted(rows) != expected:
            msg = f"{name}: result differs from the Python reference"
            raise SystemExit(msg)
    print("\nall results identical")


if __name__ == "__main__":
    main()
