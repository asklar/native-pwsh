// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
const test = require("node:test");
const assert = require("node:assert/strict");
const { writeFileSync, existsSync, mkdtempSync, rmSync } = require("node:fs");
const { join } = require("node:path");
const { tmpdir } = require("node:os");
const { pathToFileURL } = require("node:url");
const { spawnSync } = require("node:child_process");
const { bundledViewer } = require("./export-benchmark.cjs");

const browser = process.env.BENCHMARK_VIEWER_BROWSER ||
  "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe";
test("offline report import, route filters and untrusted text render in a real browser",
  { skip: !existsSync(browser) }, () => {
    const root = mkdtempSync(join(tmpdir(), "native-pwsh-viewer-browser-"));
    try {
      const point = value => ({ samples: 20, medianLaunchToCompletionMs: value, p95LaunchToCompletionMs: value + 1 });
      const row = (id, route, a, b) => ({
        id, feature: "fixture", expectedEngineRoute: route, status: "passed", engine: point(a), pwsh: point(b)
      });
      const report = { schema: "native-pwsh-command-benchmark-v1", cases: [
        row("<img src=x onerror=alert(1)>", "native", 10, 100),
        row("fallback-fixture", "fallback", 120, 100)
      ] };
      const html = bundledViewer(report);
      const script = `
<script>
(async () => {
  try {
    if(document.querySelectorAll("#rows tr").length!==2) throw Error("bundled report did not load");
    const input = document.getElementById("files");
    const transfer = new DataTransfer();
    transfer.items.add(new File([${JSON.stringify(JSON.stringify(report))}], "fixture.json"));
    input.files = transfer.files;
    input.dispatchEvent(new Event("change"));
    for (let i=0; i<100 && document.querySelectorAll("#rows tr").length!==2; i++)
      await new Promise(resolve => setTimeout(resolve, 10));
    if(document.querySelectorAll("#rows tr").length!==2) throw Error("report rows missing");
    if(document.querySelectorAll("#summary .card").length!==2) throw Error("routes pooled");
    if(document.querySelector("#rows img")) throw Error("untrusted markup became DOM");
    const route = document.getElementById("route"); route.value="fallback"; route.dispatchEvent(new Event("change"));
    if(document.querySelectorAll("#rows tr").length!==1) throw Error("route filter failed");
    if(!document.getElementById("summary").textContent.includes("120")) throw Error("aggregate missing");
    document.documentElement.setAttribute("data-viewer-test", "passed");
  } catch(error) { document.documentElement.setAttribute("data-viewer-test", error.message); }
})();
</script>`;
      const path = join(root, "fixture.html");
      writeFileSync(path, html.replace("</body>", script + "</body>"));
      const result = spawnSync(browser, [
        "--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check",
        "--disable-background-networking", "--host-resolver-rules=MAP * ~NOTFOUND",
        `--user-data-dir=${join(root, "profile")}`, "--dump-dom", "--virtual-time-budget=5000",
        pathToFileURL(path).href
      ], { encoding: "utf8", timeout: 30000, maxBuffer: 4 * 1024 * 1024 });
      assert.ifError(result.error);
      assert.equal(result.status, 0, result.stderr);
      assert.match(result.stdout, /data-viewer-test="passed"/, result.stdout.slice(-6000));
    } finally { rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
  });
