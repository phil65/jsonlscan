import json
import math
import multiprocessing as mp
import os
import signal
import sys
import sysconfig
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import TYPE_CHECKING, Any

import jsonlscan as js

if TYPE_CHECKING:
    from collections.abc import Sequence
import pytest

LINES_A = [
    {"type": "summary", "summary": "Fix the parser"},
    {
        "type": "user",
        "timestamp": "2026-12-01T10:00:00Z",
        "cwd": "/work",
        "message": {"content": "hello\nthere"},
    },
    {
        "type": "assistant",
        "timestamp": "2026-12-01T10:00:05Z",
        "message": {"model": "opus", "usage": {"input_tokens": 10, "output_tokens": 3}},
    },
    "not json at all",
    {
        "type": "assistant",
        "timestamp": "2026-12-01T10:01:00Z",
        "message": {"model": "sonnet", "usage": {"input_tokens": 7, "output_tokens": 1.5}},
    },
]
LINES_B = [
    {
        "type": "user",
        "timestamp": "2026-12-02T08:00:00Z",
        "message": {"content": [{"type": "text", "text": "hi"}]},
    },
    {"type": "progress", "data": {"type": "user"}},
    {
        "type": "assistant",
        "timestamp": "2026-12-02T08:00:09Z",
        "message": {"model": "opus", "usage": {"input_tokens": 1, "output_tokens": 2}},
    },
]


def write(path: Path, lines: Sequence[object]) -> Path:
    text = "\n".join(line if isinstance(line, str) else json.dumps(line) for line in lines)
    path.write_text(text + "\n", encoding="utf-8")
    return path


@pytest.fixture
def sessions(tmp_path: Path) -> Path:
    write(tmp_path / "a.jsonl", LINES_A)
    write(tmp_path / "b.jsonl", LINES_B)
    (tmp_path / "notes.txt").write_text("{}\n")
    return tmp_path


CHAT = js.field("type").is_in(["user", "assistant"])


def test_scan_selects_values(sessions: Path) -> None:
    table = js.scan(
        sessions,
        {
            "type": "type",
            "tokens": js.field("message.usage.input_tokens"),
            "content": "message.content",
        },
        where=CHAT,
    )
    assert table.columns == ("type", "tokens", "content")
    assert table.column("type") == ["user", "assistant", "assistant", "user", "assistant"]
    assert table.rows[0] == ("user", None, "hello\nthere")
    # Arrays and objects come back as Python lists and dicts.
    assert table.rows[3][2] == [{"type": "text", "text": "hi"}]
    assert table.dicts()[1] == {"type": "assistant", "tokens": 10, "content": None}
    assert len(table) == 5
    assert table.stats.files == 2  # notes.txt isn't a .jsonl file
    assert table.stats.matched == 5


def test_aggregate_per_file(sessions: Path) -> None:
    user = js.field("type").eq("user")
    table = js.aggregate(
        sessions,
        {
            "messages": js.count(where=CHAT),
            "first": js.min("timestamp"),
            "last": js.max("timestamp"),
            "cwd": js.first("cwd"),
            "title": js.first("summary"),
            "prompt": js.first(
                "message.content", where=user & js.field("message.content").is_type("string")
            ),
            "models": js.distinct("message.model"),
            "input": js.sum("message.usage.input_tokens"),
            "output": js.sum("message.usage.output_tokens"),
        },
        group_by={"file": js.file()},
        where=CHAT | js.field("type").eq("summary"),
    )
    a, b = table.dicts()
    assert a["file"].endswith("a.jsonl")
    assert a["messages"] == 3
    assert (a["first"], a["last"]) == ("2026-12-01T10:00:00Z", "2026-12-01T10:01:00Z")
    assert a["cwd"] == "/work"
    assert a["title"] == "Fix the parser"
    assert a["prompt"] == "hello\nthere"
    assert a["models"] == ["opus", "sonnet"]
    assert a["input"] == 17
    assert isinstance(a["input"], int)
    assert a["output"] == 4.5
    assert b["messages"] == 2
    assert b["prompt"] is None


def test_group_by_day_and_model(sessions: Path) -> None:
    table = js.aggregate(
        sessions,
        {"n": js.count()},
        group_by={"day": js.field("timestamp").slice(0, 10), "model": "message.model"},
        where=js.field("type").eq("assistant"),
    )
    assert table.rows == [
        ("2026-12-01", "opus", 1),
        ("2026-12-01", "sonnet", 1),
        ("2026-12-02", "opus", 1),
    ]


def test_line_numbers_offsets_and_raw(tmp_path: Path) -> None:
    path = tmp_path / "r.jsonl"
    path.write_bytes(b'{"a":1}\r\n\n{"a":2}\n')
    table = js.scan(
        path, {"line": js.line(), "at": js.offset(), "raw": js.raw()}, where=js.field("a").gt(1)
    )
    assert table.rows == [(3, 10, '{"a":2}')]


def test_search(sessions: Path) -> None:
    found = js.search(sessions, "sonnet")
    assert [Path(f).name for f in found.files] == ["a.jsonl"]
    assert len(js.search(sessions, b"opus", chunk_size=5).files) == 2
    with pytest.raises(ValueError, match="non-empty"):
        js.search(sessions, "")


def test_extensions_and_single_files(sessions: Path) -> None:
    every = js.aggregate(sessions, {"n": js.count()}, extensions=None)
    assert every.stats.files == 3
    single = js.aggregate(sessions / "notes.txt", {"n": js.count()})
    assert single.rows == [(1,)]


@pytest.mark.parametrize("extensions", ["txt", ".txt", ["txt"]])
def test_one_extension(sessions: Path, extensions: str | list[str]) -> None:
    (found,) = js.search(sessions, "{", extensions=extensions).files
    assert Path(found).name == "notes.txt"
    for every_file in ("*", ""):
        assert js.search(sessions, "{", extensions=every_file).stats.files == 3


def test_is_in_needs_several_values() -> None:
    with pytest.raises(TypeError, match=r"use \['user'\]"):
        js.field("type").is_in("user")


def test_predicates_and_expressions_have_no_truth_value() -> None:
    a, b = js.field("a"), js.field("b")
    for combine in (
        lambda: a.eq(1) and b.eq(2),
        lambda: a.eq(1) or b.eq(2),
        lambda: not a.eq(1),
    ):
        with pytest.raises(TypeError, match=r"use &, \| and ~"):
            combine()
    with pytest.raises(TypeError, match="has no truth value"):
        (a and b).eq(1)


def test_raw_spec_dicts_work_too(sessions: Path) -> None:
    table = js.query(
        sessions,
        {
            "where": {"op": "eq", "expr": "type", "value": "assistant"},
            "aggregate": {"tokens": {"op": "sum", "expr": ["message", "usage", "input_tokens"]}},
        },
    )
    assert table.rows == [(18,)]
    rows = js.query(
        sessions,
        {"select": {"t": "type"}, "where": {"op": "eq", "expr": "type", "value": "summary"}},
    )
    assert rows.rows == [("summary",)]


def test_invalid_queries_raise(sessions: Path) -> None:
    with pytest.raises(ValueError, match="needs an expr"):
        js.aggregate(sessions, {"s": {"op": "sum"}})
    with pytest.raises(ValueError, match="invalid query"):
        js.scan(sessions, {"a": "a"}, where={"op": "like", "expr": "a", "value": 1})
    with pytest.raises(ValueError, match="invalid field path"):
        js.scan(sessions, {"a": "a..b"})
    with pytest.raises(ValueError, match="threads"):
        js.scan(sessions, {"a": "a"}, threads=0)
    with pytest.raises(ValueError, match="JSON"):
        js.scan(sessions, {"a": "a"}, where=js.field("a").eq(math.nan))
    with pytest.raises(TypeError, match="can't use"):
        js.scan(sessions, {"a": "a"}, where=js.field("a").eq(object()))  # ty: ignore[invalid-argument-type]
    with pytest.raises(ValueError, match="unknown JSON type"):
        js.field("a").is_type("text")  # ty: ignore[invalid-argument-type]


def test_chained_predicates_stay_flat(sessions: Path) -> None:
    a, b, c = (js.field("type").eq(name) for name in ("user", "assistant", "summary"))
    specs = [p.to_spec() for p in (a, b, c)]
    assert (a | b | c).to_spec() == {"op": "or", "args": specs}
    assert (a & (b & c)).to_spec() == {"op": "and", "args": specs}
    assert (a | b & c).to_spec() == {"op": "or", "args": [specs[0], (b & c).to_spec()]}
    chain = a
    for i in range(3000):
        chain = chain | js.field("type").eq(str(i))
    assert len(js.scan(sessions, {"t": "type"}, where=chain)) == 2


def test_deeply_nested_specs_raise(sessions: Path) -> None:
    def scan(where: js.PredicateLike) -> int:
        return len(js.scan(sessions, {"t": "type"}, where=where))

    nested: dict[str, Any] = {"op": "exists", "expr": "type"}
    for _ in range(400):
        nested = {"op": "not", "arg": nested}
    assert scan(nested) == 7
    for _ in range(100_000):
        nested = {"op": "not", "arg": nested}
    with pytest.raises(ValueError, match="nested deeper"):
        scan(nested)
    endless: dict[str, Any] = {"op": "not"}
    endless["arg"] = endless
    with pytest.raises(ValueError, match="nested deeper"):
        scan(endless)


def test_missing_paths_are_reported(sessions: Path) -> None:
    table = js.scan([sessions, sessions / "gone.jsonl"], {"t": "type"}, where=CHAT)
    assert len(table) == 5
    assert [Path(e.path).name for e in table.stats.errors] == ["gone.jsonl"]


def test_mmap_and_chunking_agree(sessions: Path) -> None:
    spec = {"t": "type", "line": js.line(), "file": js.file()}
    expected = js.scan(sessions, spec, where=CHAT, threads=1).rows
    for chunk_size in (1, 7, 64):
        for mmap in (False, True):
            assert (
                js.scan(
                    sessions, spec, where=CHAT, chunk_size=chunk_size, mmap=mmap, threads=3
                ).rows
                == expected
            )


def test_large_integers_round_trip(tmp_path: Path) -> None:
    path = write(tmp_path / "n.jsonl", [{"n": 2**63 + 5}, {"n": -(2**62)}])
    assert js.scan(path, {"n": "n"}).column("n") == [2**63 + 5, -(2**62)]
    assert js.aggregate(path, {"s": js.sum("n")}).rows == [(2**63 + 5 - 2**62,)]


def test_concurrent_queries_from_threads(sessions: Path) -> None:
    def run(_: int) -> list[tuple[object, ...]]:
        return js.aggregate(sessions, {"n": js.count()}, group_by={"t": "type"}).rows

    with ThreadPoolExecutor(8) as pool:
        results = list(pool.map(run, range(32)))
    assert all(r == results[0] for r in results)


@pytest.mark.skipif(
    not sysconfig.get_config_var("Py_GIL_DISABLED"), reason="not a free-threaded build"
)
def test_free_threaded_build_keeps_the_gil_off() -> None:
    # Importing a module that needs the GIL would have turned it back on.
    assert js.__version__
    assert not sys._is_gil_enabled()


@pytest.mark.skipif(sys.platform == "win32", reason="SIGINT test uses POSIX hardlinks and signals")
def test_sigint_cancels_running_query(tmp_path: Path) -> None:
    line = (
        json.dumps(
            {
                "type": "user",
                "uuid": "x" * 36,
                "message": {
                    "content": [{"type": "text", "text": "lorem ipsum " * 20}] * 3,
                    "usage": {"output_tokens": 12},
                },
            }
        )
        + "\n"
    )
    base = tmp_path / "base.jsonl"
    base.write_text(line * 4000)
    links = tmp_path / "links"
    links.mkdir()
    for i in range(1000):
        os.link(base, links / f"{i}.jsonl")

    sent: list[float] = []

    def interrupt() -> None:
        time.sleep(0.1)
        sent.append(time.monotonic())
        signal.raise_signal(signal.SIGINT)

    thread = threading.Thread(target=interrupt)
    thread.start()
    try:
        with pytest.raises(KeyboardInterrupt):
            js.aggregate(
                links,
                {"n": js.count(), "t": js.sum("message.usage.output_tokens")},
                group_by={"u": "uuid"},
                threads=1,
                prefilter=False,
            )
    finally:
        thread.join()

    assert sent
    assert time.monotonic() - sent[0] < 0.5


def test_lines_that_are_not_utf_8_are_invalid(tmp_path: Path) -> None:
    path = tmp_path / "bytes.jsonl"
    lines = [b'{"x":"2026-\xf0"}', b'{"x":"M\xfcnchen"}', '{"x":"München"}'.encode()]
    path.write_bytes(b"\n".join(lines))
    x = js.field("x")
    table = js.scan(path, {"x": "x", "day": x.slice(0, 10), "rest": x.slice(1, 10**9)})
    assert table.rows == [("München", "München", "ünchen")]
    assert table.stats.invalid == 2
    groups = js.aggregate(path, {"all": js.distinct("x")}, group_by={"day": x.slice(0, 10)})
    assert groups.rows == [("München", ["München"])]
    assert len(js.scan(path, {"x": "x"}, where=x.ge("2026"))) == 1


def test_lone_surrogate_escapes(tmp_path: Path) -> None:
    path = tmp_path / "surrogate.jsonl"
    path.write_text('{"type":"user","text":"cut \\ud83d"}\n{"k\\ud83d":1,"type":"key"}\n')
    t = js.field("text")
    table = js.scan(path, {"type": "type", "text": t, "k": "k\ufffd"})
    assert table.stats.invalid == 0
    assert table.rows == [("user", "cut \ufffd", None), ("key", None, 1)]
    assert len(js.scan(path, {"t": "type"}, where=t.exists())) == 1
    assert len(js.scan(path, {"t": "type"}, where=t.is_type("string"))) == 1
    assert len(js.scan(path, {"t": "type"}, where=t.starts_with("cut"))) == 1
    assert js.aggregate(path, {"n": js.count("text")}).rows == [(1,)]


def test_json_values_with_surrogates_overflow_and_deep_nesting(tmp_path: Path) -> None:
    deep_128 = "[" * 128 + "]" * 128
    deep_600 = "[" * 600 + "]" * 600
    path = tmp_path / "values.jsonl"
    path.write_text(
        '{"m":{"content":"cut \\ud83d"}}\n'
        '{"m":[1e400]}\n'
        f'{{"m":{deep_128}}}\n'
        f'{{"m":{deep_600}}}\n'
        '{"m":[1]}\n'
    )
    rows = js.scan(path, {"m": "m"}).column("m")
    assert rows[0] == {"content": "cut \ufffd"}
    assert rows[1] == [math.inf]
    cur = rows[2]
    depth = 0
    while isinstance(cur, list):
        depth += 1
        cur = cur[0] if cur else None
    assert depth == 128
    assert rows[3] is None
    assert rows[4] == [1]


def _fork_child_query(path: str) -> tuple[list[tuple[object, ...]], int, int]:
    agg = js.aggregate(path, {"n": js.count("a")}, chunk_size=64).rows
    scanned = len(js.scan(path, {"a": "a"}, chunk_size=64))
    found = len(js.search(path, '"a":1', chunk_size=64).files)
    return agg, scanned, found


@pytest.mark.skipif(sys.platform == "win32", reason="fork is Unix-only")
def test_query_works_in_forked_child_after_parent_query(tmp_path: Path) -> None:
    path = tmp_path / "r.jsonl"
    path.write_text('{"a":1}\n' * 200)
    # Warm rayon's global pool in the parent before forking.
    assert js.aggregate(path, {"n": js.count("a")}, chunk_size=64).rows == [(200,)]
    with mp.get_context("fork").Pool(1) as pool:
        assert pool.apply_async(_fork_child_query, (str(path),)).get(timeout=5) == (
            [(200,)],
            200,
            1,
        )
