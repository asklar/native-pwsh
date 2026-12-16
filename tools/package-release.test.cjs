// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const os = require("node:os");
const vm = require("node:vm");
const crypto = require("node:crypto");

function fixture(dirty = false, missingNotice = false, dependency = {}, externalTarget = false, architecture = "x64") {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "native-pwsh-package-test-"));
  const repo = path.join(root, "source");
  fs.mkdirSync(repo);
  for (const directory of ["target", "target/release", "test-support", "tools", "dependency", "benchmarks"])
    fs.mkdirSync(path.join(repo, directory));
  for (const [file, text] of [
    ["Cargo.toml", 'version = "0.1.0"\n'], ["target/release/native-pwsh.exe", "fixture binary"],
    ["target/release/native_pwsh_repl.dll", "fixture editor"],
    ["README.md", "fixture readme"], ["LICENSE.txt", "fixture project license"], ["Cargo.lock", "fixture lock"],
    ["test-support/coverage.json", "{}"], ["tools/benchmark-viewer.html", "<html></html>"],
    ["benchmarks/launch-comparison.svg", "<svg></svg>"],
    ["dependency/Cargo.toml", ""]
  ]) fs.writeFileSync(path.join(repo, file), text);
  const target = externalTarget ? path.join(root, "alternate-target") : path.join(repo, "target");
  if (externalTarget) {
    fs.mkdirSync(path.join(target, "release"), { recursive: true });
    fs.writeFileSync(path.join(target, "release", "native-pwsh.exe"), "selected target binary");
    fs.writeFileSync(path.join(target, "release", "native_pwsh_repl.dll"), "selected target editor");
  }
  if (!missingNotice) fs.writeFileSync(path.join(repo, "dependency", "LICENSE-MIT"), "preserve dependency notice");
  const source = fs.readFileSync(path.join(__dirname, "package-release.cjs"), "utf8");
  const module = { exports: {} };
  const invoke = (exe, args) => {
    let stdout = "";
    if (exe === "git" && args[0] === "status") stdout = dirty ? " M source.rs" : "";
    else if (exe === "git") stdout = "a".repeat(40);
    else if (exe === "cargo" && args[0] === "metadata")
      stdout = JSON.stringify({ target_directory: target, packages: [{ name: "fixture-dependency", version: "1.2.3",
        source: "registry+fixture", license: "MIT", manifest_path: path.join(repo, "dependency", "Cargo.toml"), ...dependency }] });
    else if (args[0] === "--version") stdout = `${exe} fixture`;
    else if (exe !== "cargo" || args[0] !== "build") throw new Error("Unexpected command");
    return { status: 0, stdout, stderr: "" };
  };
  vm.runInNewContext(source, {
    module, exports: module.exports,
    require: name => name === "node:child_process" ? { spawnSync: invoke } : require(name),
    process: { platform: "win32", arch: architecture }
  });
  return { root, repo, packageRelease: module.exports.packageRelease,
    cleanup: () => fs.rmSync(root, { recursive: true, force: true }) };
}
test("package uses Cargo's actual target directory instead of a stale checkout binary", () => {
  const f = fixture(false, false, {}, true);
  try {
    const destination = path.join(f.root, "package");
    const metadata = f.packageRelease(f.repo, destination);
    assert.equal(fs.readFileSync(path.join(destination, "native-pwsh.exe"), "utf8"), "selected target binary");
    assert.equal(metadata.sha256, crypto.createHash("sha256").update("selected target binary").digest("hex"));
    assert.equal(fs.readFileSync(path.join(destination, "native_pwsh_repl.dll"), "utf8"), "selected target editor");
    assert.equal(metadata.interactiveComponent.sha256, crypto.createHash("sha256").update("selected target editor").digest("hex"));
    assert.equal(metadata.interactiveComponent.interface, "native_pwsh_editor_v2");
    assert.match(metadata.interactiveComponent.ownership, /execution and session state stay in the executable/);
  } finally { f.cleanup(); }
});
test("incomplete command/editor bundles cannot produce a successful package", () => {
  const f = fixture();
  try {
    fs.unlinkSync(path.join(f.repo, "target", "release", "native_pwsh_repl.dll"));
    const destination = path.join(f.root, "package");
    assert.throws(() => f.packageRelease(f.repo, destination), /native_pwsh_repl\.dll/);
    assert(!fs.existsSync(destination));
  } finally { f.cleanup(); }
});
test("native ARM64 packages record their actual architecture", () => {
  const f = fixture(false, false, {}, false, "arm64");
  try {
    const metadata = f.packageRelease(f.repo, path.join(f.root, "package"));
    assert.equal(metadata.architecture, "arm64");
  } finally { f.cleanup(); }
});
test("local package preserves exact binary/license data and records committed identity", () => {
  const f = fixture();
  try {
    const destination = path.join(f.root, "package");
    const metadata = f.packageRelease(f.repo, destination);
    assert.equal(metadata.revision, "a".repeat(40));
    assert.equal(metadata.sha256, crypto.createHash("sha256").update("fixture binary").digest("hex"));
    assert.match(metadata.signing, /Unsigned/);
    assert.equal(fs.readFileSync(path.join(destination, "benchmarks", "launch-comparison.svg"), "utf8"), "<svg></svg>");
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

test("missing clipboard archive notice uses only the exact reviewed upstream license", () => {
  const dependency = { name: "clipboard-win", version: "5.5.0", license: "BSL-1.0",
    repository: "https://github.com/DoumanAsh/clipboard-win",
    source: "registry+https://github.com/rust-lang/crates.io-index" };
  for (const changed of [null, "bytes", "version", "license", "repository", "source"]) {
    const current = { ...dependency };
    if (changed && changed !== "bytes") current[changed] = "unreviewed";
    const f = fixture(false, true, current);
    try {
      const directory = path.join(f.repo, "third-party", "clipboard-win-5.5.0");
      fs.mkdirSync(directory, { recursive: true });
      const license = fs.readFileSync(path.join(__dirname, "..", "third-party", "clipboard-win-5.5.0", "LICENSE"));
      fs.writeFileSync(path.join(directory, "LICENSE"), changed === "bytes" ? Buffer.concat([license, Buffer.from("changed")]) : license);
      const destination = path.join(f.root, "package");
      if (changed) {
        assert.throws(() => f.packageRelease(f.repo, destination), /review before packaging/);
        assert(!fs.existsSync(destination));
      } else {
        f.packageRelease(f.repo, destination);
        assert.deepEqual(fs.readFileSync(path.join(destination, "third-party", "clipboard-win-5.5.0", "LICENSE")), license);
        const notice = JSON.parse(fs.readFileSync(path.join(destination, "third-party-notices.json")))[0];
        assert.match(notice.noticeSource, /a71229f8eab05000491982a0e6b4b3e66b3e0c6c\/LICENSE$/);
        assert.equal(notice.noticeSHA256, crypto.createHash("sha256").update(license).digest("hex"));
      }
    } finally { f.cleanup(); }
  }
});
