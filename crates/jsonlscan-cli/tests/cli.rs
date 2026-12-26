//! The binary end to end.

use std::path::Path;
use std::process::{Command, Output};

fn jsonlscan(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jsonlscan"))
        .args(args)
        .output()
        .expect("runs")
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).expect("utf-8")
}

fn corpus() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(
        dir.path().join("a.jsonl"),
        concat!(
            r#"{"type":"user","ts":"2026-12-01","n":1}"#,
            "\n",
            r#"{"type":"assistant","ts":"2026-12-02","n":2.5,"model":"opus"}"#,
            "\n",
            "broken\n"
        ),
    )
    .expect("write");
    std::fs::write(
        dir.path().join("b.jsonl"),
        r#"{"type":"assistant","ts":"2026-12-03","n":4,"model":"tab\tname"}"#,
    )
    .expect("write");
    dir
}

fn path(dir: &Path) -> &str {
    dir.to_str().expect("utf-8 path")
}

#[test]
fn scan_prints_json_lines() {
    let dir = corpus();
    let out = jsonlscan(&[
        "scan",
        path(dir.path()),
        "--select",
        r#"{"t":"type","n":"n"}"#,
        "--where",
        r#"{"op":"exists","expr":"n"}"#,
    ]);
    assert_eq!(
        stdout(&out),
        "{\"t\":\"user\",\"n\":1}\n{\"t\":\"assistant\",\"n\":2.5}\n{\"t\":\"assistant\",\"n\":4}\n"
    );
}

#[test]
fn aggregate_as_tsv_with_stats() {
    let dir = corpus();
    let out = jsonlscan(&[
        "aggregate",
        path(dir.path()),
        "--group-by",
        r#"{"type":"type"}"#,
        "--aggregate",
        r#"{"n":{"op":"count"},"sum":{"op":"sum","expr":"n"},"models":{"op":"distinct","expr":"model"}}"#,
        "--format",
        "tsv",
        "--stats",
    ]);
    assert_eq!(
        stdout(&out),
        "type\tn\tsum\tmodels\nuser\t1\t1\t[]\nassistant\t2\t6.5\t[\"opus\",\"tab\\tname\"]\n"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("files 2"), "{stderr}");
    assert!(stderr.contains("invalid 1"), "{stderr}");
}

#[test]
fn tsv_keeps_rows_and_columns() {
    let dir = tempfile::tempdir().expect("temp dir");
    let line = r#"{"id":1,"msg":"10%\r100%\r\nto\tdo"}"#;
    std::fs::write(dir.path().join("a.jsonl"), line).expect("write");
    let out = jsonlscan(&[
        "scan",
        path(dir.path()),
        "--select",
        r#"{"id":"id","the\tmsg\r\n":"msg"}"#,
        "--format",
        "tsv",
    ]);
    assert_eq!(stdout(&out), "id\tthe msg  \n1\t10% 100%  to do\n");
}

#[test]
fn floats_are_exact() {
    let dir = tempfile::tempdir().expect("temp dir");
    let line = r#"{"x":0.47584800000000005,"o":{"v":[0.47584800000000005]}}"#;
    std::fs::write(dir.path().join("f.jsonl"), line).expect("write");
    let out = jsonlscan(&[
        "scan",
        path(dir.path()),
        "--select",
        r#"{"x":"x","o":"o"}"#,
        "--where",
        r#"{"op":"eq","expr":"x","value":0.47584800000000005}"#,
    ]);
    assert_eq!(stdout(&out), format!("{line}\n"));
}

#[test]
fn query_from_a_spec_file() {
    let dir = corpus();
    let spec = dir.path().join("spec.json");
    std::fs::write(&spec, r#"{"aggregate":{"last":{"op":"max","expr":"ts"}}}"#).expect("write");
    let at = format!("@{}", spec.display());
    let out = jsonlscan(&["query", &at, path(dir.path()), "--format", "json"]);
    let value: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(value, serde_json::json!([{"last": "2026-12-03"}]));
    // --where merges into a spec without one.
    let out = jsonlscan(&[
        "query",
        &at,
        path(dir.path()),
        "--where",
        r#"{"op":"eq","expr":"type","value":"user"}"#,
    ]);
    assert_eq!(stdout(&out), "{\"last\":\"2026-12-01\"}\n");
}

#[test]
fn search_lists_files() {
    let dir = corpus();
    let out = jsonlscan(&["search", "opus", path(dir.path())]);
    let files: Vec<String> = stdout(&out).lines().map(str::to_owned).collect();
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("a.jsonl"));
}

#[test]
fn errors_exit_with_2() {
    let dir = corpus();
    let out = jsonlscan(&["scan", path(dir.path()), "--select", r#"{"a":"a..b"}"#]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid field path"));
    let out = jsonlscan(&["aggregate", path(dir.path()), "--aggregate", "not json"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid --aggregate"));
}
