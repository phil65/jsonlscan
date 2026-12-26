//! `jsonlscan`: filter, select and aggregate over JSON Lines files from the command line.

use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use jsonlscan::{AggregateQuery, Options, SelectQuery, Stats, Table};

#[derive(Parser)]
#[command(name = "jsonlscan", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The selected values of every matching line.
    ///
    /// Example: jsonlscan scan ~/.claude/projects --where '{"op":"eq","expr":"type","value":"user"}'
    /// --select '{"time":"timestamp","file":{"kind":"file"}}'
    Scan {
        /// Columns: a JSON object of name -> expression.
        #[arg(long)]
        select: String,
        #[command(flatten)]
        common: Common,
    },
    /// One row per group of matching lines, with aggregates.
    ///
    /// Example: jsonlscan aggregate DIR --group-by '{"model":"message.model"}'
    /// --aggregate '{"n":{"op":"count"},"out":{"op":"sum","expr":"message.usage.output_tokens"}}'
    Aggregate {
        /// Aggregates: a JSON object of name -> {"op", "expr"?, "where"?}.
        #[arg(long)]
        aggregate: String,
        /// Group keys: a JSON object of name -> expression (none: one group).
        #[arg(long)]
        group_by: Option<String>,
        #[command(flatten)]
        common: Common,
    },
    /// A whole query from a JSON spec: `select` makes it a scan, `aggregate` an aggregation.
    Query {
        /// The spec, or @FILE to read it from a file.
        spec: String,
        #[command(flatten)]
        common: Common,
    },
    /// The files containing a text (bytes, no parsing).
    Search {
        /// The text.
        needle: String,
        #[command(flatten)]
        files: Files,
    },
}

#[derive(Args)]
struct Common {
    /// Only lines matching this predicate (JSON).
    #[arg(long = "where", value_name = "PREDICATE")]
    filter: Option<String>,
    /// Output format.
    #[arg(long, value_enum, default_value_t = Format::Jsonl)]
    format: Format,
    #[command(flatten)]
    files: Files,
}

#[derive(Args)]
struct Files {
    /// Files and directories (directories are searched for --ext files).
    #[arg(required = true)]
    paths: Vec<PathBuf>,
    /// File extension taken from directories; repeat for several, "*" for every file.
    #[arg(long = "ext", default_value = "jsonl")]
    extensions: Vec<String>,
    /// Don't search subdirectories.
    #[arg(long)]
    no_recursive: bool,
    /// Worker threads (default: one per CPU).
    #[arg(long)]
    threads: Option<usize>,
    /// Chunk size in bytes (default: 256 KiB, 8 MiB with --mmap).
    #[arg(long)]
    chunk_size: Option<usize>,
    /// Map files instead of reading them (faster; only for files nobody truncates or rewrites
    /// while they are scanned, appending is fine).
    #[arg(long)]
    mmap: bool,
    /// Parse every line, without the byte prefilter.
    #[arg(long)]
    no_prefilter: bool,
    /// Print what was read (counts, unreadable files) to stderr.
    #[arg(long)]
    stats: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    /// One JSON object per row.
    Jsonl,
    /// One JSON array of objects.
    Json,
    /// Tab-separated, with a header; strings as is (tabs and line breaks become spaces), other
    /// values as JSON.
    Tsv,
}

impl Files {
    fn options(&self) -> Options {
        Options {
            threads: self.threads,
            chunk_size: self.chunk_size,
            prefilter: !self.no_prefilter,
            extensions: if self.extensions.iter().any(|e| e == "*") {
                Vec::new()
            } else {
                self.extensions
                    .iter()
                    .map(|e| e.trim_start_matches('.').to_owned())
                    .collect()
            },
            recursive: !self.no_recursive,
            // SAFETY: --mmap is the user's opt-in; its help states the contract (no truncating
            // or rewriting the files while they are scanned).
            mmap: if self.mmap {
                unsafe { jsonlscan::Mmap::on() }
            } else {
                jsonlscan::Mmap::OFF
            },
            cancel: None,
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(what: &str, text: &str) -> Result<T, String> {
    serde_json::from_str(text).map_err(|e| format!("invalid {what}: {e}"))
}

fn read_spec(spec: &str) -> Result<String, String> {
    match spec.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("can't read {path}: {e}")),
        None => Ok(spec.to_owned()),
    }
}

fn write_table(table: &Table, format: Format) -> io::Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    let object = |row: &[jsonlscan::Value]| {
        serde_json::Value::Object(
            table
                .columns
                .iter()
                .cloned()
                .zip(row.iter().map(jsonlscan::Value::to_json))
                .collect(),
        )
    };
    match format {
        Format::Jsonl => {
            for row in &table.rows {
                serde_json::to_writer(&mut out, &object(row))?;
                out.write_all(b"\n")?;
            }
        }
        Format::Json => {
            let rows: Vec<serde_json::Value> = table.rows.iter().map(|r| object(r)).collect();
            serde_json::to_writer_pretty(&mut out, &rows)?;
            out.write_all(b"\n")?;
        }
        Format::Tsv => {
            let text = |s: &str| s.replace(['\t', '\n', '\r'], " ");
            let names: Vec<String> = table.columns.iter().map(|c| text(c)).collect();
            writeln!(out, "{}", names.join("\t"))?;
            for row in &table.rows {
                let cells: Vec<String> = row
                    .iter()
                    .map(|v| match v {
                        jsonlscan::Value::String(s) => text(s),
                        other => other.to_json().to_string(),
                    })
                    .collect();
                writeln!(out, "{}", cells.join("\t"))?;
            }
        }
    }
    out.flush()
}

fn print_stats(stats: &Stats) {
    eprintln!(
        "files {} | bytes {} | lines {} | skipped {} | parsed {} | invalid {} | matched {}",
        stats.files,
        stats.bytes,
        stats.lines,
        stats.skipped,
        stats.parsed,
        stats.invalid,
        stats.matched
    );
    for error in &stats.errors {
        eprintln!("unreadable: {error}");
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let (table, common) = match cli.command {
        Command::Search { needle, files } => {
            let found = jsonlscan::search(&files.paths, needle.as_bytes(), &files.options())
                .map_err(|e| e.to_string())?;
            let mut out = BufWriter::new(io::stdout().lock());
            for file in &found.files {
                writeln!(out, "{file}").map_err(|e| e.to_string())?;
            }
            out.flush().map_err(|e| e.to_string())?;
            if files.stats {
                print_stats(&found.stats);
            }
            return Ok(());
        }
        Command::Scan { select, common } => {
            let query = SelectQuery {
                filter: common
                    .filter
                    .as_deref()
                    .map(|f| parse("--where", f))
                    .transpose()?,
                select: parse("--select", &select)?,
            };
            (
                jsonlscan::scan(&common.files.paths, &query, &common.files.options()),
                common,
            )
        }
        Command::Aggregate {
            aggregate,
            group_by,
            common,
        } => {
            let query = AggregateQuery {
                filter: common
                    .filter
                    .as_deref()
                    .map(|f| parse("--where", f))
                    .transpose()?,
                group_by: group_by
                    .as_deref()
                    .map(|g| parse("--group-by", g))
                    .transpose()?
                    .unwrap_or_default(),
                aggregate: parse("--aggregate", &aggregate)?,
            };
            (
                jsonlscan::aggregate(&common.files.paths, &query, &common.files.options()),
                common,
            )
        }
        Command::Query { spec, common } => {
            let text = read_spec(&spec)?;
            let mut value: serde_json::Value = parse("spec", &text)?;
            if let (Some(filter), Some(obj)) = (&common.filter, value.as_object_mut()) {
                if obj.contains_key("where") {
                    return Err("the spec has a \"where\" already; leave out --where".to_owned());
                }
                obj.insert("where".to_owned(), parse("--where", filter)?);
            }
            let is_aggregate = value.get("aggregate").is_some();
            let result = if is_aggregate {
                let query: AggregateQuery =
                    serde_json::from_value(value).map_err(|e| format!("invalid spec: {e}"))?;
                jsonlscan::aggregate(&common.files.paths, &query, &common.files.options())
            } else {
                let query: SelectQuery =
                    serde_json::from_value(value).map_err(|e| format!("invalid spec: {e}"))?;
                jsonlscan::scan(&common.files.paths, &query, &common.files.options())
            };
            (result, common)
        }
    };
    let table = table.map_err(|e| e.to_string())?;
    write_table(&table, common.format).map_err(|e| e.to_string())?;
    if common.files.stats {
        print_stats(&table.stats);
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            // A closed pipe (`| head`) isn't an error worth reporting.
            if message.contains("Broken pipe") {
                return ExitCode::SUCCESS;
            }
            eprintln!("jsonlscan: {message}");
            ExitCode::from(2)
        }
    }
}
