# jsonlscan

Parallel filter, projection and aggregation over JSON Lines files, without turning every line
into a document. A Rust core with Python and Node bindings and a CLI.

=== "Python"

    ```bash
    pip install jsonlscan
    ```

=== "Command line"

    ```bash
    cargo install jsonlscan-cli
    ```

=== "Node.js / Bun"

    ```bash
    npm install @phil65/jsonlscan
    ```

=== "Rust"

    ```bash
    cargo add jsonlscan
    ```

There are three operations, the same in every language:

| Operation | Returns |
|---|---|
| `scan` | the selected values of every matching line |
| `aggregate` | one row per group of matching lines |
| `search` | the files containing a text, without parsing |

`scan` and `aggregate` take a query in [one JSON format](spec.md); the Python builders write it
for you.

## Why it is fast

--8<-- "README.md:intro"
