import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { aggregate, aggregateSync, scan, scanSync, search, searchSync } from "./index.js";

function sessions() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "jsonlscan-"));
  const a = [
    { type: "summary", summary: "Fix the parser" },
    { type: "user", timestamp: "2026-12-01T10:00:00Z", message: { content: "hello" } },
    { type: "assistant", timestamp: "2026-12-01T10:00:05Z", message: { model: "opus", usage: { output_tokens: 3 } } },
  ];
  const b = [
    { type: "user", timestamp: "2026-12-02T08:00:00Z", message: { content: [{ type: "text", text: "hi" }] } },
    { type: "assistant", timestamp: "2026-12-02T08:00:09Z", message: { model: "sonnet", usage: { output_tokens: 2 } } },
  ];
  fs.writeFileSync(path.join(dir, "a.jsonl"), a.map((l) => JSON.stringify(l)).join("\n") + "\nnot json\n");
  fs.writeFileSync(path.join(dir, "b.jsonl"), b.map((l) => JSON.stringify(l)).join("\n"));
  return dir;
}

const chat = { op: "in", expr: "type", values: ["user", "assistant"] };

test("scan returns rows in file order", async () => {
  const dir = sessions();
  const table = await scan([dir], { where: chat, select: { type: "type", content: "message.content" } });
  assert.deepEqual(table.columns, ["type", "content"]);
  assert.deepEqual(table.rows, [
    ["user", "hello"],
    ["assistant", null],
    ["user", [{ type: "text", text: "hi" }]],
    ["assistant", null],
  ]);
  assert.equal(table.stats.files, 2);
  assert.equal(table.stats.matched, 4);
  assert.deepEqual(scanSync([dir], { where: chat, select: { type: "type", content: "message.content" } }).rows, table.rows);
});

test("aggregate groups per file", async () => {
  const dir = sessions();
  const spec = {
    where: chat,
    group_by: { file: { kind: "file" } },
    aggregate: {
      n: { op: "count" },
      last: { op: "max", expr: "timestamp" },
      out: { op: "sum", expr: "message.usage.output_tokens" },
      models: { op: "distinct", expr: "message.model" },
    },
  };
  const table = await aggregate([dir], spec, { threads: 2, chunkSize: 16 });
  assert.deepEqual(table.columns, ["file", "n", "last", "out", "models"]);
  assert.deepEqual(
    table.rows.map((r) => [path.basename(r[0]), ...r.slice(1)]),
    [
      ["a.jsonl", 2, "2026-12-01T10:00:05Z", 3, ["opus"]],
      ["b.jsonl", 2, "2026-12-02T08:00:09Z", 2, ["sonnet"]],
    ],
  );
  assert.deepEqual(aggregateSync([dir], spec, { mmap: true }).rows, table.rows);
});

test("search lists files containing a text", async () => {
  const dir = sessions();
  const found = await search([dir], "sonnet");
  assert.deepEqual(found.files.map((f) => path.basename(f)), ["b.jsonl"]);
  assert.equal(searchSync([dir], "summary").files.length, 1);
});

test("invalid queries reject", async () => {
  const dir = sessions();
  await assert.rejects(aggregate([dir], { aggregate: { s: { op: "sum" } } }), /needs an expr/);
  await assert.rejects(scan([dir], { select: { a: "a" }, where: { op: "like" } }), /invalid query/);
  assert.throws(() => scanSync([dir], { select: { a: "a..b" } }), /invalid field path/);
  await assert.rejects(search([dir], ""), /non-empty/);
});

test("missing files are reported, not thrown", async () => {
  const dir = sessions();
  const table = await scan([dir, path.join(dir, "gone.jsonl")], { select: { t: "type" }, where: chat });
  assert.equal(table.rows.length, 4);
  assert.equal(table.stats.errors.length, 1);
  assert.match(table.stats.errors[0].path, /gone\.jsonl$/);
});

test("surrogates, overflow floats, and deep arrays in JSON values", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "jsonlscan-json-"));
  const deep128 = "[".repeat(128) + "]".repeat(128);
  const file = path.join(dir, "v.jsonl");
  fs.writeFileSync(
    file,
    '{"text":"cut \\ud83d","m":{"content":"cut \\ud83d"}}\n' +
      '{"text":"ok","m":[1e400]}\n' +
      `{"text":"deep","m":${deep128}}\n`,
  );
  const table = await scan([file], { select: { text: "text", m: "m" } });
  assert.equal(table.stats.invalid, 0);
  assert.deepEqual(table.rows[0], ["cut \ufffd", { content: "cut \ufffd" }]);
  assert.deepEqual(table.rows[1], ["ok", [null]]);
  let cur = table.rows[2][1];
  let depth = 0;
  while (Array.isArray(cur)) {
    depth += 1;
    cur = cur[0];
  }
  assert.equal(depth, 128);
});

test("deep and large values don't fail a query", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "jsonlscan-large-"));
  const nested = (levels) => '{"k":['.repeat(levels / 2) + "]}".repeat(levels / 2);
  const file = path.join(dir, "v.jsonl");
  const large = Array(1_000_000).fill(0);
  const values = [nested(130), nested(512), nested(514), '{"k":[1,-2.5,"é",true,null,{}]}', JSON.stringify(large)];
  fs.writeFileSync(file, values.map((v, n) => `{"n":${n},"v":${v}}`).join("\n"));
  const table = await scan([file], { select: { n: "n", v: "v" } });
  assert.deepEqual(table.rows.map((row) => row[0]), [0, 1, 2, 3, 4]);
  const depth = (v) => {
    let levels = 0;
    for (; v !== undefined; levels += 1) v = Array.isArray(v) ? v[0] : v.k;
    return levels;
  };
  assert.equal(depth(table.rows[0][1]), 130);
  assert.equal(depth(table.rows[1][1]), 512);
  assert.equal(table.rows[2][1], null);
  assert.deepEqual(table.rows[3][1], { k: [1, -2.5, "é", true, null, {}] });
  assert.equal(table.rows[4][1].length, 1_000_000);

  const spec = { aggregate: { all: { op: "distinct", expr: "v" } } };
  assert.equal(aggregateSync([file], spec).rows[0][0][4].length, 1_000_000);
});

test("large integers are BigInts", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "jsonlscan-bigint-"));
  const file = path.join(dir, "v.jsonl");
  const ids = ["9007199254740991", "9007199254740992", "-9007199254740993", "18446744073709551615"];
  fs.writeFileSync(file, [...ids, '"18446744073709551616"', "[9007199254740993]"].map((v) => `{"id":${v}}`).join("\n"));
  const find = (where) => scanSync([file], { select: { id: "id" }, where }).rows.map((row) => row[0]);
  assert.deepEqual(find(), [
    9007199254740991,
    9007199254740992n,
    -9007199254740993n,
    18446744073709551615n,
    "18446744073709551616",
    [9007199254740993n],
  ]);
  assert.deepEqual(find({ op: "gt", expr: "id", value: 9007199254740992n }), [18446744073709551615n]);
  assert.deepEqual(find({ op: "in", expr: "id", values: [2n ** 64n - 1n, -(2n ** 63n)] }), [18446744073709551615n]);
  // Without a type of its own, a larger one was compared as a string.
  const large = { op: "eq", expr: "id", value: 2n ** 64n };
  for (const where of [large, { ...large, value: -(2n ** 63n) - 1n }, { op: "or", args: [{ op: "in", expr: "id", values: [1, 2n ** 64n] }] }]) {
    assert.throws(() => find(where), /integer out of range/);
    await assert.rejects(aggregate([file], { where, aggregate: { n: { op: "count" } } }), /integer out of range/);
  }
  assert.deepEqual(find({ ...large, value: "18446744073709551616" }), ["18446744073709551616"]);
});

test("lines that aren't UTF-8 are invalid", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "jsonlscan-bytes-"));
  const file = path.join(dir, "v.jsonl");
  const lines = ['{"x":"2026-\xf0"}\n', '{"x":"M\xfcnchen"}\n', '{"x":"M\xc3\xbcnchen"}\n'];
  fs.writeFileSync(file, Buffer.from(lines.join(""), "latin1"));
  const spec = {
    group_by: { day: { kind: "slice", expr: "x", start: 0, end: 10 } },
    aggregate: { all: { op: "distinct", expr: "x" } },
  };
  const table = await aggregate([file], spec);
  assert.deepEqual(table.rows, [["München", ["München"]]]);
  assert.equal(table.stats.invalid, 2);
  assert.deepEqual((await scan([file], { select: { x: "x" } })).rows, [["München"]]);
});
