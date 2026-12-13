# Command line

--8<-- "README.md:cli"

## Options

`--where`, `--select`, `--group-by` and `--aggregate` take JSON in [the spec's format](spec.md).
Every command takes these:

| Option | |
|---|---|
| `--ext EXT` | extension taken from directories (default `jsonl`); repeat for several, `"*"` for every file |
| `--no-recursive` | don't search subdirectories |
| `--threads N` | worker threads (default: one per CPU) |
| `--chunk-size BYTES` | default 256 KiB, 8 MiB with `--mmap` |
| `--mmap` | map files instead of reading them; [only for files nobody truncates](reading.md) |
| `--no-prefilter` | parse every line |
| `--stats` | print counts and unreadable files to stderr |
