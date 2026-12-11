// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const os = require("node:os");
const vm = require("node:vm");
const crypto = require("node:crypto");

function fixture(dirty = false, missingNotice = false) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "native-pwsh-package-test-"));
  const repo = path.join(root, "source");
  fs.mkdirSync(repo);
  for (const directory of ["target", "target/release", "test-support", "tools", "dependency"])
    fs.mkdirSync(path.join(repo, directory));
  for (const [file, text] of [
    ["Cargo.toml", 'version = "0.1.0"\n'], ["target/release/native-pwsh.exe", "fixture binary"],
    ["README.md", "fixture readme"], ["LICENSE.txt", "fixture project license"], ["Cargo.lock", "fixture lock"],
    ["test-support/coverage.json", "{}"], ["tools/benchmark-viewer.html", "<html></html>"],
    ["dependency/Cargo.toml", ""]
  ]) fs.writeFileSync(path.join(repo, file), text);
  if (!missingNotice) fs.writeFileSync(path.join(repo, "dependency", "LICENSE-MIT"), "preserve dependency notice");
  const source = fs.readFileSync(path.join(__dirname, "package-release.cjs"), "utf8");
  const module = { exports: {} };
  const invoke = (exe, args) => {
    let stdout = "";
    if (exe === "git" && args[0] === "status") stdout = dirty ? " M source.rs" : "";
    else if (exe === "git") stdout = "a".repeat(40);
    else if (exe === "cargo" && args[0] === "metadata")
      stdout = JSON.stringify({ packages: [{ name: "fixture-dependency", version: "1.2.3",
        source: "registry+fixture", license: "MIT", manifest_path: path.join(repo, "dependency", "Cargo.toml") }] });
    else if (args[0] === "--version") stdout = `${exe} fixture`;
    else if (exe !== "cargo" || args[0] !== "build") throw new Error("Unexpected command");
    return { status: 0, stdout, stderr: "" };
  };
  vm.runInNewContext(source, {
    module, exports: module.exports,
    require: name => name === "node:child_process" ? { spawnSync: invoke } : require(name),
    process: { platform: "win32", arch: "x64" }
  });
  return { root, repo, packageRelease: module.exports.packageRelease,
    cleanup: () => fs.rmSync(root, { recursive: true, force: true }) };
}
test("local package preserves exact binary/license data and records committed identity", () => {
  const f = fixture();
  try {
    const destination = path.join(f.root, "package");
    const metadata = f.packageRelease(f.repo, destination);
    assert.equal(metadata.revision, "a".repeat(40));
    assert.equal(metadata.sha256, crypto.createHash("sha256").update("fixture binary").digest("hex"));
    assert.match(metadata.signing, /Unsigned/);
    assert.equal(fs.readFileSync(path.join(destination, "third-party", "fixture-dependency-1.2.3", "LICENSE-MIT"), "utf8"),
      "preserve dependency notice");
    const notices = fs.readFileSync(path.join(destination, "third-party-notices.json"), "utf8");
    assert(!notices.includes(f.root));
    assert.equal(JSON.parse(notices)[0].license, "MIT");
    assert.throws(() => f.packageRelease(f.repo, destination), /not be overwritten/);
  } finally { f.cleanup(); }
});
test("dirty trees and dependencies without required notices cannot produce a successful package", () => {
  for (const [dirty, missingNotice] of [[true, false], [false, true]]) {
    const f = fixture(dirty, missingNotice);
    try {
      const destination = path.join(f.root, "package");
      assert.throws(() => f.packageRelease(f.repo, destination), dirty ? /clean committed/ : /no bundled license/);
      assert(!fs.existsSync(destination));
    } finally { f.cleanup(); }
  }
});
