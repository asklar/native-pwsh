// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const vm = require("node:vm");
const assert = require("node:assert/strict");
const test = require("node:test");
const html = readFileSync(join(__dirname, "benchmark-viewer.html"), "utf8");
const source = html.match(/<script id="benchmark-core">([\s\S]*?)<\/script>/)[1];
const context = { module: { exports: {} } };
vm.runInNewContext(source, context);
const { parse, aggregate, measurement, runKey } = context.module.exports;
const point = (median, samples = 20) => ({ medianLaunchToCompletionMs: median, samples, p95LaunchToCompletionMs: median * 2 });
const row = (id, route, engine, pwsh, samples = 20) => ({ id, expectedEngineRoute: route, status: "passed", engine: point(engine, samples), pwsh: point(pwsh, samples) });
const report = cases => ({ schema: "native-pwsh-command-benchmark-v1", cases });
const plain = value => JSON.parse(JSON.stringify(value));

test("aggregates equal-weight case medians and separates fallback, not sample counts", () => {
  const rows = [row("a", "native", 10, 100, 1), row("b", "native", 30, 200, 30), row("c", "fallback", 120, 100)];
  const result = plain(aggregate(rows, "total"));
  assert.equal(result.length, 2);
  assert.equal(result[0].engine, 20);
  assert.equal(result[0].pwsh, 150);
  assert.equal(result[0].ratio, 7.5);
  assert.deepEqual(result[0].engineSamples, [1, 30]);
  assert.equal(result[1].delta, 20);
});

test("missing, failed and invalid measurements are excluded and never coerced to zero", () => {
  const absent = row("missing", "native", null, 100);
  const failed = { ...row("failed", "native", 1, 2), status: "failed" };
  const invalid = row("invalid", "native", NaN, 100);
  const [result] = aggregate([absent, failed, invalid], "total");
  assert.equal(result.pairedCases, 0);
  assert.equal(result.excluded, 3);
  assert.equal(result.engine, null);
  assert.equal(result.pwsh, null);
  assert.equal(result.ratio, null);
  assert.equal(measurement(row("small", "native", 10, 20, 3), "engine", "total").p95, null);
});

test("complete reports accept BOM and preserve untrusted source text as data", () => {
  const value = report([{ ...row("<img src=x onerror=alert(1)>", "native", 10, 20), source: "</script>" }]);
  const actual = parse("\uFEFF" + JSON.stringify(value));
  assert.equal(actual.partial, false);
  assert.deepEqual(plain(actual.report), value);
  assert(!source.includes("innerHTML"));
  assert(!source.includes("eval("));
  assert(!source.includes("fetch("));
});

test("JSONL supports completed-case preliminary data and ignores only an incomplete final line", () => {
  const start = { schema: "native-pwsh-benchmark-progress-v1", event: "runStarted", requestedIterationsPerBackend: 20 };
  const entry = { schema: start.schema, event: "caseCompleted", case: row("a", "native", 10, 20) };
  const partial = [start, entry].map(JSON.stringify).join("\n") + '\n{"event":';
  assert.equal(parse(partial).partial, true);
  assert.equal(parse(partial).report.cases.length, 1);
  assert.throws(() => parse(partial + "\n"));
  const finish = { schema: start.schema, event: "runCompleted", report: report([entry.case]) };
  const complete = [start, entry, finish].map(JSON.stringify).join("\n") + "\n";
  assert.equal(parse(complete).partial, false);
  assert.throws(() => parse(complete + JSON.stringify(entry) + "\n"));
  finish.report = report([]);
  assert.throws(() => parse([start, entry, finish].map(JSON.stringify).join("\n")));
});

test("rejects duplicate IDs, unknown schemas, routes and corrupted records", () => {
  assert.throws(() => parse(JSON.stringify(report([row("a", "native", 1, 2), row("a", "fallback", 1, 2)]))));
  assert.throws(() => parse(JSON.stringify(report([row("a", "guess", 1, 2)]))));
  assert.throws(() => parse('{"schema":"other","cases":[]}'));
  assert.throws(() => parse('{"schema":"native-pwsh-benchmark-progress-v1","event":"runStarted"}\nINVALID\n'));
});

test("component measurements require actual paired component samples", () => {
  const sample = row("a", "native", 10, 20);
  assert.equal(aggregate([sample], "processCreation")[0].pairedCases, 0);
  sample.engine.components = { processCreation: point(2) };
  sample.pwsh.components = { processCreation: point(3) };
  const result = aggregate([sample], "processCreation")[0];
  assert.equal(result.engine, 2);
  assert.equal(result.pwsh, 3);
});

test("different runs with the same filename remain distinct while JSONL refresh retains its run", () => {
  assert.notEqual(runKey("report.json", 1, { runId: "first" }), runKey("report.json", 1, { runId: "second" }));
  assert.equal(runKey("progress.jsonl", 1, { runId: "same" }), runKey("progress.jsonl", 2, { runId: "same" }));
  assert.notEqual(runKey("old.json", 1, {}), runKey("old.json", 2, {}));
  const start = { schema: "native-pwsh-benchmark-progress-v1", event: "runStarted", runId: "first" };
  const finish = { schema: start.schema, event: "runCompleted", report: { ...report([]), runId: "second" } };
  assert.throws(() => parse([start, finish].map(JSON.stringify).join("\n")));
});
