// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const test = require("node:test");
const assert = require("node:assert/strict");
const { summarize } = require("./benchmark-summary.cjs");
const point = (median, samples = 20) => ({ medianLaunchToCompletionMs: median, samples });
const row = (id, route, a, b, samples) => ({
  id, status: "passed", expectedEngineRoute: route, engine: point(a, samples), pwsh: point(b, samples)
});
const report = cases => ({ schema: "native-pwsh-command-benchmark-v1", failedCases: 0,
  cases, os: "windows", architecture: "x86_64", oracleIdentity: { Version: "7.7.1" } });

test("headline summary separates native/fallback and labels unequal samples and unknown identities", () => {
  const text = summarize(JSON.stringify(report([
    row("a", "native", 10, 100, 1), row("b", "native", 30, 200, 20),
    row("c", "fallback", 120, 100, 20)
  ])));
  assert.match(text, /Not recorded/);
  assert.match(text, /Native \| 2 \| 1, 20 \(unequal\) \/ 1, 20 \(unequal\) \| 20.0 ms \| 150.0 ms/);
  assert.match(text, /Fallback \| 1 \| 20 \/ 20 \| 120.0 ms \| 100.0 ms/);
  assert.match(text, /do not assume an idle or controlled host/);
});

test("cannot publish failed, empty, missing-pair, partial or mislabeled-revision evidence", () => {
  assert.throws(() => summarize(JSON.stringify(report([]))));
  assert.throws(() => summarize(JSON.stringify({ ...report([row("a", "native", 1, 2)]), failedCases: 1 })));
  assert.throws(() => summarize(JSON.stringify(report([{ ...row("a", "native", 1, 2), status: "failed" }]))));
  assert.throws(() => summarize(JSON.stringify(report([row("a", "native", null, 2)]))));
  assert.throws(() => summarize('{"schema":"native-pwsh-benchmark-progress-v1","event":"runStarted"}\n'));
  assert.throws(() => summarize(JSON.stringify(report([row("a", "native", 1, 2)])), { Commit: "latest" }));
});
