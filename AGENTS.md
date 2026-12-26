# AGENTS.md (`jsonlscan`)

## Overview

`jsonlscan` runs filter, projection and aggregation queries over JSON Lines files in parallel,
without turning every line into a document: a byte prefilter skips lines that can't match,
the rest go through one validating parse that keeps only the query's fields (`extract`), files
are read in chunks on all cores, and results are merged in file order. The README is the user documentation
(spec format, semantics, benchmarks); keep it in step with behavior changes.

The docs site (`docs/`, `zensical.toml`, published by `docs.yml` to <https://phil65.github.io/jsonlscan/>)
includes sections of the README (`<!-- --8<-- [start:name] -->` markers): edit the text there.
Preview with `uvx zensical serve`. Links between README sections use the site's URL.

## Layout

- `crates/jsonlscan/`: the library. `path` (field paths), `value` (values, comparison, total
  order, hashing for group keys), `query` (the public, serde-able query types = the JSON spec),
  `plan` (compiled queries: field slots, predicates, the byte prefilter), `extract` (the
  validating one-pass field extraction: a serde seed over the path tree), `source` (file
  listing, chunking, reading/mapping), `agg` (aggregate states with an ordered merge), `fsum`
  (exact float sums), `exec` (`scan`, `aggregate`, `search`).
  Tests: unit tests per module, `tests/scan.rs` end to end plus a property test (any chunk size,
  thread count, mmap and prefilter setting gives the reference result).
  `benches/scan.rs`: criterion on synthetic transcripts.
- `crates/jsonlscan-cli/`: the `jsonlscan` binary (`scan`, `aggregate`, `query`, `search`).
- `crates/jsonlscan-py/`: PyO3 bindings, PyPI `jsonlscan`. Python builds the spec (builders in
  `python/jsonlscan/_builders.py`, or plain dicts); Rust converts it, runs with the interpreter
  detached, and returns `(columns, rows, stats)`. abi3 wheels for CPython >= 3.14 plus
  free-threaded (3.14t) wheels; the module declares `gil_used = false`.
- `crates/jsonlscan-node/`: napi-rs bindings, npm `@phil65/jsonlscan`. Promises run on libuv's
  thread pool (`Task`), `*Sync` variants block. `spec.d.ts` holds the hand-written spec types
  prepended to the generated `index.d.ts` (`napi.dtsHeaderFile`). `cell` turns results into JS
  values and `spec` reads queries: napi's conversion of `serde_json::Value` fails above 128
  levels or a million values and makes strings of large `BigInt`s.
- `scripts/bench.py`: jsonlscan vs Python + orjson on a real directory, results compared.

## Commands

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test -p jsonlscan -p jsonlscan-cli
PROPTEST_CASES=5000 cargo test --release -p jsonlscan --test scan chunking
cargo bench -p jsonlscan

cd crates/jsonlscan-py && uv sync && uv run pytest -q
uv sync --reinstall-package jsonlscan          # after Rust changes
UV_PROJECT_ENVIRONMENT=.venv-ft uv sync -p 3.14t && UV_PROJECT_ENVIRONMENT=.venv-ft uv run -p 3.14t pytest -q
uvx ruff format crates/jsonlscan-py scripts && uvx ruff check crates/jsonlscan-py scripts
cd crates/jsonlscan-py && uv sync --group bench && uvx ty check python tests ../../scripts --python .venv

cd crates/jsonlscan-node && bun install --frozen-lockfile && bun run build:debug && bun test
```

## Invariants

- **Results never depend on threads, chunk size, `mmap` or the prefilter.** Chunk results are
  merged in file order (rayon's `reduce` keeps order), `first`/`last`/`distinct`/row order follow
  file order, and float sums are exact (`fsum`). The property test in `tests/scan.rs` checks
  this; extend `run_both` when adding an expression, predicate or aggregate.
- **A line belongs to the chunk its first byte is in.** `source::read_chunk` reads one byte
  before the chunk to know whether a line starts at its first byte, and reads past the chunk
  end to finish its last line. `count_line_starts` must agree (line numbers).
- **The prefilter only uses literals JSON writers put down as is** (`plan::literal_safe`;
  Go, Gson, PHP and .NET escape some ASCII), and only requirements a match implies: no literal from
  `not`, from numbers, from expressions not read from the line, or from an `or` with a branch
  without one. One `memmem` pass per literal: Aho-Corasick measured 2x slower on JSON
  literals (they start with `"`).
- **A line is valid only if all of it is valid JSON in UTF-8** (`extract` validates while it
  extracts; `get_many` stopped after the last wanted field and accepted truncated lines). The
  parser gets a `&str`: sonic-rs doesn't report invalid UTF-8 when it is driven by hand.
- **Problems with files and lines are counted, not raised** (`Stats.invalid`, `Stats.errors`);
  only an invalid query or thread-pool failure is an error.
- `mmap` stays opt-in (`Mmap::on()` is `unsafe`): a file truncated while mapped kills the
  process (SIGBUS), and bytes rewritten under a mapping break Rust's aliasing rules. Mappings
  cover a chunk plus 1 MiB (more only for a longer last line).
- A chunk checks that a line starts in it before reading past its end (a chunk inside one
  huge line would otherwise read the rest of that line).

## Conventions

- Rust edition 2024, MSRV 1.95; Python >= 3.14 with the owner's ruff rules (`ruff.toml`) and ty.
- One spec format for every binding: the serde forms of `query.rs`. A new expression, predicate
  or aggregate needs: the Rust type and serde form, the compiler and evaluator in `plan.rs` /
  `agg.rs`, prefilter requirements (or none), the Python builder, the TypeScript type in
  `spec.d.ts`, the README tables, and tests in each binding.

## Releasing

All packages share one version: `[workspace.package] version` in `Cargo.toml`, the
`jsonlscan` dependency version in `crates/jsonlscan-cli/Cargo.toml`, and `version` in
`crates/jsonlscan-node/package.json`. Bump all three, `cargo update -w`, commit, tag `vX.Y.Z`,
push, then publish a GitHub release for the tag: that runs `release_python.yml` (PyPI, Trusted
Publishing), `release_napi.yml` (npm, OIDC), `release_crates.yml` (crates.io, OIDC) and
`release_cli.yml` (binaries attached to the release). Pushing and releasing need the owner's OK.
