# jsonlscan

Parallel filter, projection and aggregation over JSON Lines files, without turning every line
into a document. A Rust core with Python and Node bindings and a CLI.

Documentation: <https://phil65.github.io/jsonlscan/> · Rust API: <https://docs.rs/jsonlscan>

<!-- --8<-- [start:intro] -->

Questions like "per session file: how many messages, first and last timestamp, token sums" over
gigabytes of logs or chat transcripts usually mean parsing every line into a dict and walking
it in Python or JavaScript. That is the slow part, not the disk. jsonlscan never builds a full
document:

1. **Prefilter.** A line that can't match is skipped without parsing. `type == "user"` means
   the line must contain the bytes `"user"` and `"type"`, and a SIMD substring search
   (`memchr`) finds that out much faster than a parser could.
2. **No documents.** The remaining lines are parsed in one pass (`sonic-rs`, SIMD) that
   validates all of the line but only keeps the query's fields, borrowed from the line; the
   rest is skipped, never built.
3. **Parallel chunks.** Files are split into byte ranges of whole lines and read on every
   core, large files included. Results are merged in file order, so `first`, `last` and row
   order don't depend on the number of threads, and `sum` is exact (Shewchuk), so its result
   is bit-identical too.
4. **Small results.** Only the selected values of matching lines, one row per group, or a
   list of files come back.

On 2.7 GB of Claude Code transcripts (1,051 files, 770k lines; 16 CPUs), per file: the number
of user and assistant entries, first and last timestamp and four token sums, called from
Python (`scripts/bench.py`; files in the page cache, the machine busy with other work):

| | time |
|---|---|
| Python, `orjson` + byte prefilter, 1 thread | 5.7 s |
| DuckDB `read_json` with explicit columns, 16 threads | 4.7 s (1.3 GB RAM) |
| Polars `scan_ndjson` | fails on the first invalid line |
| jsonlscan, 1 thread | 2.1 s |
| jsonlscan, 8 threads | 0.5–0.6 s |
| jsonlscan, 8 threads, `mmap` | 0.5–0.6 s |

Every line jsonlscan parses is validated completely; the results are identical to the
Python reference.

<!-- --8<-- [end:intro] -->

## Python

<!-- --8<-- [start:python] -->

```bash
pip install jsonlscan   # CPython 3.14+, abi3 and free-threaded (3.14t) wheels
```

```python
import jsonlscan as js

chat = js.field("type").is_in(["user", "assistant"])

# One row per session file.
sessions = js.aggregate(
    "~/.claude/projects",
    {
        "messages": js.count(),
        "first": js.min("timestamp"),
        "last": js.max("timestamp"),
        "cwd": js.first("cwd"),
        "prompt": js.first("message.content", where=js.field("type").eq("user")),
        "models": js.distinct("message.model"),
        "output_tokens": js.sum("message.usage.output_tokens"),
    },
    group_by={"file": js.file()},
    where=chat,
)
for row in sessions.dicts():
    print(row["file"], row["messages"], row["last"])

# Tokens per day and model.
usage = js.aggregate(
    "~/.claude/projects",
    {"messages": js.count(), "output": js.sum("message.usage.output_tokens")},
    group_by={"day": js.field("timestamp").slice(0, 10), "model": "message.model"},
    where=js.field("type").eq("assistant"),
)

# Selected values of matching lines, in file order.
prompts = js.scan(
    "session.jsonl",
    {"at": "timestamp", "text": "message.content", "line": js.line()},
    where=js.field("type").eq("user") & js.field("message.content").is_type("string"),
)

# Files with a line containing a text (a message id, say), without parsing.
hits = js.search("~/.claude/projects", "9f3c2a1e-0d4b")
```

Predicates are combined with `&`, `|` and `~`; `and`, `or` and `not` raise a `TypeError`.

`scan` and `aggregate` return a `Table` (`columns`, `rows` as tuples, `dicts()`, `column(name)`,
`stats`); `search` returns `Matches` (`files`, `stats`). The interpreter is released while a
query runs; on a free-threaded interpreter the module keeps the GIL off.

Options of every function: `threads` (default: one per CPU), `chunk_size`, `prefilter`
(default on), `extensions` (default `("jsonl",)`, `None` for every file; files listed directly
are always read), `recursive`, `mmap` (see [Reading](https://phil65.github.io/jsonlscan/reading/)).

<!-- --8<-- [end:python] -->

## Command line

<!-- --8<-- [start:cli] -->

```bash
cargo install jsonlscan-cli   # or download a binary from the releases

jsonlscan aggregate ~/.claude/projects \
  --where '{"op":"eq","expr":"type","value":"assistant"}' \
  --group-by '{"model":"message.model"}' \
  --aggregate '{"n":{"op":"count"},"out":{"op":"sum","expr":"message.usage.output_tokens"}}' \
  --format tsv --stats

jsonlscan scan logs/ --select '{"at":"ts","msg":"message"}' --where '{"op":"eq","expr":"level","value":"error"}'
jsonlscan query logs/ @query.json         # a whole spec from a file
jsonlscan search ~/.claude/projects 9f3c2a1e-0d4b
```

Output is JSON Lines by default (`--format json` / `tsv`; in TSV, tabs and line breaks in
strings become spaces). `--stats` prints counts and unreadable files to stderr.

<!-- --8<-- [end:cli] -->

## Node.js / Bun

<!-- --8<-- [start:node] -->

```bash
npm install @phil65/jsonlscan
```

```js
import { aggregate, scan, search } from "@phil65/jsonlscan";

const table = await aggregate(["sessions/"], {
  where: { op: "in", expr: "type", values: ["user", "assistant"] },
  group_by: { file: { kind: "file" } },
  aggregate: { messages: { op: "count" }, last: { op: "max", expr: "timestamp" } },
});
console.log(table.columns, table.rows, table.stats);
```

`scan`, `aggregate` and `search` return promises and run on a worker thread (`scanSync`,
`aggregateSync` and `searchSync` block). Rows are arrays of values, in the order of `columns`.

Integers that aren't safe as a `number` (from 2^53 up, from -2^53 down) are `BigInt`s, also
inside arrays and objects; `JSON.stringify` needs a replacer for them. Comparison values can be
`BigInt`s, too, if they fit 64 bits.

<!-- --8<-- [end:node] -->

## Rust

<!-- --8<-- [start:rust] -->

```rust
use std::path::PathBuf;
use jsonlscan::{AggOp, Aggregate, AggregateQuery, Expr, Options};

let mut query = AggregateQuery::default();
query.filter = Some(Expr::field("type").is_in(["user", "assistant"]));
query.group_by.insert("file".into(), Expr::File);
query.aggregate.insert("messages".into(), Aggregate::count());
query.aggregate.insert("last".into(), Aggregate::of(AggOp::Max, Expr::field("timestamp")));
let table = jsonlscan::aggregate(&[PathBuf::from("sessions")], &query, &Options::default())?;
```

The query types (de)serialize to the spec below, so a query can also come from JSON:
`serde_json::from_str::<AggregateQuery>(text)`.

<!-- --8<-- [end:rust] -->

## The spec

<!-- --8<-- [start:spec] -->

One JSON format for every binding (the Python builders produce it, and accept it as dicts).

**A scan:** `{"where": PREDICATE?, "select": {NAME: EXPR, ...}}`
**An aggregation:** `{"where": PREDICATE?, "group_by": {NAME: EXPR, ...}?, "aggregate": {NAME: AGGREGATE, ...}}`

### Expressions

| form | value |
|---|---|
| `"message.content[0].text"` | the value at a path: keys separated by `.`, array positions as `[n]`, `\` escapes `.`, `[`, `]` and `\` in keys |
| `["message", "content", 0, "text"]` | the same path as a list (any key as is) |
| `{"kind": "field", "path": PATH}` | the same, explicit |
| `{"kind": "file"}` | the file's path (as listed, or found in a directory) |
| `{"kind": "line"}` | the line number in its file, from 1 (blank and invalid lines count) |
| `{"kind": "offset"}` | the byte offset of the line in its file |
| `{"kind": "raw"}` | the line's text |
| `{"kind": "slice", "expr": EXPR, "start": 0, "end": 10}` | characters `start..end` of a string (`end` optional) |

A path the line doesn't have is *missing*: `null` in a result, false in a comparison. Strings
are unescaped; arrays and objects come back as values (Python lists/dicts, JSON in the CLI).
A path that runs into another type (`a.b` where `a` is a string, an array or `null`, or a
line that isn't an object) is missing too. Of duplicate keys in an object, the last counts.

### Predicates

| spec | Python | true when |
|---|---|---|
| `{"op": "eq", "expr": E, "value": V}` | `e.eq(v)` | equal (numbers by value: `1 == 1.0`) |
| `ne`, `lt`, `lte`, `gt`, `gte` | `e.ne(v)`, `e.lt(v)`, `e.le(v)`, `e.gt(v)`, `e.ge(v)` | compared; strings by code point |
| `{"op": "in", "expr": E, "values": [V, ...]}` | `e.is_in([...])` | equal to one of the values |
| `{"op": "exists", "expr": E}` | `e.exists()` | present (`null` counts) |
| `{"op": "is_type", "expr": E, "type": T}` | `e.is_type(t)` | `null`, `boolean`, `number`, `string`, `array` or `object` |
| `{"op": "contains" / "starts_with" / "ends_with", "expr": E, "value": S}` | `e.contains(s)`, ... | a string with that part |
| `{"op": "and" / "or", "args": [P, ...]}` | `p & q`, `p \| q`, `js.all_of(...)`, `js.any_of(...)` | all / any |
| `{"op": "not", "arg": P}` | `~p` | the opposite |
| `{"op": "line_contains", "value": S}` | `js.line_contains(s)` | the line's text contains `S` (no parsing) |

Comparison values are scalars. A comparison with a missing value is false, so `ne` doesn't
match lines without the field; `not` + `eq` does. Values of different types don't compare
(`"1"` vs `1`: false for every operator); integers and floats compare exactly (no rounding of
large integers). The file (`{"kind": "file"}`) compares as its path.

### Aggregates

`{"op": OP, "expr": EXPR?, "where": PREDICATE?}`, Python `js.count()`, `js.sum(e)`, ..., with
`where=` for a condition of its own on top of the query's.

| op | result |
|---|---|
| `count` | lines; with `expr`, lines where it is present and not null |
| `sum` | exact sum of the numbers (others skipped); an integer unless a float was added; 0 for none |
| `min` / `max` | smallest / largest present, non-null value: booleans < numbers < strings < arrays/objects |
| `first` / `last` | first / last present, non-null value in file order |
| `distinct` | distinct present, non-null values, in order of first appearance (a list) |

Groups come in the order their first line appears; a missing group key value groups under
`null`. Without `group_by` there is one row, even when no line matches. Arrays and objects
(as group keys, `distinct` values or in `min`/`max`) are compared by their JSON text as
written: `[1,2]` and `[1, 2]` are two values.

<!-- --8<-- [end:spec] -->

## Reading

<!-- --8<-- [start:reading] -->

- **Lines** end with `\n`; a trailing `\r` is dropped, blank lines are skipped (but counted for
  line numbers), a UTF-8 byte order mark at the start of a file is ignored.
- **Invalid lines** don't fail a query: they are counted in `stats.invalid` and left out. A
  line is valid when all of it is valid JSON in UTF-8 (a line cut off by a crash isn't, even if
  the fields a query reads are complete, nor is one with Latin-1 text). A line is only parsed
  when the query reads fields and it passes the prefilter, so a query reading no fields doesn't
  notice invalid lines. Lone UTF-16 surrogate escapes (such as `"\ud83d"`) in strings and keys
  are replaced with U+FFFD, and arrays or objects nested deeper than 512 levels become `null`.
- **Unreadable files** are listed in `stats.errors`, also not fatal, as are paths that aren't
  regular files (pipes, devices: they can't be split into chunks).
- **Files** are read in their listed order; directories are walked recursively in name order,
  symlinked directories are not followed. A file found by several paths (a relative and an
  absolute one, or a symlink to it) is read once, under the first.
- **The prefilter** only uses text that JSON writers put down as is: ASCII letters, digits,
  space and `!#$%()*,-.:;?@[]^_{|}~`. Not `"` and `\` (always escaped), `/` (PHP), `<`, `>`,
  `&` (Go, Rails, Gson), `=` and `'` (Gson), `+` and `` ` `` (.NET), or non-ASCII (Python's
  `ensure_ascii`). A writer may still escape any character (`"\u0075ser"`); nobody does that to
  ASCII letters in practice, but for such input pass `prefilter=False`.
- **`mmap`** maps files instead of reading them, which skips copying from the page cache:
  it helps when that copy is the bottleneck (many threads, a busy memory bus). Off by default, because the files must not be truncated or
  rewritten while they are scanned: a mapped read past a file's new end kills the process
  (SIGBUS). Appending is fine, so it suits append-only logs and transcripts. In Rust,
  `Mmap::on()` is `unsafe` for that reason.
- **Chunks** are 256 KiB when reading (small reads stay in the CPU cache) and 8 MiB with
  `mmap`. A file that grows while it is scanned is read up to its size when the scan started.

<!-- --8<-- [end:reading] -->

## Development

```bash
cargo test -p jsonlscan -p jsonlscan-cli      # core and CLI; PROPTEST_CASES=5000 for more property cases
cargo bench -p jsonlscan                       # synthetic benchmark (criterion)
cd crates/jsonlscan-py && uv sync && uv run pytest
cd crates/jsonlscan-node && bun install --frozen-lockfile && bun run build:debug && bun test
cd crates/jsonlscan-py && uv run --group bench python ../../scripts/bench.py DIR   # vs Python + orjson
```

## License

MIT
