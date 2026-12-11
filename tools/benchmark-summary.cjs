// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

function summarize(reportText, identity = {}) {
  const html = fs.readFileSync(path.join(__dirname, "benchmark-viewer.html"), "utf8");
  const source = html.match(/<script id="benchmark-core">([\s\S]*?)<\/script>/)[1];
  const context = { module: { exports: {} } };
  vm.runInNewContext(source, context);
  const { report, partial } = context.module.exports.parse(reportText);
  if (partial) throw new Error("An incomplete run cannot replace the README benchmark.");
  if (!report.cases.length || report.failedCases !== 0 || report.cases.some(row => row.status !== "passed"))
    throw new Error("Only a nonempty, fully passing report can replace the README benchmark.");
  const groups = context.module.exports.aggregate(report.cases, "total");
  if (groups.some(group => group.excluded !== 0)) throw new Error("Missing paired measurements.");
  const format = number => number.toLocaleString("en-US", { minimumFractionDigits: 1, maximumFractionDigits: 1 });
  const samples = values => values.length === 1 ? String(values[0]) : values.join(", ") + " (unequal)";
  const revision = identity.Commit || identity.BuildCommit || "Not recorded";
  if (revision !== "Not recorded" && !/^[a-f0-9]{40,64}$/i.test(revision)) throw new Error("Invalid recorded revision.");
  const lines = [
    `Engine revision: \`${revision}\`. Oracle: pwsh ${report.oracleIdentity?.Version || "not recorded"}, ` +
      `${report.os || "unknown OS"}/${report.architecture || "unknown architecture"}.`,
    "",
    "| Route | Cases | Samples/case engine / pwsh | native-pwsh | Direct pwsh |",
    "|---|---:|---|---:|---:|",
    ...groups.map(group => `| ${group.route === "native" ? "Native" : "Fallback"} | ${group.cases} | ` +
      `${samples(group.engineSamples)} / ${samples(group.pwshSamples)} | ${format(group.engine)} ms | ${format(group.pwsh)} ms |`),
    "",
    "Values are equal-case arithmetic means of paired case medians, including harness overhead. " +
      "They are not pooled samples, pure startup time, observed agent-workload weights, or an overall p95.",
    `All ${report.cases.length} synthetic cases passed exact differential checks. ` +
      "One-sample runs are correctness smoke evidence, not latency-distribution qualification.",
    "",
    `Timing: ${report.timedLaunchPolicy || report.timing || "not recorded"}`,
    `Cache regime: ${report.cacheRegime || "not recorded"}`,
    `Module analysis cache: ${report.moduleCache || "not recorded"}`,
    `Host-load qualification: ${identity.HostContention || identity.Qualification || "Not recorded; do not assume an idle or controlled host."}`,
    ""
  ];
  return lines.join("\n");
}

if (require.main === module) {
  try {
    const [report, identity, ...extra] = process.argv.slice(2);
    if (!report || extra.length) throw new Error("Usage: node tools\\benchmark-summary.cjs report.json [identity.json]");
    process.stdout.write(summarize(fs.readFileSync(report, "utf8"),
      identity ? JSON.parse(fs.readFileSync(identity, "utf8").replace(/^\uFEFF/, "")) : {}));
  } catch (error) { console.error(error.message); process.exitCode = 1; }
}
module.exports = { summarize };
