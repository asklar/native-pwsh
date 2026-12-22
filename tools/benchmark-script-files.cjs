// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { childEnvironment, validateObservation, randomizer } = require('./verify-noninteractive-perf.cjs');
const ROOT = path.resolve(__dirname, '..');
const DESIGN = Object.freeze({ samples: 20, warmups: 3, seed: 0x0140512 });
const BACKENDS = ['candidate', 'released013', 'pwsh'];
const FILTER = 'gci -recurse | where-object -property Length -lt 3000';
const FILES = Object.freeze({
    'hello.ps1': "param($name='ready')\n$name\n",
    'child.ps1': "param($name)\n\"hello $name\"\n",
    'parent.ps1': "param($name)\n& \"$PSScriptRoot\\child.ps1\" -name $name\n",
    'json.ps1': "param($text)\nConvertFrom-Json -InputObject $text | Select-Object -ExpandProperty answer\n",
    'filter.ps1': FILTER + '\n',
});
const CASES = Object.freeze([
    { id: 'inline-literal', source: "'ready'", script: false },
    { id: 'file-parameter', file: 'hello.ps1', args: ['-name', 'ready'], script: true },
    { id: 'nested-script-pipeline', source: "'before'; & '..\\scripts\\parent.ps1' -name 'native' | ForEach-Object { \"[$_]\" }; 'after'", script: true },
    { id: 'script-json', source: `& '..\\scripts\\json.ps1' -text '{"answer":42}'`, script: true },
    { id: 'inline-recursive-filter-512', source: FILTER, script: false },
    { id: 'script-recursive-filter-512', source: "& '..\\scripts\\filter.ps1'", script: true },
]);
const hash = file => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const write = (out, name, value) => fs.writeFileSync(path.join(out, name), JSON.stringify(value, null, 2) + '\n', { flag: 'wx' });
function checked(exe, args, settings = {}) {
    const r = spawnSync(exe, args, { windowsHide: false, timeout: 60000, maxBuffer: 8 * 1024 * 1024, ...settings });
    if (r.error || r.signal || r.status !== 0) throw new Error('Owned benchmark process failed: ' + (r.error?.code || r.signal || r.status) + ': ' + (r.stderr || '').toString().slice(0, 1000));
    return r;
}
function schedule(rounds, seed) {
    const random = randomizer(seed), result = [];
    function shuffle(values) {
        const a = [...values];
        for (let i = a.length - 1; i > 0; i--) {
            const j = Math.floor(random() * (i + 1)); [a[i], a[j]] = [a[j], a[i]];
        }
        return a;
    }
    for (let round = 0; round < rounds; round++)
        for (const c of shuffle(CASES))
            for (const [position, backend] of shuffle(BACKENDS).entries())
                result.push({ round, position, case: c.id, backend });
    return result;
}
function statistics(values) {
    assert(values.length > 0 && values.every(Number.isFinite));
    const a = [...values].sort((a, b) => a - b), m = Math.floor(a.length / 2);
    return { samples: a.length, medianMs: a.length % 2 ? a[m] : (a[m - 1] + a[m]) / 2,
        p95Ms: a.length >= 20 ? a[Math.ceil(a.length * .95) - 1] : null };
}
function summarize(samples) {
    assert.equal(samples.length, CASES.length * BACKENDS.length * DESIGN.samples);
    return CASES.flatMap(c => BACKENDS.map(backend => {
        const rows = samples.filter(r => r.case === c.id && r.backend === backend);
        assert.equal(rows.length, DESIGN.samples);
        assert.equal(new Set(rows.map(r => r.round)).size, DESIGN.samples);
        assert(rows.every(r => r.exactOutputMatched && r.status === 0 && r.childWallMs === r.wallNs / 1e6));
        return { case: c.id, backend, route: backend === 'pwsh' ? 'reference' : backend === 'released013' && c.script ? 'fallback' : 'native',
            ...statistics(rows.map(r => r.childWallMs)),
            peakProcessCommitMedianBytes: statistics(rows.map(r => r.peakPagefileBytes)).medianMs };
    }));
}
function invocation(backend, c, config) {
    const flags = backend === 'pwsh' ? [] :
        [...(backend === 'candidate' ? ['--mode', 'native-only'] : []), '--fallback-pwsh', config.pwsh];
    return [...flags, '-nop', '-noni', ...(c.file ?
        ['-File', path.join('..', 'scripts', c.file), ...c.args] : ['-c', c.source])];
}
function createFixture(out) {
    const scripts = path.join(out, 'scripts'), tree = path.join(out, 'tree'), runtime = path.join(out, 'runtime');
    for (const directory of [scripts, tree, runtime]) fs.mkdirSync(directory);
    for (const [name, source] of Object.entries(FILES)) fs.writeFileSync(path.join(scripts, name), source, { flag: 'wx' });
    for (let d = 0; d < 16; d++) {
        const dir = path.join(tree, `d${String(d).padStart(2, '0')}`);
        fs.mkdirSync(dir);
        for (let i = 0; i < 32; i++) {
            const file = path.join(dir, `f${String(d * 32 + i).padStart(4, '0')}.txt`);
            fs.writeFileSync(file, Buffer.alloc(1024, 65), { flag: 'wx' });
            fs.utimesSync(file, new Date('2020-01-02T03:04:05Z'), new Date('2020-01-02T03:04:05Z'));
        }
        fs.utimesSync(dir, new Date('2020-01-02T03:04:05Z'), new Date('2020-01-02T03:04:05Z'));
    }
    return { tree, runtime, scripts };
}
function manifest(directory, prefix = '') {
    return fs.readdirSync(directory, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name)).flatMap(e => {
        const file = path.join(directory, e.name), relative = path.join(prefix, e.name);
        return e.isDirectory() ? manifest(file, relative) : [{ relative, sha256: hash(file), bytes: fs.statSync(file).size }];
    });
}
function run(args) {
    assert.equal(process.platform, 'win32'); assert.equal(process.arch, 'x64');
    const config = {};
    for (let i = 0; i < args.length; i += 2) {
        const key = args[i]?.slice(2);
        assert(['candidate', 'released013', 'pwsh', 'output'].includes(key) && !config[key] && path.isAbsolute(args[i + 1] || ''), 'Explicit --candidate/--released013/--pwsh/--output absolute paths required');
        config[key] = args[i + 1];
    }
    assert.equal(Object.keys(config).length, 4);
    assert(!fs.existsSync(config.output), 'Refusing to overwrite an experiment');
    assert(!checked('git', ['status', '--porcelain', '--', 'src', 'Cargo.toml', 'Cargo.lock', 'repl'], { cwd: ROOT }).stdout.length,
        'Runtime source/manifests must be committed before measurement');
    fs.mkdirSync(config.output);
    const helper = path.join(config.output, 'perf-child.exe');
    checked('rustc', ['+1.100.0', path.join(ROOT, 'test-support', 'perf-child.rs'),
        '--edition', '2021', '--crate-name', 'script_metrics', '-O', '-o', helper], { cwd: ROOT });
    config.revision = checked('git', ['rev-parse', 'HEAD'], { cwd: ROOT }).stdout.toString().trim();
    const publishedIdentity = JSON.parse(fs.readFileSync(path.join(path.dirname(config.released013), 'build-identity.json'), 'utf8'));
    assert.equal(publishedIdentity.version, '0.1.3');
    assert.equal(hash(config.released013), publishedIdentity.sha256);
    config.baselineRevision = publishedIdentity.revision;
    for (const backend of ['candidate', 'released013']) {
        const frozen = path.join(config.output, `${backend}.exe`);
        fs.copyFileSync(config[backend], frozen, fs.constants.COPYFILE_EXCL);
        config[backend] = frozen;
    }
    config.hashes = Object.fromEntries([...BACKENDS, 'helper'].map(id => [id, hash(id === 'helper' ? helper : config[id])]));
    config.hashes.harness = hash(__filename);
    config.hashes.helperSource = hash(path.join(ROOT, 'test-support', 'perf-child.rs'));
    config.hashes.node = hash(process.execPath);
    config.rustc = checked('rustc', ['+1.100.0', '--version']).stdout.toString().trim();
    config.directories = createFixture(config.output);
    config.fixture = { scripts: manifest(config.directories.scripts), tree: manifest(config.directories.tree) };
    write(config.output, 'private-config.json', config);
    checked(helper, ['console', process.execPath, __filename, '--measure', config.output], { stdio: 'inherit', timeout: 900000 });
}
function measure(out) {
    const config = JSON.parse(fs.readFileSync(path.join(out, 'private-config.json'), 'utf8'));
    const helper = path.join(out, 'perf-child.exe');
    const { env } = childEnvironment(config.directories.runtime);
    for (const key of Object.keys(env)) if (/^(PATH|PSExecutionPolicyPreference|POWERSHELL_UPDATECHECK|POWERSHELL_TELEMETRY_OPTOUT)$/i.test(key)) delete env[key];
    Object.assign(env, { PATH: path.join(process.env.SystemRoot, 'System32'),
        PSExecutionPolicyPreference: 'Bypass', POWERSHELL_UPDATECHECK: 'Off', POWERSHELL_TELEMETRY_OPTOUT: '1' });
    const expected = new Map(), samples = [];
    const power = () => checked('powercfg.exe', ['/GETACTIVESCHEME']).stdout.toString().trim();
    const powerBefore = power(), qualification = [];
    for (const c of CASES) {
        const r = checked(config.pwsh, invocation('pwsh', c, config), { cwd: config.directories.tree, env });
        assert.equal(r.stderr.length, 0);
        expected.set(c.id, r.stdout);
        for (const backend of ['candidate', 'released013']) {
            const args = invocation(backend, c, config);
            const r = checked(config[backend], ['--explain', ...args], { cwd: config.directories.tree, env });
            const plan = JSON.parse(r.stdout);
            const route = backend === 'released013' && c.script ? 'fallback' : 'native';
            assert.equal(plan.mode, route, c.id);
            qualification.push({ case: c.id, backend, route, execution: false });
        }
    }
    const oracleVersion = checked(config.pwsh, ['-nop', '-noni', '-c', '$PSVersionTable.PSVersion.ToString()'], { env }).stdout.toString().trim();
    assert.equal(oracleVersion, '7.7.1');
    const invoke = (s, phase) => {
        const c = CASES.find(c => c.id === s.case);
        const r = checked(helper, ['metrics', config[s.backend], ...invocation(s.backend, c, config)],
            { cwd: config.directories.tree, env });
        assert.equal(r.stderr.length, 0);
        const { stdoutHex, stderrHex, creation100ns, exit100ns, ...safe } = validateObservation(
            JSON.parse(r.stdout), { stdout: expected.get(c.id) });
        const row = { ...s, phase, ...safe, exactOutputMatched: true };
        fs.appendFileSync(path.join(out, phase + '.jsonl'), JSON.stringify(row) + '\n');
        return row;
    };
    const started = new Date().toISOString();
    for (const c of CASES) for (const backend of BACKENDS) invoke({ case: c.id, backend, round: null, position: null }, 'qualification');
    for (const [phase, count, seed] of [['warmups', DESIGN.warmups, DESIGN.seed ^ 0xabba], ['samples', DESIGN.samples, DESIGN.seed]]) {
        const rows = schedule(count, seed); write(out, phase + '-schedule.json', rows);
        for (const s of rows) {
            const row = invoke(s, phase);
            if (phase === 'samples') samples.push(row);
        }
    }
    const finished = new Date().toISOString();
    for (const backend of BACKENDS) assert.equal(hash(config[backend]), config.hashes[backend]);
    assert.equal(hash(helper), config.hashes.helper);
    assert.equal(hash(__filename), config.hashes.harness);
    assert.deepEqual(manifest(config.directories.scripts), config.fixture.scripts);
    assert.deepEqual(manifest(config.directories.tree), config.fixture.tree);
    const report = {
        schema: 'native-pwsh-script-performance-v1', revision: config.revision, baselineRevision: config.baselineRevision,
        design: DESIGN, started, finished, rustc: config.rustc, pwshVersion: oracleVersion,
        inputs: Object.fromEntries(BACKENDS.map(id => [id, { sha256: config.hashes[id] }])),
        hashes: { ...config.hashes, samples: hash(path.join(out, 'samples.jsonl')) },
        cases: CASES, scriptFixtures: FILES, qualification,
        host: { os: os.release(), arch: os.arch(), node: process.version, logicalProcessors: os.cpus().length },
        conditions: {
            boundary: 'Fresh process spawn through captured stdout/stderr and exit completion, measured by existing native perf-child counter wrapper; includes host launch and command work, not pure startup.',
            order: 'Fixed seeded per-round workload and backend shuffle;20 samples/backend/workload after3 discarded warmups, all observations retained, no favorable reruns.',
            cache: 'Warm executable/filesystem caches; no flush. Module-analysis-cache reuse disabled in owned TEMP. No user profile execution.',
            environment: 'Owned UTF8 console, null stdin and captured streams; System32 PATH; explicit pinned fallback/authorization host; process execution policy Bypass for owned unsigned fixtures only. Does not measure default-policy configuration differences.',
            fixture: 'Scripts are outside cwd tree;512 files in16directories,1024bytes each, all files selected;ordinary formatted output is compared exactly in memory and not published.',
            host: 'No concurrent local build/test work scheduled during measurement; shared-host scheduling, background activity and thermals uncontrolled.',
            interpretation: 'Released0.1.3 script cases intentionally measure fallback;candidate is forced native-only. This is6fixed workloads, not a workload coverage claim, full634suite rerun, cold-cache or ARM64 timing.'
        },
        inputHashesUnchanged: true, fixtureHashesUnchanged: true,
        powerPolicyUnchanged: powerBefore === power(),
        results: summarize(samples)
    };
    write(out, 'report.json', report);
    console.log(JSON.stringify({ revision: report.revision, observations: samples.length, results: report.results }, null, 2));
}
module.exports = { DESIGN, CASES, BACKENDS, statistics, schedule, summarize };
if (require.main === module) {
    try {
        if (process.argv[2] === '--measure' && process.argv.length === 4) measure(process.argv[3]);
        else run(process.argv.slice(2));
    } catch (error) { console.error(error.stack || error.message); process.exitCode = 1; }
}
