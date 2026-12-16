// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const os = require("node:os");
const vm = require("node:vm");
const crypto = require("node:crypto");
const { selectedDependencies } = require("./package-release.cjs");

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
  const triple = `${architecture === "x64" ? "x86_64" : "aarch64"}-pc-windows-msvc`;
  fs.mkdirSync(path.join(target, triple, "release"), { recursive: true });
  for (const file of ["native-pwsh.exe", "native_pwsh_repl.dll"])
    fs.copyFileSync(path.join(target, "release", file), path.join(target, triple, "release", file));
  if (!missingNotice) fs.writeFileSync(path.join(repo, "dependency", "LICENSE-MIT"), "preserve dependency notice");
  const source = fs.readFileSync(path.join(__dirname, "package-release.cjs"), "utf8");
  const module = { exports: {} };
  const cargoMetadata = {
    target_directory: target,
    workspace_members: ["engine", "editor"],
    packages: [
      { id: "engine", name: "native-pwsh", version: "0.1.0", source: null },
      { id: "editor", name: "native-pwsh-repl", version: "0.1.0", source: null },
      { id: "dependency", name: "fixture-dependency", version: "1.2.3",
        source: "registry+fixture", license: "MIT", manifest_path: path.join(repo, "dependency", "Cargo.toml"), ...dependency }
    ],
    resolve: { nodes: [
      { id: "engine", deps: [{ pkg: "dependency", dep_kinds: [{ kind: null, target: null }] }] },
      { id: "editor", deps: [] },
      { id: "dependency", deps: [] }
    ] }
  };
  const commands = [];
  const invoke = (exe, args) => {
    commands.push({ exe, args });
    let stdout = "";
    if (exe === "git" && args[0] === "status") stdout = dirty ? " M source.rs" : "";
    else if (exe === "git") stdout = "a".repeat(40);
    else if (exe === "cargo" && args[0] === "metadata")
      stdout = JSON.stringify(cargoMetadata);
    else if (args[0] === "--version") stdout = `${exe} fixture`;
    else if (exe !== "cargo" || args[0] !== "build") throw new Error("Unexpected command");
    return { status: 0, stdout, stderr: "" };
  };
  vm.runInNewContext(source, {
    module, exports: module.exports,
    require: name => name === "node:child_process" ? { spawnSync: invoke } : require(name),
    process: { platform: "win32", arch: architecture }
  });
  return { root, repo, target, triple, commands, cargoMetadata,
    packageRelease: module.exports.packageRelease, writePackage: module.exports.writePackage,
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
    assert.equal(metadata.interactiveComponent.interface, "native_pwsh_editor_v3");
    assert.match(metadata.interactiveComponent.ownership, /execution and session state stay in the executable/);
  } finally { f.cleanup(); }
});
test("incomplete command/editor bundles cannot produce a successful package", () => {
  const f = fixture();
  try {
    fs.unlinkSync(path.join(f.target, f.triple, "release", "native_pwsh_repl.dll"));
    const destination = path.join(f.root, "package");
    assert.throws(() => f.packageRelease(f.repo, destination), /native_pwsh_repl\.dll/);
    assert(!fs.existsSync(destination));
  } finally { f.cleanup(); }
});
test("x64 and ARM64 build outputs and notice metadata select the same explicit Windows target", () => {
  for (const architecture of ["x64", "arm64"]) {
    const f = fixture(false, false, {}, false, architecture);
    try {
      fs.writeFileSync(path.join(f.target, "release", "native-pwsh.exe"), "stale untargeted binary");
      const metadata = f.packageRelease(f.repo, path.join(f.root, "package"));
      assert.equal(metadata.architecture, architecture);
      assert.equal(metadata.target, f.triple);
      assert.equal(metadata.sha256, crypto.createHash("sha256").update("fixture binary").digest("hex"));
      const build = f.commands.find(command => command.exe === "cargo" && command.args[0] === "build").args;
      const graph = f.commands.find(command => command.exe === "cargo" && command.args[0] === "metadata").args;
      assert.equal(build[build.indexOf("--target") + 1], f.triple);
      assert.equal(graph[graph.indexOf("--filter-platform") + 1], f.triple);
    } finally { f.cleanup(); }
  }
});
test("package contains exactly five files with every project and dependency notice preserved", () => {
  const f = fixture();
  try {
    const additional = Buffer.from("extra \u00a9 fixture notice\r\n");
    const noticeNames = ["NOTICE", "NOTICES.md", "COPYRIGHT", "UNLICENSE"];
    for (const name of noticeNames) fs.writeFileSync(path.join(f.repo, "dependency", name), additional);
    const destination = path.join(f.root, "package");
    const metadata = f.packageRelease(f.repo, destination);
    assert.equal(metadata.revision, "a".repeat(40));
    assert.equal(metadata.sha256, crypto.createHash("sha256").update("fixture binary").digest("hex"));
    assert.match(metadata.signing, /Unsigned/);
    assert.deepEqual(fs.readdirSync(destination).sort(), ["LICENSE.txt", "README.md", "build-identity.json", "native-pwsh.exe", "native_pwsh_repl.dll"]);
    const license=fs.readFileSync(path.join(destination,"LICENSE.txt"));
    assert.equal(license.subarray(0,metadata.licenses.project.bytes).toString(),"fixture project license");
    const segments=metadata.licenses.dependencies[0].notices;
    const notice=segments.find(record=>record.name==="LICENSE-MIT");
    assert.equal(license.subarray(notice.offset,notice.offset+notice.bytes).toString(),"preserve dependency notice");
    for (const name of noticeNames) {
      const extra=segments.find(record=>record.name===name);
      assert.deepEqual(license.subarray(extra.offset,extra.offset+extra.bytes),additional);
    }
    assert.equal(metadata.licenses.sha256,crypto.createHash("sha256").update(license).digest("hex"));
    assert(!JSON.stringify(metadata).includes(f.root));
    const readme=fs.readFileSync(path.join(destination,"README.md"),"utf8");
    assert.match(readme,/native-pwsh 0\.1\.0/);
    assert.match(readme,/native_pwsh_repl\.dll/);
    assert.doesNotMatch(readme,/benchmarks\/|coverage\.json|Cargo\.lock/);
    assert.throws(() => f.packageRelease(f.repo, destination), /not be overwritten/);
  } finally { f.cleanup(); }
});
test("repackaging preserves supplied binary identity and source revision instead of relabelling a rebuild", () => {
  const f=fixture();
  try {
    const original=f.packageRelease(f.repo,path.join(f.root,"original"));
    original.revision="b".repeat(40);
    original.architecture="arm64";
    original.repackaging={originalArchiveSHA256:"c".repeat(64),packagerRevision:"d".repeat(40)};
    const destination=path.join(f.root,"repacked");
    const actual=f.writePackage(destination,original,
      path.join(f.repo,"target","release","native-pwsh.exe"),
      path.join(f.repo,"target","release","native_pwsh_repl.dll"),
      fs.readFileSync(path.join(f.repo,"LICENSE.txt")),
      [{name:"fixture-dependency",version:"1.2.3",license:"MIT",
        directory:path.join(f.repo,"dependency"),files:["LICENSE-MIT"]}]);
    assert.equal(actual.revision,original.revision);
    assert.equal(actual.sha256,original.sha256);
    assert.equal(actual.interactiveComponent.sha256,original.interactiveComponent.sha256);
    assert.equal(actual.repackaging.packagerRevision,"d".repeat(40));
    assert.match(fs.readFileSync(path.join(destination,"README.md"),"utf8"),/Windows arm64/);
    for (const name of ["native-pwsh.exe","native_pwsh_repl.dll"])
      assert.deepEqual(fs.readFileSync(path.join(destination,name)),fs.readFileSync(path.join(f.root,"original",name)));
  } finally {f.cleanup();}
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

test("reachable vendored editor notices are retained without publishing Cargo paths or package IDs", () => {
  const f = fixture(false, false, { name: "rustyline", version: "19.0.0", source: null });
  try {
    const privateId = `path+file://${f.repo}/third-party/rustyline#19.0.0`;
    f.cargoMetadata.packages[2].id = privateId;
    f.cargoMetadata.resolve.nodes[2].id = privateId;
    f.cargoMetadata.resolve.nodes[0].deps[0].pkg = privateId;
    f.cargoMetadata.resolve.nodes[1].deps.push({ pkg: privateId, dep_kinds: [{ kind: null, target: "cfg(windows)" }] });
    f.cargoMetadata.packages.push({ id: "android", name: "android_system_properties", source: "registry+fixture" });
    f.cargoMetadata.resolve.nodes.push({ id: "android", deps: [] });
    const destination = path.join(f.root, "package");
    const metadata = f.packageRelease(f.repo, destination);
    assert.deepEqual(Array.from(metadata.licenses.dependencies, package => package.name), ["rustyline"]);
    assert.equal(metadata.licenses.dependencies[0].notices[0].name, "LICENSE-MIT");
    const published = fs.readFileSync(path.join(destination, "build-identity.json"), "utf8");
    assert(!published.includes(f.root));
    assert(!published.includes(privateId));
    assert(!published.includes("manifest_path"));
    assert(!published.includes("android_system_properties"));
  } finally { f.cleanup(); }
});

test("selected roots retain normal, build and proc-macro descendants but exclude dev and disconnected target branches", () => {
  const f = fixture();
  try {
    const metadata = f.cargoMetadata;
    const edge = (pkg, kind = null) => ({ pkg, dep_kinds: [{ kind, target: null }] });
    for (const id of ["editor-only", "build-tool", "generated-support", "proc-macro", "proc-support", "dev-only", "android"]) {
      metadata.packages.push({ id, name: id, version: "1.0.0", source: "registry+fixture" });
      metadata.resolve.nodes.push({ id, deps: [] });
    }
    metadata.packages.find(package => package.id === "proc-macro").targets = [{ kind: ["proc-macro"] }];
    metadata.resolve.nodes[0].deps.push(edge("build-tool", "build"), edge("dev-only", "dev"), edge("proc-macro"));
    metadata.resolve.nodes[1].deps.push(edge("editor-only"), edge("dependency"));
    metadata.resolve.nodes.find(node => node.id === "build-tool").deps.push(edge("generated-support"));
    metadata.resolve.nodes.find(node => node.id === "proc-macro").deps.push(edge("proc-support"));
    metadata.resolve.nodes.find(node => node.id === "generated-support").deps.push(edge("build-tool"));
    assert.deepEqual(selectedDependencies(metadata).map(package => package.id).sort(),
      ["build-tool", "dependency", "editor-only", "generated-support", "proc-macro", "proc-support"]);
  } finally { f.cleanup(); }
});

test("malformed or missing selected dependency graphs fail instead of producing an incomplete notice bundle", () => {
  const mutations = [
    metadata => { delete metadata.resolve; },
    metadata => { metadata.workspace_members = ["engine"]; },
    metadata => { metadata.resolve.nodes.pop(); },
    metadata => { metadata.packages.pop(); },
    metadata => { metadata.resolve.nodes.push(metadata.resolve.nodes[0]); },
    metadata => { metadata.packages.push(metadata.packages[0]); },
    metadata => { delete metadata.resolve.nodes[0].deps; },
    metadata => { metadata.resolve.nodes[0].deps[0].dep_kinds = []; },
    metadata => { metadata.resolve.nodes[0].deps[0].dep_kinds[0].kind = "unknown"; },
    metadata => { metadata.resolve.nodes[0].deps[0] = null; }
  ];
  for (const mutate of mutations) {
    const f = fixture();
    try {
      mutate(f.cargoMetadata);
      const destination = path.join(f.root, "package");
      assert.throws(() => f.packageRelease(f.repo, destination), /Cargo dependency graph/);
      assert(!fs.existsSync(destination));
    } finally { f.cleanup(); }
  }
});

test("empty dependency notices cannot produce a successful package", () => {
  const f = fixture();
  try {
    fs.writeFileSync(path.join(f.repo, "dependency", "LICENSE-MIT"), "");
    const destination = path.join(f.root, "package");
    assert.throws(() => f.packageRelease(f.repo, destination), /empty notice/);
    assert(!fs.existsSync(destination));
  } finally { f.cleanup(); }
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
        const bundled=fs.readFileSync(path.join(destination,"LICENSE.txt"));
        const notice = JSON.parse(fs.readFileSync(path.join(destination, "build-identity.json"))).licenses.dependencies[0];
        assert.match(notice.noticeSource, /a71229f8eab05000491982a0e6b4b3e66b3e0c6c\/LICENSE$/);
        const segment=notice.notices[0];
        assert.deepEqual(bundled.subarray(segment.offset,segment.offset+segment.bytes),license);
        assert.equal(segment.sha256, crypto.createHash("sha256").update(license).digest("hex"));
      }
    } finally { f.cleanup(); }
  }
});
