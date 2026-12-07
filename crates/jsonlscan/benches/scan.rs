//! Synthetic benchmark: chat-transcript-like JSONL (70% of the lines aren't chat entries and
//! most of those never mention one, as in real transcripts), per-file aggregation, a scan and
//! a search.
//!
//! `cargo bench -p jsonlscan`; `scripts/bench.py` compares with Python on real data.

use std::fmt::Write as _;
use std::path::PathBuf;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use jsonlscan::{AggOp, Aggregate, AggregateQuery, Expr, Options, SelectQuery};

const FILES: usize = 40;
const LINES_PER_FILE: usize = 4_000;

fn write_corpus(dir: &std::path::Path) -> (Vec<PathBuf>, u64) {
    let filler = "lorem ipsum dolor sit amet ".repeat(40);
    let mut paths = Vec::new();
    let mut bytes = 0;
    for f in 0..FILES {
        let mut text = String::new();
        for i in 0..LINES_PER_FILE {
            let ts = format!(
                "2026-12-{:02}T{:02}:{:02}:00Z",
                1 + f % 28,
                i / 60 % 24,
                i % 60
            );
            match i % 10 {
                0..=1 => writeln!(
                    text,
                    r#"{{"type":"user","timestamp":"{ts}","cwd":"/work/{f}","message":{{"role":"user","content":"question {i} {filler}"}}}}"#
                ),
                2 => writeln!(
                    text,
                    r#"{{"type":"assistant","timestamp":"{ts}","message":{{"model":"model-{}","content":[{{"type":"text","text":"{filler}"}}],"usage":{{"input_tokens":{},"output_tokens":{}}}}}}}"#,
                    i % 3,
                    i % 97,
                    i % 89
                ),
                // Like real transcripts: most other entries never mention a chat type.
                3 => writeln!(
                    text,
                    r#"{{"type":"progress","timestamp":"{ts}","data":{{"message":{{"type":"user","content":"{filler}"}},"tool":"bash"}}}}"#
                ),
                _ => writeln!(
                    text,
                    r#"{{"type":"progress","timestamp":"{ts}","data":{{"output":"{filler}{filler}","tool":"bash"}}}}"#
                ),
            }
            .expect("writing to a String");
        }
        let path = dir.join(format!("{f:03}.jsonl"));
        bytes += text.len() as u64;
        std::fs::write(&path, text).expect("writing the corpus");
        paths.push(path);
    }
    (paths, bytes)
}

fn per_file() -> AggregateQuery {
    let mut query = AggregateQuery {
        filter: Some(Expr::field("type").is_in(["user", "assistant"])),
        ..AggregateQuery::default()
    };
    query.group_by.insert("file".into(), Expr::File);
    let assistant = Expr::field("type").eq("assistant");
    query
        .aggregate
        .insert("messages".into(), Aggregate::count());
    query.aggregate.insert(
        "first".into(),
        Aggregate::of(AggOp::Min, Expr::field("timestamp")),
    );
    query.aggregate.insert(
        "last".into(),
        Aggregate::of(AggOp::Max, Expr::field("timestamp")),
    );
    query.aggregate.insert(
        "cwd".into(),
        Aggregate::of(AggOp::First, Expr::field("cwd")),
    );
    query.aggregate.insert(
        "output".into(),
        Aggregate::of(AggOp::Sum, Expr::field("message.usage.output_tokens")).filter(assistant),
    );
    query
}

fn bench(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("temp dir");
    let (paths, bytes) = write_corpus(dir.path());
    let mut group = c.benchmark_group("transcripts");
    group.throughput(Throughput::Bytes(bytes));
    group.sample_size(20);

    let query = per_file();
    for (name, options) in [
        (
            "aggregate/1 thread",
            Options {
                threads: Some(1),
                ..Options::default()
            },
        ),
        ("aggregate/all threads", Options::default()),
        (
            "aggregate/all threads, mmap",
            Options {
                // SAFETY: the corpus isn't changed while it is scanned.
                mmap: unsafe { jsonlscan::Mmap::on() },
                ..Options::default()
            },
        ),
        (
            "aggregate/no prefilter",
            Options {
                prefilter: false,
                ..Options::default()
            },
        ),
    ] {
        group.bench_function(name, |b| {
            b.iter(|| jsonlscan::aggregate(&paths, &query, &options).expect("runs"))
        });
    }

    let select = SelectQuery {
        filter: Some(Expr::field("type").eq("user")),
        select: [
            ("at".to_owned(), Expr::field("timestamp")),
            ("line".to_owned(), Expr::Line),
        ]
        .into_iter()
        .collect(),
    };
    group.bench_function("scan/users", |b| {
        b.iter(|| jsonlscan::scan(&paths, &select, &Options::default()).expect("runs"));
    });
    group.bench_function("search/absent", |b| {
        b.iter(|| jsonlscan::search(&paths, b"no-such-text", &Options::default()).expect("runs"));
    });
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
