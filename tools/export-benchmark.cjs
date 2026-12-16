// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const fs = require("node:fs");
const { basename, win32, join } = require("node:path");
const { summarize } = require("./benchmark-summary.cjs");

function validatePublication(value) {
  const privateKey = /^(?:user(?:name|id)?|account(?:name|id)?|computername|hostname|sessionid|workspace|token|secret|password|credentials?|stdout(?:hex)?|stderr(?:hex)?)$/i;
  const privateText = /(?:^|[^a-z0-9+.-])[a-z]:[\\/]|(?:^|[\s"'])\\\\[^\\\s]+\\[^\\\s]+|(?:^|[\s"'])\/(?:Users|home|tmp|private|var)\/|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]+|-----BEGIN [A-Z ]*PRIVATE KEY-----/i;
  function visit(item) {
    if (typeof item === "string" && privateText.test(item))
      throw new Error("Publication refused: retained text contains a private path or credential candidate.");
    if (Array.isArray(item)) item.forEach(visit);
    else if (item && typeof item === "object") {
      for (const [key, child] of Object.entries(item)) {
        if (privateKey.test(key.replace(/[-_\s]/g, "")))
          throw new Error("Publication refused: retained metadata contains an account, device, session, credential or captured-output field.");
        visit(key);
        visit(child);
      }
    }
  }
  visit(value);
}

function portable(report, identity) {
  // Validate complete paired evidence before preparing anything for publication.
  summarize(JSON.stringify(report), identity);
  const executableName = value => typeof value === "string" ? win32.basename(value) : null;
  const oracle = {};
  const version = "\\d+(?:\\.\\d+){1,3}(?:[-+][0-9A-Za-z.-]+)?";
  const oracleFormats = {
    Version: new RegExp(`^${version}$`),
    Framework: new RegExp(`^\\.NET(?: (?:Core|Framework))? ${version}$`),
    Culture: /^(?:[A-Za-z]{2,3}(?:-[A-Za-z0-9]{2,8})*)?$/
  };
  for (const [key, format] of Object.entries(oracleFormats)) {
    if (!Object.hasOwn(report.oracleIdentity || {}, key)) continue;
    const value = report.oracleIdentity[key];
    if (typeof value !== "string" || value.length > 128 || !format.test(value))
      throw new Error("Publication refused: oracle metadata must contain only version and culture identifiers.");
    oracle[key] = value;
  }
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
  validatePublication(copy);
  return copy;
}

function bundledViewer(report) {
  validatePublication(report);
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
module.exports = { portable, bundledViewer, validatePublication };
