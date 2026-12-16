// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const test = require("node:test");
const assert = require("node:assert/strict");
const { portable, bundledViewer } = require("./export-benchmark.cjs");
const hash = "a".repeat(64), revision = "b".repeat(40);
const measurement = { samples: 20, medianLaunchToCompletionMs: 1, rawLaunchToCompletionMs: Array(20).fill(1) };
const report = {
  schema: "native-pwsh-command-benchmark-v1", failedCases: 0,
  nativeExecutable: "F:\\private-user\\build\\native-pwsh.exe",
  pwshExecutable: "C:\\private-user\\pwsh.exe",
  oracleIdentity: { Home: "C:\\private-user", Version: "7.7.1" },
  ComputerName: "private-host",
  cases: [{ id: "synthetic", expectedEngineRoute: "native", status: "passed", source: "'ready'",
    engine: measurement, pwsh: measurement }]
};
const input = { Path: "F:\\private-user\\build\\native-pwsh.exe", SHA256: hash };
const identity = {
  Commit: revision, ComputerName: "private-host", OS: "Windows fixture",
  LogicalProcessors: 8, InputsUnchanged: true, Before: [input], After: [input]
};
test("portable evidence preserves exact measurements/hash identity but omits local paths and host identifiers", () => {
  const actual = portable(report, identity);
  assert.equal(actual.nativeExecutable, "native-pwsh.exe");
  assert.equal(actual.provenance.revision, revision);
  assert.equal(actual.provenance.host.os, "Windows fixture");
  assert.equal(actual.provenance.host.logicalProcessors, 8);
  assert.deepEqual(actual.provenance.inputHashes, [{ file: "native-pwsh.exe", sha256: hash }]);
  assert.equal(actual.cases, report.cases);
  assert.equal(actual.oracleIdentity.Home, undefined);
  assert(!JSON.stringify(actual).includes("private-user"));
  assert(!JSON.stringify(actual).includes("private-host"));
  assert.equal(report.oracleIdentity.Home, "C:\\private-user");
});
test("changed or missing hashes cannot be exported as a fixed-build run", () => {
  assert.throws(() => portable(report, { ...identity, InputsUnchanged: false }));
  assert.throws(() => portable(report, { ...identity, After: [] }));
  assert.throws(() => portable(report, { ...identity, After: [{ ...input, SHA256: "c".repeat(64) }] }));
  assert.throws(() => portable(report, { ...identity, Before: [{ Path: input.Path, SHA256: "invalid" }] }));
});
test("cannot export incomplete raw samples under a larger sample-count label", () => {
  const invalid = { ...report, cases: [{ ...report.cases[0], engine: { ...measurement, rawLaunchToCompletionMs: [1] } }] };
  assert.throws(() => portable(invalid, identity));
});
test("oracle publication allowlists version metadata instead of forwarding arbitrary identity fields", () => {
  const input = { ...report, oracleIdentity: { ...report.oracleIdentity, UserName: "fixture-account",
    HostName: "fixture-device", Extra: { value: "private metadata" }, Framework: ".NET 11.0.1", Culture: "en-US" } };
  assert.deepEqual(portable(input, identity).oracleIdentity,
    { Version: "7.7.1", Framework: ".NET 11.0.1", Culture: "en-US" });
  assert.throws(() => portable({ ...report, oracleIdentity: { Version: { nested: "private metadata" } } }, identity),
    /Publication refused/);
});
test("nested retained paths, credentials and captured identity data fail without echoing private values", () => {
  const changes = [
    { source: "Get-Content 'C:\\Users\\fixture-account\\private.txt'" },
    { source: "Get-Content '\\\\fixture-server\\fixture-share\\private.txt'" },
    { source: "Get-Content '/home/fixture-account/private.txt'" },
    { source: "ghp_" + "x".repeat(36) },
    { source: "-----BEGIN PRIVATE KEY-----" },
    { engine: { ...measurement, stdoutHex: "66697874757265" } },
    { engine: { ...measurement, diagnostics: { sessionId: "fixture-session" } } },
    { engine: { ...measurement, diagnostics: { session_id: "fixture-session" } } },
  ];
  for (const change of changes) {
    const input = { ...report, cases: [{ ...report.cases[0], ...change }] };
    assert.throws(() => portable(input, identity), error =>
      /Publication refused/.test(error.message) && !/fixture|ghp_/.test(error.message));
    assert.throws(() => bundledViewer({ ...portable(report, identity), cases: input.cases }), /Publication refused/);
  }
  assert.throws(() => portable(report, { ...identity, HostContention: "Logs: F:\\private-workspace\\run.log" }),
    /Publication refused/);
});
test("public HTTP source URLs are not misclassified as Windows drive paths", () => {
  const input={...report,cases:[{...report.cases[0],source:"'https://example.com/public'; 'http://example.com/public'"}]};
  assert.equal(portable(input,identity).cases[0].source,input.cases[0].source);
});
test("self-contained viewer embeds data without allowing a source string to close its script", () => {
  const input = { ...report, cases: [{ ...report.cases[0], source: "</script><img src=x onerror=alert(1)>" }] };
  const html = bundledViewer(portable(input, identity));
  const raw = html.match(/<script type="application\/json" id="benchmark-report">([\s\S]*?)<\/script>/)[1];
  assert(!raw.includes("<"));
  assert.equal(JSON.parse(raw).cases[0].source, input.cases[0].source);
  assert(html.includes('const bundled = $("benchmark-report")'));
});
test("PowerShell dollar expressions are embedded literally rather than expanded as replacement patterns", () => {
  const source = "$` $' $& $$ $1 $Matches['Service']; $Matches[1]";
  const input = { ...report, cases: [{ ...report.cases[0], source }] };
  const html = bundledViewer(portable(input, identity));
  assert.equal((html.match(/<body>/g) || []).length, 1);
  assert.equal((html.match(/id="benchmark-report"/g) || []).length, 1);
  const raw = html.match(/<script type="application\/json" id="benchmark-report">([\s\S]*?)<\/script>/)[1];
  assert.deepEqual(JSON.parse(raw), portable(input, identity));
});
