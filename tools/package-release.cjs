// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");
const { spawnSync } = require("node:child_process");
const { Buffer } = require("node:buffer");

const PACKAGE_FILES = Object.freeze(["LICENSE.txt", "README.md", "build-identity.json", "native-pwsh.exe", "native_pwsh_repl.dll"]);
const digest = bytes => crypto.createHash("sha256").update(bytes).digest("hex");

const reviewedNotices = {
  "clipboard-win@5.5.0": {
    license: "BSL-1.0",
    repository: "https://github.com/DoumanAsh/clipboard-win",
    source: "https://raw.githubusercontent.com/DoumanAsh/clipboard-win/a71229f8eab05000491982a0e6b4b3e66b3e0c6c/LICENSE",
    sha256: "c9bff75738922193e67fa726fa225535870d2aa1059f91452c411736284ad566"
  }
};

function packageRelease(root, destination) {
  const command = (exe, args) => {
    const result = spawnSync(exe, args, { cwd: root, encoding: "utf8", maxBuffer: 8 * 1024 * 1024 });
    if (result.error) throw result.error;
    if (result.status !== 0) throw new Error(`${exe} ${args.join(" ")} failed:\n${result.stderr}`);
    return result.stdout.trim();
  };
  if (process.platform !== "win32") throw new Error("The current qualified release package is Windows-only.");
  if (!["x64", "arm64"].includes(process.arch)) throw new Error("Windows release architecture must be x64 or arm64.");
  if (fs.existsSync(destination)) throw new Error("Package destination already exists; it will not be overwritten.");
  if (command("git", ["status", "--porcelain"])) throw new Error("Release packaging requires a clean committed source tree.");
  const revision = command("git", ["rev-parse", "HEAD"]);
  const version = fs.readFileSync(path.join(root, "Cargo.toml"), "utf8").match(/^version\s*=\s*"([^"]+)"/m)?.[1];
  if (!version) throw new Error("Missing package version.");
  // Qualification is deliberately separate; this command must not manufacture a
  // passing test result or publish an unsigned local build as an official release.
  command("cargo", ["build", "--release", "--locked"]);
  const cargoMetadata = JSON.parse(command("cargo", ["metadata", "--format-version", "1", "--locked"]));
  const exe = path.join(cargoMetadata.target_directory, "release", "native-pwsh.exe");
  const sha256 = crypto.createHash("sha256").update(fs.readFileSync(exe)).digest("hex");
  const editor = path.join(cargoMetadata.target_directory, "release", "native_pwsh_repl.dll");
  const editorSHA256 = crypto.createHash("sha256").update(fs.readFileSync(editor)).digest("hex");
  const dependencies = cargoMetadata.packages
    .filter(package => package.source)
    .map(package => {
      let directory = path.dirname(package.manifest_path);
      let files = fs.readdirSync(directory, { withFileTypes: true })
        .filter(entry => entry.isFile() && /^(LICENSE|COPYING|NOTICE)([-._]|$)/i.test(entry.name))
        .map(entry => entry.name);
      let noticeSource;
      if (!files.length) {
        const reviewed = reviewedNotices[`${package.name}@${package.version}`];
        if (!reviewed || package.license !== reviewed.license || package.repository !== reviewed.repository
          || package.source !== "registry+https://github.com/rust-lang/crates.io-index")
          throw new Error(`Dependency ${package.name} has no bundled license/notice file; review before packaging.`);
        directory = path.join(root, "third-party", `${package.name}-${package.version}`);
        const license = fs.readFileSync(path.join(directory, "LICENSE"));
        if (crypto.createHash("sha256").update(license).digest("hex") !== reviewed.sha256)
          throw new Error(`Reviewed license for ${package.name} changed; review before packaging.`);
        files = ["LICENSE"];
        noticeSource = { noticeSource: reviewed.source, noticeSHA256: reviewed.sha256 };
      }
      return { name: package.name, version: package.version, license: package.license, directory, files, ...noticeSource };
    });
  const metadata = {
    version, revision,
    platform: process.platform, architecture: process.arch,
    rust: command("rustc", ["--version"]), cargo: command("cargo", ["--version"]),
    executable: "native-pwsh.exe", sha256,
    interactiveComponent: { file: "native_pwsh_repl.dll", sha256: editorSHA256,
      interface: "native_pwsh_editor_v2", ownership: "Editor only; execution and session state stay in the executable",
      loading: "Interactive-only; not loaded by command invocations" },
    signing: "Unsigned local development artifact; not a signed production distribution.",
    qualification: "Packaging does not run tests. Use the recorded conformance and benchmark evidence for this exact revision."
  };
  return writePackage(destination, metadata, exe, editor, fs.readFileSync(path.join(root, "LICENSE.txt")), dependencies);
}

function writePackage(destination, identity, exe, editor, projectLicense, dependencies) {
  const { version, revision, architecture } = identity;
  const licenseParts = [projectLicense];
  let licenseOffset = projectLicense.length;
  const append = bytes => { licenseParts.push(bytes); licenseOffset += bytes.length; };
  const licenses = { file: "LICENSE.txt",
    project: { offset: 0, bytes: projectLicense.length, sha256: digest(projectLicense) },
    dependencies: [] };
  for (const dependency of dependencies) {
    const record = { name: dependency.name, version: dependency.version, license: dependency.license, notices: [],
      ...(dependency.noticeSource ? { noticeSource: dependency.noticeSource } : {}) };
    append(Buffer.from(`\n\n==== ${dependency.name} ${dependency.version} (${dependency.license || "see notices"}) ====\n`));
    for (const file of dependency.files) {
      append(Buffer.from(`\n--- ${file} ---\n`));
      const notice = fs.readFileSync(path.join(dependency.directory, file));
      record.notices.push({ name: file, offset: licenseOffset, bytes: notice.length, sha256: digest(notice) });
      append(notice);
    }
    licenses.dependencies.push(record);
  }
  const bundledLicense = Buffer.concat(licenseParts);
  licenses.sha256 = digest(bundledLicense);
  const readme = `# native-pwsh ${version} for Windows ${architecture}

Unsigned experimental native PowerShell-compatible subset.

## Run

Open a terminal in this directory:

\`\`\`powershell
.\\native-pwsh.exe -Version
.\\native-pwsh.exe
.\\native-pwsh.exe -NoProfile -NonInteractive -Command "'ready'"
\`\`\`

With no command, terminal input starts the native-only REPL. Keep
\`native_pwsh_repl.dll\` beside the EXE for interactive use. Type \`exit\` to leave;
Ctrl+C cancels the current input or command.

Command mode requires explicit \`-NoProfile\` for native execution. Unsupported
commands delegate to an installed real \`pwsh\`; use \`--mode native-only\` before
\`-Command\` to reject unsupported commands instead. The native path requires
no .NET runtime. Version output uses standalone \`-Version\` or \`--version\`.

## Package

- \`native-pwsh.exe\`: engine and command entrypoint.
- \`native_pwsh_repl.dll\`: interactive-only editor; not loaded by command mode.
- \`README.md\`: this guide.
- \`LICENSE.txt\`: project license and complete dependency license/notice text.
- \`build-identity.json\`: source revision, compiler, component hashes and
  integrity records for each embedded license/notice.

Source revision: \`${revision}\`. Binaries are unsigned, not a signed production distribution.
Full documentation and benchmark evidence: https://github.com/asklar/native-pwsh#readme
`;
  const metadata = {
    ...identity, schema: "native-pwsh-local-package-v2",
    notices: ["LICENSE.txt"], licenses
  };
  // Exclusive mkdir gives this invocation cleanup ownership, even if a later copy fails.
  fs.mkdirSync(destination);
  try {
    for (const [source, target] of [[exe, "native-pwsh.exe"], [editor, "native_pwsh_repl.dll"]])
      fs.copyFileSync(source, path.join(destination, target), fs.constants.COPYFILE_EXCL);
    fs.writeFileSync(path.join(destination, "README.md"), readme, { flag: "wx" });
    fs.writeFileSync(path.join(destination, "LICENSE.txt"), bundledLicense, { flag: "wx" });
    fs.writeFileSync(path.join(destination, "build-identity.json"), JSON.stringify(metadata, null, 2) + "\n", { flag: "wx" });
    return metadata;
  } catch (error) {
    // Keep an incomplete owned directory visible for diagnosis, never report success.
    throw new Error(`Incomplete package at ${destination}: ${error.message}`);
  }
}

if (require.main === module) {
  try {
    const [destination, ...extra] = process.argv.slice(2);
    if (!destination || extra.length) throw new Error("Usage: node tools\\package-release.cjs <new-output-directory>");
    const absolute = path.resolve(destination), root = path.resolve(__dirname, "..");
    const relative = path.relative(root, absolute);
    if (!relative.startsWith(".." + path.sep) && relative !== ".." && !path.isAbsolute(relative))
      throw new Error("Place local release artifacts outside the source checkout.");
    const metadata = packageRelease(root, absolute);
    console.log(JSON.stringify({ destination: absolute, ...metadata }, null, 2));
  } catch (error) { console.error(error.message); process.exitCode = 1; }
}
module.exports = { packageRelease, writePackage, PACKAGE_FILES };
