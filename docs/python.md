# Python

--8<-- "README.md:python"

## Results

| | |
|---|---|
| `table.columns`, `table.rows` | names, and the rows as tuples in file order |
| `table.dicts()` | the rows as dicts |
| `table.column("name")` | the values of one column |
| `table.stats` | what was read: `files`, `bytes`, `lines`, `skipped`, `parsed`, `invalid`, `matched`, `errors` |

A file that can't be read or a line that isn't valid JSON doesn't raise: check `stats.errors` and
`stats.invalid`. [How files are read](reading.md) has the details, and
[the spec](spec.md) lists every expression, predicate and aggregate with its Python form.
