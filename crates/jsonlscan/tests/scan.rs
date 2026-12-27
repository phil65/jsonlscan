//! End-to-end tests over real files.

use std::path::{Path, PathBuf};

use jsonlscan::{
    AggOp, Aggregate, AggregateQuery, Expr, Options, Predicate, SelectQuery, Table, Value,
    ValueType,
};
use proptest::prelude::*;

fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path
}

fn select(filter: Option<Predicate>, columns: &[(&str, Expr)]) -> SelectQuery {
    SelectQuery {
        filter,
        select: columns
            .iter()
            .map(|(n, e)| ((*n).to_owned(), e.clone()))
            .collect(),
    }
}

fn sessions() -> (tempfile::TempDir, Vec<PathBuf>) {
    let dir = tempfile::tempdir().unwrap();
    let a = write(
        dir.path(),
        "a.jsonl",
        concat!(
            r#"{"type":"summary","summary":"Fix the parser"}"#,
            "\n",
            r#"{"type":"user","timestamp":"2026-12-01T10:00:00Z","cwd":"/work","message":{"content":"hello\nthere"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:05Z","message":{"model":"opus","usage":{"input_tokens":10,"output_tokens":3}}}"#,
            "\n",
            "not json at all\n",
            "\n",
            r#"{"type":"assistant","timestamp":"2026-12-01T10:01:00Z","message":{"model":"sonnet","usage":{"input_tokens":7,"output_tokens":1.5}}}"#,
            "\n",
        ),
    );
    let b = write(
        dir.path(),
        "b.jsonl",
        concat!(
            "\u{feff}",
            r#"{"type":"user","timestamp":"2026-12-02T08:00:00Z","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"progress","data":{"type":"user"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-12-02T08:00:09Z","message":{"model":"opus","usage":{"input_tokens":1,"output_tokens":2}}}"#,
        ),
    );
    (dir, vec![a, b])
}

fn chat() -> Predicate {
    Expr::field("type").is_in(["user", "assistant"])
}

#[test]
fn scan_selects_values_in_file_order() {
    let (_dir, files) = sessions();
    let query = select(
        Some(chat()),
        &[
            ("type", Expr::field("type")),
            ("tokens", Expr::field("message.usage.input_tokens")),
            ("content", Expr::field("message.content")),
            ("line", Expr::Line),
        ],
    );
    let table = jsonlscan::scan(&files, &query, &Options::default()).unwrap();
    assert_eq!(table.columns, ["type", "tokens", "content", "line"]);
    let types: Vec<&Value> = table.rows.iter().map(|r| &r[0]).collect();
    assert_eq!(
        types,
        [
            &"user".into(),
            &"assistant".into(),
            &"assistant".into(),
            &"user".into(),
            &"assistant".into()
        ]
    );
    // Missing values are null; arrays keep their JSON text; strings are unescaped.
    assert_eq!(table.rows[0][1], Value::Null);
    assert_eq!(table.rows[0][2], Value::String("hello\nthere".into()));
    assert_eq!(
        table.rows[3][2],
        Value::Json(r#"[{"type":"text","text":"hi"}]"#.into())
    );
    // Line numbers count every physical line, blank and invalid ones included.
    let lines: Vec<&Value> = table.rows.iter().map(|r| &r[3]).collect();
    assert_eq!(
        lines,
        [
            &Value::Int(2),
            &Value::Int(3),
            &Value::Int(6),
            &Value::Int(1),
            &Value::Int(3)
        ]
    );
    let stats = &table.stats;
    assert_eq!((stats.files, stats.lines, stats.matched), (2, 8, 5));
    // "not json at all" and the summary line never reach the parser; the progress line
    // contains "user" (nested), so it is parsed and then doesn't match.
    assert_eq!(stats.invalid, 0);
    assert_eq!(stats.skipped, 2);
    assert_eq!(stats.parsed, 6);
}

#[test]
fn invalid_lines_are_counted_when_parsed() {
    let (_dir, files) = sessions();
    let query = select(None, &[("type", Expr::field("type"))]);
    let table = jsonlscan::scan(&files, &query, &Options::default()).unwrap();
    assert_eq!(table.stats.invalid, 1);
    assert_eq!(table.rows.len(), 7);
}

#[test]
fn per_file_metadata_like_a_session_list() {
    let (_dir, files) = sessions();
    let user = Expr::field("type").eq("user");
    let mut query = AggregateQuery {
        filter: Some(chat().or(Expr::field("type").eq("summary"))),
        ..Default::default()
    };
    query.group_by.insert("file".into(), Expr::File);
    let aggs = [
        ("messages", Aggregate::count().filter(chat())),
        ("first", Aggregate::of(AggOp::Min, Expr::field("timestamp"))),
        ("last", Aggregate::of(AggOp::Max, Expr::field("timestamp"))),
        ("cwd", Aggregate::of(AggOp::First, Expr::field("cwd"))),
        (
            "summary",
            Aggregate::of(AggOp::First, Expr::field("summary")),
        ),
        (
            "prompt",
            Aggregate::of(AggOp::First, Expr::field("message.content")).filter(
                user.clone()
                    .and(Expr::field("message.content").is_type(ValueType::String)),
            ),
        ),
        (
            "models",
            Aggregate::of(AggOp::Distinct, Expr::field("message.model")),
        ),
        (
            "input",
            Aggregate::of(AggOp::Sum, Expr::field("message.usage.input_tokens")),
        ),
        (
            "output",
            Aggregate::of(AggOp::Sum, Expr::field("message.usage.output_tokens")),
        ),
    ];
    for (name, agg) in aggs {
        query.aggregate.insert(name.into(), agg);
    }
    let table = jsonlscan::aggregate(&files, &query, &Options::default()).unwrap();
    assert_eq!(table.rows.len(), 2);
    let a = &table.rows[0];
    assert_eq!(a[0], Value::String(files[0].to_string_lossy().into_owned()));
    assert_eq!(a[1], Value::Int(3));
    assert_eq!(a[2], "2026-12-01T10:00:00Z".into());
    assert_eq!(a[3], "2026-12-01T10:01:00Z".into());
    assert_eq!(a[4], "/work".into());
    assert_eq!(a[5], "Fix the parser".into());
    assert_eq!(a[6], "hello\nthere".into());
    assert_eq!(a[7], Value::List(vec!["opus".into(), "sonnet".into()]));
    assert_eq!(a[8], Value::Int(17));
    assert_eq!(a[9], Value::Float(4.5));
    let b = &table.rows[1];
    assert_eq!(b[1], Value::Int(2));
    assert_eq!(b[4], Value::Null);
    // The prompt of b is a list of parts, not a string.
    assert_eq!(b[6], Value::Null);
}

#[test]
fn stats_grouped_by_day_and_model() {
    let (_dir, files) = sessions();
    let mut query = AggregateQuery {
        filter: Some(Expr::field("type").eq("assistant")),
        ..Default::default()
    };
    query
        .group_by
        .insert("day".into(), Expr::field("timestamp").slice(0, Some(10)));
    query
        .group_by
        .insert("model".into(), Expr::field("message.model"));
    query.aggregate.insert("n".into(), Aggregate::count());
    let table = jsonlscan::aggregate(&files, &query, &Options::default()).unwrap();
    let rows: Vec<Vec<String>> = table
        .rows
        .iter()
        .map(|r| r.iter().map(|v| v.to_json().to_string()).collect())
        .collect();
    assert_eq!(
        rows,
        [
            ["\"2026-12-01\"", "\"opus\"", "1"],
            ["\"2026-12-01\"", "\"sonnet\"", "1"],
            ["\"2026-12-02\"", "\"opus\"", "1"],
        ]
    );
}

#[test]
fn one_group_without_keys_even_without_lines() {
    let dir = tempfile::tempdir().unwrap();
    let mut query = AggregateQuery::default();
    query.aggregate.insert("n".into(), Aggregate::count());
    query
        .aggregate
        .insert("s".into(), Aggregate::of(AggOp::Sum, Expr::field("x")));
    query
        .aggregate
        .insert("f".into(), Aggregate::of(AggOp::First, Expr::field("x")));
    let table =
        jsonlscan::aggregate(&[dir.path().to_path_buf()], &query, &Options::default()).unwrap();
    assert_eq!(
        table.rows,
        [vec![Value::Int(0), Value::Int(0), Value::Null]]
    );
    assert_eq!(table.stats.files, 0);
}

#[test]
fn missing_files_are_reported_not_fatal() {
    let (dir, mut files) = sessions();
    files.push(dir.path().join("gone.jsonl"));
    let table = jsonlscan::scan(
        &files,
        &select(Some(chat()), &[("t", Expr::field("type"))]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(table.rows.len(), 5);
    assert_eq!(table.stats.errors.len(), 1);
    assert!(table.stats.errors[0].path.ends_with("gone.jsonl"));
}

#[test]
fn search_finds_files_containing_text() {
    let (_dir, files) = sessions();
    let found = jsonlscan::search(
        &files,
        b"sonnet",
        &Options {
            chunk_size: Some(7),
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(found.files, [files[0].to_string_lossy().into_owned()]);
    let found = jsonlscan::search(&files, b"opus", &Options::default()).unwrap();
    assert_eq!(found.files.len(), 2);
    assert!(jsonlscan::search(&files, b"", &Options::default()).is_err());
}

#[test]
fn escaped_text_needs_the_prefilter_off() {
    let dir = tempfile::tempdir().unwrap();
    // A writer may escape any character; nobody escapes ASCII letters in practice.
    let file = write(dir.path(), "e.jsonl", "{\"type\":\"\\u0075ser\"}\n");
    let query = select(
        Some(Expr::field("type").eq("user")),
        &[("t", Expr::field("type"))],
    );
    let on = jsonlscan::scan(std::slice::from_ref(&file), &query, &Options::default()).unwrap();
    assert!(on.rows.is_empty());
    let off = jsonlscan::scan(
        &[file],
        &query,
        &Options {
            prefilter: false,
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(off.rows, [vec![Value::String("user".into())]]);
}

#[test]
fn raw_offset_and_parent_paths() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(
        dir.path(),
        "r.jsonl",
        "{\"m\":{\"u\":{\"i\":1}}}\r\n{\"m\":{\"u\":{\"i\":2}}}\n",
    );
    let query = select(
        Some(Expr::field("m.u.i").gt(1_i64)),
        &[
            ("m", Expr::field("m")),
            ("i", Expr::field("m.u.i")),
            ("raw", Expr::Raw),
            ("at", Expr::Offset),
        ],
    );
    let table = jsonlscan::scan(&[file], &query, &Options::default()).unwrap();
    assert_eq!(
        table.rows,
        [vec![
            Value::Json(r#"{"u":{"i":2}}"#.into()),
            Value::Int(2),
            Value::String(r#"{"m":{"u":{"i":2}}}"#.into()),
            Value::Int(21),
        ]]
    );
}

#[test]
fn invalid_queries_fail_early() {
    // Keys and indices at one position are fine: whichever the line has.
    let q = select(
        None,
        &[("a", Expr::field("a.b")), ("b", Expr::field("a[0]"))],
    );
    assert!(jsonlscan::scan(&[], &q, &Options::default()).is_ok());
    assert!(
        serde_json::from_value::<SelectQuery>(serde_json::json!({"select": {"a": "a..b"}}))
            .is_err()
    );
    assert!(jsonlscan::scan(&[], &select(None, &[]), &Options::default()).is_err());
    let q = select(None, &[("a", Expr::field("a"))]);
    assert!(
        jsonlscan::scan(
            &[],
            &q,
            &Options {
                threads: Some(0),
                ..Options::default()
            }
        )
        .is_err()
    );
}

// -- Property: chunking, threads and the prefilter never change a result. --

fn arb_line() -> impl Strategy<Value = String> {
    let kind = prop_oneof![
        Just("user"),
        Just("assistant"),
        Just("summary"),
        Just("üser"),
        Just("a/b")
    ];
    let text = prop_oneof![
        Just("x".to_owned()),
        Just("ä \"q\" \\ /".to_owned()),
        "[a-z]{0,6}"
    ];
    let number = prop_oneof![
        (-5_i64..50).prop_map(serde_json::Value::from),
        (0.0..10.0_f64).prop_map(serde_json::Value::from)
    ];
    (kind, text, number, any::<bool>(), 0..10_u8).prop_map(|(kind, text, number, nested, junk)| {
        if junk == 0 {
            return "{\"type\": \"user\", broken".to_owned();
        }
        if junk == 1 {
            return String::new();
        }
        let mut obj = serde_json::json!({"type": kind, "text": text, "n": number});
        if nested {
            obj["m"] = serde_json::json!({"model": text, "usage": {"in": number}});
        } else if junk == 2 {
            // `m.model` runs into a string, an array or null: missing, not invalid.
            obj["m"] = [
                serde_json::json!("flat"),
                serde_json::json!([1, 2]),
                serde_json::Value::Null,
            ][usize::from(text.len() % 3 == 0) + usize::from(kind == "user")]
            .clone();
        } else if junk == 3 {
            return serde_json::json!([kind, text]).to_string();
        }
        obj.to_string()
    })
}

fn arb_files() -> impl Strategy<Value = Vec<Vec<String>>> {
    prop::collection::vec(prop::collection::vec(arb_line(), 0..40), 1..4)
}

fn run_both(files: &[PathBuf], options: &Options) -> (Table, Table) {
    let filter = Expr::field("type")
        .is_in(["user", "assistant", "üser"])
        .and(
            Expr::field("text")
                .contains("x")
                .negate()
                .or(Expr::field("n").gte(3_i64)),
        );
    let rows = jsonlscan::scan(
        files,
        &select(
            Some(filter.clone()),
            &[
                ("t", Expr::field("type")),
                ("model", Expr::field("m.model")),
                ("line", Expr::Line),
                ("file", Expr::File),
            ],
        ),
        options,
    )
    .unwrap();
    let mut query = AggregateQuery {
        filter: Some(filter),
        ..Default::default()
    };
    query.group_by.insert("t".into(), Expr::field("type"));
    for (name, op) in [
        ("count", AggOp::Count),
        ("sum", AggOp::Sum),
        ("min", AggOp::Min),
        ("max", AggOp::Max),
        ("first", AggOp::First),
        ("last", AggOp::Last),
        ("distinct", AggOp::Distinct),
    ] {
        query
            .aggregate
            .insert(name.into(), Aggregate::of(op, Expr::field("n")));
    }
    query.aggregate.insert(
        "first_line".into(),
        Aggregate::of(AggOp::First, Expr::Line).filter(Expr::field("m").exists()),
    );
    let groups = jsonlscan::aggregate(files, &query, options).unwrap();
    (rows, groups)
}

fn strip(mut t: Table) -> Table {
    // Which lines were skipped or parsed depends on the prefilter; the results must not.
    t.stats.skipped = 0;
    t.stats.parsed = 0;
    t.stats.invalid = 0;
    t
}

proptest! {
    #[test]
    fn chunking_threads_and_prefilter_agree(
        files in arb_files(),
        chunk in 1_usize..200,
        threads in 1_usize..5,
        mmap in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = files
            .iter()
            .enumerate()
            .map(|(i, lines)| write(dir.path(), &format!("{i}.jsonl"), &lines.join("\n")))
            .collect();
        let reference = Options { threads: Some(1), chunk_size: Some(1 << 30), prefilter: false, ..Options::default() };
        let (rows_ref, groups_ref) = run_both(&paths, &reference);
        // SAFETY: the temp files aren't changed while they are scanned.
        let mmap = if mmap { unsafe { jsonlscan::Mmap::on() } } else { jsonlscan::Mmap::OFF };
        let options = Options { threads: Some(threads), chunk_size: Some(chunk), prefilter: true, mmap, ..Options::default() };
        let (rows, groups) = run_both(&paths, &options);
        prop_assert_eq!(strip(rows), strip(rows_ref));
        prop_assert_eq!(strip(groups), strip(groups_ref));
    }
}

#[test]
fn type_mismatches_along_a_path_are_missing_values_not_invalid_lines() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(
        dir.path(),
        "m.jsonl",
        concat!(
            r#"{"id":1,"a":"text"}"#,
            "\n",
            r#"{"id":2,"a":[1,2]}"#,
            "\n",
            r#"{"id":3,"a":{"b":5}}"#,
            "\n",
            r#"{"id":4,"a":null}"#,
            "\n",
            "[1,2,3]\n",
            "42\n",
            "\"just a string\"\n",
            r#"{"id":5,"a":{"b":{"c":1}},"x":[{"y":1}]}"#,
            "\n",
        ),
    );
    let query = select(
        None,
        &[
            ("id", Expr::field("id")),
            ("b", Expr::field("a.b")),
            ("x0", Expr::field("x[0].y")),
        ],
    );
    let table = jsonlscan::scan(&[file], &query, &Options::default()).unwrap();
    let ids: Vec<&Value> = table.rows.iter().map(|r| &r[0]).collect();
    assert_eq!(
        ids,
        [
            &Value::Int(1),
            &Value::Int(2),
            &Value::Int(3),
            &Value::Int(4),
            &Value::Null,
            &Value::Null,
            &Value::Null,
            &Value::Int(5)
        ],
        "{:?}",
        table.stats
    );
    assert_eq!(table.rows[2][1], Value::Int(5));
    assert_eq!(table.rows[7][1], Value::Json(r#"{"c":1}"#.into()));
    assert_eq!(table.rows[7][2], Value::Int(1));
    assert_eq!(table.stats.invalid, 0);
}

#[test]
fn lines_broken_after_the_read_fields_are_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(
        dir.path(),
        "t.jsonl",
        concat!(
            r#"{"type":"user","a":1, BROKEN"#,
            "\n",
            r#"{"type":"user","a":2,"z":[1,2"#,
            "\n",
            r#"{"type":"user","a":3}"#,
            "\n",
        ),
    );
    let table = jsonlscan::scan(
        &[file],
        &select(None, &[("a", Expr::field("a"))]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(table.rows, [vec![Value::Int(3)]]);
    assert_eq!(table.stats.invalid, 2);
}

#[test]
fn lines_that_are_not_utf_8_are_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let files = [dir.path().join("l.jsonl")];
    std::fs::write(
        &files[0],
        b"{\"a\":\"M\xFCnchen\",\"n\":1}\n{\"a\":\"M\xC3\xBCnchen\",\"n\":2}\n{\"n\":3,\"z\":\"\xE6\x97\"}\n",
    )
    .unwrap();
    let query = select(
        None,
        &[
            ("a", Expr::field("a").slice(0, Some(3))),
            ("n", Expr::field("n")),
        ],
    );
    let table = jsonlscan::scan(&files, &query, &Options::default()).unwrap();
    assert_eq!(table.stats.invalid, 2);
    assert_eq!(table.rows, [vec![Value::from("Mün"), Value::Int(2)]]);

    // `raw` doesn't need the line parsed: what isn't UTF-8 is replaced.
    let query = select(None, &[("raw", Expr::Raw)]);
    let table = jsonlscan::scan(&files, &query, &Options::default()).unwrap();
    assert_eq!(table.stats.invalid, 0);
    assert_eq!(
        table.rows[0][0],
        Value::from("{\"a\":\"M\u{fffd}nchen\",\"n\":1}")
    );
}

#[test]
fn the_file_is_a_string_in_conditions_and_aggregates() {
    let dir = tempfile::tempdir().unwrap();
    let z = write(dir.path(), "z.jsonl", "{\"a\":1}\n");
    let a = write(dir.path(), "a.jsonl", "{\"a\":2}\n");
    let files = [z, a.clone()];
    let a_name = a.to_string_lossy().into_owned();
    let query = select(
        Some(Expr::File.eq(a_name.as_str())),
        &[("a", Expr::field("a"))],
    );
    assert_eq!(
        jsonlscan::scan(&files, &query, &Options::default())
            .unwrap()
            .rows,
        [vec![Value::Int(2)]]
    );
    let query = select(
        Some(Expr::File.ends_with("z.jsonl")),
        &[("a", Expr::field("a"))],
    );
    assert_eq!(
        jsonlscan::scan(&files, &query, &Options::default())
            .unwrap()
            .rows,
        [vec![Value::Int(1)]]
    );
    let mut query = AggregateQuery::default();
    query
        .aggregate
        .insert("min".into(), Aggregate::of(AggOp::Min, Expr::File));
    let table = jsonlscan::aggregate(&files, &query, &Options::default()).unwrap();
    assert_eq!(table.rows, [vec![Value::String(a_name)]]);
}

#[test]
fn long_lines_across_many_tiny_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let long = "x".repeat(100_000);
    let file = write(
        dir.path(),
        "l.jsonl",
        &format!("{{\"a\":\"{long}\"}}\n{{\"a\":\"short\"}}\n"),
    );
    for mmap in [jsonlscan::Mmap::OFF, unsafe { jsonlscan::Mmap::on() }] {
        let options = Options {
            chunk_size: Some(64),
            mmap,
            ..Options::default()
        };
        let query = select(
            None,
            &[("n", Expr::Line), ("a", Expr::field("a").slice(0, Some(3)))],
        );
        let table = jsonlscan::scan(std::slice::from_ref(&file), &query, &options).unwrap();
        assert_eq!(
            table.rows,
            [
                vec![Value::Int(1), "xxx".into()],
                vec![Value::Int(2), "sho".into()]
            ]
        );
        assert_eq!(table.stats.bytes, std::fs::metadata(&file).unwrap().len());
    }
}

#[test]
fn byte_counts_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    for content in ["{\"a\":1}\r\n{\"a\":2}\r\n", "{\"a\":1}", "\n\n{\"a\":1}\n"] {
        let file = write(dir.path(), "b.jsonl", content);
        for chunk in [1, 3, 1 << 20] {
            let options = Options {
                chunk_size: Some(chunk),
                ..Options::default()
            };
            let table = jsonlscan::scan(
                std::slice::from_ref(&file),
                &select(None, &[("a", Expr::field("a"))]),
                &options,
            )
            .unwrap();
            assert_eq!(
                table.stats.bytes,
                content.len() as u64,
                "{content:?} chunk {chunk}"
            );
            let found = jsonlscan::search(std::slice::from_ref(&file), b"nope", &options).unwrap();
            assert_eq!(
                found.stats.bytes,
                content.len() as u64,
                "{content:?} chunk {chunk}"
            );
        }
    }
}

#[test]
fn search_needles_stay_within_lines() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(dir.path(), "s.jsonl", "aaaa\nbbbb\n");
    assert!(
        jsonlscan::search(
            std::slice::from_ref(&file),
            b"aaaa\nbbbb",
            &Options::default()
        )
        .is_err()
    );
    for chunk in [1, 5, 100] {
        let options = Options {
            chunk_size: Some(chunk),
            ..Options::default()
        };
        assert_eq!(
            jsonlscan::search(std::slice::from_ref(&file), b"bbbb", &options)
                .unwrap()
                .files
                .len(),
            1
        );
    }
}

#[cfg(unix)]
#[test]
fn devices_and_pipes_are_reported() {
    let table = jsonlscan::scan(
        &[PathBuf::from("/dev/null")],
        &select(None, &[("a", Expr::field("a"))]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(table.stats.errors.len(), 1);
    assert!(table.stats.errors[0].message.contains("not a regular file"));
}

#[test]
fn cancelled_queries_return_cancelled_error() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let (_dir, files) = sessions();
    let cancel = Arc::new(AtomicBool::new(true));
    let options = Options {
        cancel: Some(cancel),
        ..Options::default()
    };
    assert!(matches!(
        jsonlscan::scan(
            &files,
            &select(None, &[("t", Expr::field("type"))]),
            &options
        ),
        Err(jsonlscan::Error::Cancelled)
    ));
    let mut agg = AggregateQuery::default();
    agg.aggregate.insert("n".into(), Aggregate::count());
    assert!(matches!(
        jsonlscan::aggregate(&files, &agg, &options),
        Err(jsonlscan::Error::Cancelled)
    ));
    assert!(matches!(
        jsonlscan::search(&files, b"opus", &options),
        Err(jsonlscan::Error::Cancelled)
    ));
}

#[test]
fn lone_surrogates_in_strings_and_keys_become_replacement_char() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(
        dir.path(),
        "s.jsonl",
        "{\"type\":\"user\",\"text\":\"cut \\ud83d\"}\n{\"k\\ud83d\":1,\"type\":\"key\"}\n",
    );
    let table = jsonlscan::scan(
        std::slice::from_ref(&file),
        &select(
            None,
            &[
                ("type", Expr::field("type")),
                ("text", Expr::field("text")),
                ("k", Expr::field("k\u{FFFD}")),
            ],
        ),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(table.stats.invalid, 0);
    assert_eq!(
        table.rows,
        [
            vec!["user".into(), "cut \u{FFFD}".into(), Value::Null],
            vec!["key".into(), Value::Null, Value::Int(1)],
        ]
    );
    for pred in [
        Expr::field("text").exists(),
        Expr::field("text").is_type(ValueType::String),
        Expr::field("text").starts_with("cut"),
    ] {
        let matched = jsonlscan::scan(
            std::slice::from_ref(&file),
            &select(Some(pred), &[("type", Expr::field("type"))]),
            &Options::default(),
        )
        .unwrap();
        assert_eq!(matched.rows.len(), 1);
    }
    let mut agg = AggregateQuery::default();
    agg.aggregate
        .insert("n".into(), Aggregate::of(AggOp::Count, Expr::field("text")));
    let counted = jsonlscan::aggregate(&[file], &agg, &Options::default()).unwrap();
    assert_eq!(counted.rows, [vec![Value::Int(1)]]);
}

#[test]
fn arrays_and_objects_with_surrogates_overflow_numbers_and_deep_nesting() {
    let dir = tempfile::tempdir().unwrap();
    let deep_128 = format!("{}{}", "[".repeat(128), "]".repeat(128));
    let deep_600 = format!("{}{}", "[".repeat(600), "]".repeat(600));
    let file = write(
        dir.path(),
        "v.jsonl",
        &format!(
            "{{\"m\":{{\"content\":\"cut \\ud83d\"}}}}\n{{\"m\":[1e400]}}\n{{\"m\":{deep_128}}}\n{{\"m\":{deep_600}}}\n{{\"m\":[1]}}\n"
        ),
    );
    let table = jsonlscan::scan(
        &[file],
        &select(None, &[("m", Expr::field("m"))]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(table.stats.invalid, 0);
    assert_eq!(table.rows.len(), 5);
    assert_eq!(
        table.rows[0][0].to_json(),
        serde_json::json!({"content": "cut \u{FFFD}"})
    );
    assert_eq!(table.rows[1][0].to_json(), serde_json::json!([null]));
    let mut cur = &table.rows[2][0].to_json();
    let mut depth = 0;
    while let Some(arr) = cur.as_array() {
        depth += 1;
        if let Some(first) = arr.first() {
            cur = first;
        } else {
            break;
        }
    }
    assert_eq!(depth, 128);
    assert_eq!(table.rows[3][0].to_json(), serde_json::Value::Null);
    assert_eq!(table.rows[4][0].to_json(), serde_json::json!([1]));
}

#[test]
fn raw_invalid_utf8_lines_are_counted_as_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bad_utf8.jsonl");
    std::fs::write(
        &file,
        b"{\"a\":\"\xff\"}\n{\"a\":1,\"b\":\"\xff\"}\n{\"a\":\"ok\"}\n",
    )
    .unwrap();
    let table = jsonlscan::scan(
        &[file],
        &select(None, &[("a", Expr::field("a"))]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(table.stats.invalid, 2);
    assert_eq!(table.rows, [vec!["ok".into()]]);
}

#[test]
fn raw_prefilter_matches_replacement_char_on_non_utf8_lines() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("raw_non_utf8.jsonl");
    std::fs::write(&file, b"hello \xff\n\xff world\n").unwrap();
    for (pred, expected_rows) in [
        (Expr::Raw.contains("\u{FFFD}"), 2),
        (Expr::Raw.starts_with("\u{FFFD}"), 1),
        (Expr::Raw.ends_with("\u{FFFD}"), 1),
    ] {
        let query = select(Some(pred), &[("r", Expr::Raw)]);
        let on = jsonlscan::scan(std::slice::from_ref(&file), &query, &Options::default()).unwrap();
        let off = jsonlscan::scan(
            std::slice::from_ref(&file),
            &query,
            &Options {
                prefilter: false,
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(on.rows, off.rows);
        assert_eq!(on.rows.len(), expected_rows);
    }
}

#[test]
fn invalid_unicode_escapes_in_ignored_fields_are_counted_as_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(
        dir.path(),
        "bad_u.jsonl",
        "{\"a\":1,\"b\":\"\\uZZZZ\"}\n{\"a\":1,\"b\":\"\\u12\\\"\"}\n{\"a\":2,\"b\":\"\\\\uZZZZ\"}\n",
    );
    let table = jsonlscan::scan(
        &[file],
        &select(None, &[("a", Expr::field("a"))]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(table.stats.invalid, 2);
    assert_eq!(table.rows, [vec![Value::Int(2)]]);
}

#[test]
fn exact_sum_keeps_small_terms_when_huge_and_small_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let p512 = 2.0_f64.powi(512);
    let p511 = 2.0_f64.powi(511);
    let file = write(
        dir.path(),
        "fsum.jsonl",
        &format!(
            "{{\"x\":{p512:?}}}\n{{\"x\":{neg:?}}}\n{{\"x\":{neg:?}}}\n{{\"x\":1e-200}}\n",
            neg = -p511
        ),
    );
    let mut query = AggregateQuery::default();
    query
        .aggregate
        .insert("s".into(), Aggregate::of(AggOp::Sum, Expr::field("x")));
    let table = jsonlscan::aggregate(&[file], &query, &Options::default()).unwrap();
    assert_eq!(table.rows, [vec![Value::Float(1e-200)]]);
}
