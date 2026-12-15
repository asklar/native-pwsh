// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const fs = require("node:fs");
const { basename, win32, join } = require("node:path");
const { summarize } = require("./benchmark-summary.cjs");

function portable(report, identity) {
  // Validate complete paired evidence before preparing anything for publication.
  summarize(JSON.stringify(report), identity);
  const executableName = value => typeof value === "string" ? win32.basename(value) : null;
  const { Home, ...oracle } = report.oracleIdentity || {};
  const after = Array.isArray(identity.After) ? identity.After : [];
  const before = Array.isArray(identity.Before) ? identity.Before : [];
  if (identity.InputsUnchanged !== true || before.length === 0 || before.length !== after.length ||
      before.some((entry, index) => entry.Path !== after[index].Path || entry.SHA256 !== after[index].SHA256))
    throw new Error("Stable before/after input hashes are required for portable published evidence.");
  for (const entry of before) {
    if (typeof entry.Path !== "string" || !/^[a-f0-9]{64}$/i.test(entry.SHA256))
      throw new Error("Invalid recorded input hash.");
  }
  const hashes = before.map(entry => ({ file: executableName(entry.Path), sha256: entry.SHA256 }));
  for (const row of report.cases) {
    for (const backend of ["engine", "pwsh"]) {
      const point = row[backend];
      if (!Array.isArray(point?.rawLaunchToCompletionMs) ||
          point.rawLaunchToCompletionMs.length !== point.samples ||
          point.rawLaunchToCompletionMs.some(value => typeof value !== "number" || !Number.isFinite(value) || value < 0))
        throw new Error("Complete finite raw sample arrays are required for published evidence.");
    }
  }
  const metadata = {};
  for (const key of ["schema", "runId", "os", "architecture", "moduleCache", "moduleCacheSeedBytes", "requestedIterationsPerBackend", "timing",
    "timedLaunchPolicy", "timingComponents", "excludedWork", "fixturePolicy", "filesystemObservation", "cacheRegime",
    "childEnvironmentOverrides", "order", "percentiles", "firstByteTiming", "firstByteTimingReason",
    "cases", "failedCases"]) {
    if (Object.hasOwn(report, key)) metadata[key] = report[key];
  }
  const copy = {
    ...metadata,
    nativeExecutable: executableName(report.nativeExecutable),
    pwshExecutable: executableName(report.pwshExecutable),
    oracleIdentity: oracle,
    provenance: {
      revision: identity.Commit || identity.BuildCommit || null,
      startedUtc: identity.StartedUtc || null,
      completedUtc: identity.CompletedUtc || null,
      rust: identity.Rust || null,
      host: {
        os: identity.OS || null,
        architecture: identity.Architecture || report.architecture || null,
        logicalProcessors: identity.LogicalProcessors || null,
        powerPolicy: identity.PowerPolicy || null
      },
      inputsUnchanged: true,
      inputHashes: hashes,
      hostLoad: identity.HostContention || identity.Qualification ||
        "Not recorded; do not assume an idle or controlled host.",
      privacy: "Known executable/PSHOME/input paths and host account/device fields are omitted. Review free-text sources/metadata before publication; only fixed synthetic catalog commands belong here."
    }
  };
  // Preserve explicit comparison conditions, raw samples and sources. Do not
  // normalize commands or output observations to conceal compatibility differences.
  return copy;
}

function bundledViewer(report) {
  const template = fs.readFileSync(join(__dirname, "benchmark-viewer.html"), "utf8");
  const data = JSON.stringify(report).replace(/</g, "\\u003c");
  return template.replace("<body>", () => `<body>\n<script type="application/json" id="benchmark-report">${data}</script>`);
}

if (require.main === module) {
  try {
    const [reportPath, identityPath, outputPath, ...extra] = process.argv.slice(2);
    if (!reportPath || !identityPath || !outputPath || extra.length)
      throw new Error("Usage: node tools\\export-benchmark.cjs report.json identity.json new-output.json|html");
    const read = path => JSON.parse(fs.readFileSync(path, "utf8").replace(/^\uFEFF/, ""));
    const output = portable(read(reportPath), read(identityPath));
    const text = outputPath.toLowerCase().endsWith(".html") ? bundledViewer(output) : JSON.stringify(output, null, 2) + "\n";
    fs.writeFileSync(outputPath, text, { encoding: "utf8", flag: "wx" });
    console.log(`Created ${basename(outputPath)}; existing evidence is never overwritten.`);
  } catch (error) { console.error(error.message); process.exitCode = 1; }
}
module.exports = { portable, bundledViewer };
