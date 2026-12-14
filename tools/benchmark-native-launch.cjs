// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { childEnvironment, validateObservation, randomizer } = require('./verify-noninteractive-perf.cjs');

const ROOT = path.resolve(__dirname, '..');
const DESIGN = Object.freeze({ epochs: 3, rounds: 24, warmups: 5, seed: 0x57484f });
const BACKENDS = ['native', 'pwsh', 'direct'];
const ORDERS = [
    ['native', 'pwsh', 'direct'], ['native', 'direct', 'pwsh'],
    ['pwsh', 'native', 'direct'], ['pwsh', 'direct', 'native'],
    ['direct', 'native', 'pwsh'], ['direct', 'pwsh', 'native'],
];
const hash = file => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
function options(args) {
    const result = {};
    for (let i = 0; i < args.length; i += 2) {
        const key = args[i]?.startsWith('--') ? args[i].slice(2) : null;
        if (!['native', 'pwsh', 'output'].includes(key) || result[key] || !args[i + 1]
            || !path.win32.isAbsolute(args[i + 1])) throw new Error('Use --native <absolute exe> --pwsh <absolute exe> --output <new absolute directory>');
        result[key] = args[i + 1];
    }
    if (Object.keys(result).length !== 3) throw new Error('Explicit native, pwsh and new output paths are required');
    return result;
}
function shuffle(values, random) {
    const a = [...values];
    for (let i = a.length - 1; i > 0; i--) {
        const j = Math.floor(random() * (i + 1)); [a[i], a[j]] = [a[j], a[i]];
    }
    return a;
}
function schedule(random) {
    return shuffle(Array.from({ length: DESIGN.rounds / ORDERS.length }, () => ORDERS).flat(), random);
}
function observation(value, expected) {
    const { stdoutHex, stderrHex, ...safe } = validateObservation(value, { stdout: expected });
    return { ...safe, exactOutputMatched: true };
}
const median = values => {
    const a = [...values].sort((a, b) => a - b), m = Math.floor(a.length / 2);
    return a.length % 2 ? a[m] : (a[m - 1] + a[m]) / 2;
};
const p95 = values => [...values].sort((a, b) => a - b)[Math.ceil(values.length * .95) - 1];
function summarize(samples) {
    if (samples.length !== DESIGN.epochs * DESIGN.rounds * BACKENDS.length) throw new Error('Incomplete launch comparison');
    const seen = new Set();
    for (const sample of samples) {
        const { backend, epoch, round, position, childWallMs } = sample;
        if (!BACKENDS.includes(backend) || !Number.isInteger(epoch) || epoch < 0 || epoch >= DESIGN.epochs
            || !Number.isInteger(round) || round < 0 || round >= DESIGN.rounds
            || !Number.isInteger(position) || position < 0 || position >= BACKENDS.length
            || !Number.isFinite(childWallMs) || childWallMs < 0 || childWallMs !== sample.wallNs / 1e6
            || sample.status !== 0 || !sample.exactOutputMatched)
            throw new Error('Invalid launch observation');
        const key = `${epoch}:${round}:${backend}`;
        if (seen.has(key)) throw new Error('Duplicate launch observation');
        seen.add(key);
    }
    for (let epoch = 0; epoch < DESIGN.epochs; epoch++) {
        const positions = Object.fromEntries(BACKENDS.map(id => [id, [0, 0, 0]]));
        for (let round = 0; round < DESIGN.rounds; round++) {
            const group = samples.filter(s => s.epoch === epoch && s.round === round);
            if (new Set(group.map(s => s.position)).size !== 3) throw new Error('Unbalanced paired launch positions');
            for (const s of group) positions[s.backend][s.position]++;
        }
        if (Object.values(positions).flat().some(n => n !== DESIGN.rounds / 3)) throw new Error('Unbalanced launch order');
    }
    const result = {};
    for (const backend of BACKENDS) {
        const rows = samples.filter(s => s.backend === backend);
        const values = rows.map(s => s.childWallMs);
        const differences = rows.map(s => s.childWallMs - samples.find(d =>
            d.backend === 'direct' && d.epoch === s.epoch && d.round === s.round).childWallMs);
        result[backend] = { samples: rows.length, medianMs: median(values), p95Ms: p95(values),
            medianPairedAddedVsDirectMs: median(differences), rawLaunchThroughCompletionMs: values };
    }
    return result;
}
function report(value) {
    const lines = ['# Native executable launch: whoami.exe', '',
        '| Invocation | Samples | Median ms | 95% finished within ms | Median paired difference from direct ms |',
        '|---|---:|---:|---:|---:|'];
    const names = { direct: 'whoami.exe directly', native: 'native-pwsh -NoProfile -c whoami.exe', pwsh: 'pwsh -NoProfile -c whoami.exe' };
    for (const id of ['direct', 'native', 'pwsh']) {
        const s = value.results[id];
        lines.push(`| ${names[id]} | ${s.samples} | ${s.medianMs.toFixed(3)} | ${s.p95Ms.toFixed(3)} | ${s.medianPairedAddedVsDirectMs.toFixed(3)} |`);
    }
    lines.push('', `Native/pwsh median speed ratio: ${(value.results.pwsh.medianMs / value.results.native.medianMs).toFixed(2)}x.`,
        '', 'Times measure each owned process from spawn through captured stdout/stderr and exit completion. The native and pwsh invocations include launching whoami and its work; the direct baseline uses the same counter wrapper. Differences are not pure parser/CPU/startup times, and signed samples are not trimmed.',
        '', 'Three epochs, 24 balanced rounds per epoch, five untimed warmups/backend/epoch; new process each time, warm filesystem/executable caches, owned UTF-8 console, null stdin and captured streams. Module-analysis-cache reuse disabled in owned TEMP; no user cache/profile execution. Ambient shared-host activity is uncontrolled.',
        '', 'The native invocation is forced native-only. Omitted -NoProfile routing is inspected with --explain only, never by running user profiles. Account identity output is compared exactly in memory and is never retained, hashed, or printed.',
        '', 'This focused launch metric is separate from the full command catalog benchmark; its sample counts and cache regime must not be pooled with that report.', '');
    return lines.join('\n');
}
function checked(exe, args, settings = {}) {
    const r = spawnSync(exe, args, { windowsHide: false, timeout: 60000, maxBuffer: 128 * 1024, ...settings });
    if (r.error || r.status !== 0 || r.signal) throw new Error('Benchmark preparation or owned process failed');
    return r;
}
function run(args) {
    if (process.platform !== 'win32' || process.arch !== 'x64') throw new Error('Windows x64 launch measurement required');
    const o = options(args);
    if (fs.existsSync(o.output)) throw new Error('Output already exists; no experiment is overwritten');
    fs.mkdirSync(o.output);
    const helper = path.join(o.output, 'perf-child.exe');
    const compiled = checked('rustc', [path.join(ROOT, 'test-support', 'perf-child.rs'),
        '--edition', '2021', '--crate-name', 'launch_metrics', '-O', '-o', helper],
    { cwd: ROOT, env: { ...process.env, RUSTUP_TOOLCHAIN: '1.100.0' } });
    if (compiled.stderr.length) fs.writeFileSync(path.join(o.output, 'helper-build.log'), compiled.stderr);
    const config = { ...o, source: 'whoami.exe', design: DESIGN, helperSHA256: hash(helper), harnessSHA256: hash(__filename),
        helperSourceSHA256: hash(path.join(ROOT, 'test-support', 'perf-child.rs')),
        rustc: checked('rustc', ['+1.100.0', '--version'], { cwd: ROOT }).stdout.toString().trim() };
    fs.copyFileSync(o.native, path.join(o.output, 'native-pwsh.exe'), fs.constants.COPYFILE_EXCL);
    config.native = path.join(o.output, 'native-pwsh.exe');
    config.whoami = path.join(process.env.SystemRoot, 'System32', 'whoami.exe');
    config.inputs = Object.fromEntries(['native', 'pwsh', 'whoami'].map(id => [id, { file: path.basename(config[id]), sha256: hash(config[id]) }]));
    const identity = path.join(path.dirname(o.native), 'build-identity.json');
    if (fs.existsSync(identity)) {
        const p = JSON.parse(fs.readFileSync(identity, 'utf8'));
        if (p.sha256.toLowerCase() !== config.inputs.native.sha256) throw new Error('Native package hash differs');
        config.nativeRevision = p.revision;
    }
    fs.writeFileSync(path.join(o.output, 'config.json'), JSON.stringify(config, null, 2));
    const child = spawnSync(helper, ['console', process.execPath, __filename, '--measure', o.output], { stdio: 'inherit', windowsHide: false });
    if (child.error || child.status !== 0 || child.signal) throw new Error('Owned launch comparison failed; retained metrics contain no account output');
}
function measure(out) {
    const config = JSON.parse(fs.readFileSync(path.join(out, 'config.json'), 'utf8'));
    const helper = path.join(out, 'perf-child.exe'), runtime = fs.mkdtempSync(path.join(out, 'runtime-'));
    let expected;
    const { env } = childEnvironment(runtime);
    for (const name of Object.keys(env)) if (name.toUpperCase() === 'PATH') delete env[name];
    env.PATH = path.join(process.env.SystemRoot, 'System32');
    const samples = [], warmups = [];
    const invoke = (backend, epoch, round, position) => {
        const executable = backend === 'direct' ? config.whoami : config[backend];
        const flags = backend === 'native' ? ['--mode', 'native-only'] : [];
        const args = backend === 'direct' ? [] : [...flags, '-NoLogo', '-NoProfile', '-NonInteractive', '-Command', config.source];
        const r = checked(helper, ['metrics', executable, ...args], { cwd: runtime, env });
        if (r.stderr.length) throw new Error('Unexpected owned wrapper diagnostics');
        let raw;
        try { raw = JSON.parse(r.stdout); }
        catch { throw new Error('Malformed owned counter record; account output is not retained'); }
        if (!expected) {
            if (backend !== 'direct' || !/^(?:[a-f0-9]{2})+$/i.test(raw.stdoutHex)) throw new Error('Missing private reference output');
            expected = Buffer.from(raw.stdoutHex, 'hex');
        }
        return { backend, epoch, round, position, ...observation(raw, expected) };
    };
    const started = new Date().toISOString();
    try {
        for (const id of ['native', 'pwsh', 'whoami']) if (hash(config[id]) !== config.inputs[id].sha256) throw new Error('Frozen launch input changed');
        if (hash(helper) !== config.helperSHA256 || hash(__filename) !== config.harnessSHA256) throw new Error('Frozen measurement code changed');
        invoke('direct', null, null, null);
        const omitted = checked(config.native, ['--explain', '-c', config.source], { cwd: runtime, env });
        const declared = checked(config.native, ['--mode', 'native-only', '--explain', '-nop', '-c', config.source], { cwd: runtime, env });
        const profileRouting = JSON.parse(omitted.stdout), nativeRouting = JSON.parse(declared.stdout);
        if (nativeRouting.mode !== 'native' || nativeRouting.execution !== false || profileRouting.execution !== false)
            throw new Error('Native-only route qualification failed');
        const version = checked(config.pwsh, ['-NoLogo', '-NoProfile', '-NonInteractive', '-Command', '$PSVersionTable.PSVersion.ToString()'], { cwd: runtime, env }).stdout.toString().trim();
        const random = randomizer(DESIGN.seed);
        for (let epoch = 0; epoch < DESIGN.epochs; epoch++) {
            for (const backend of BACKENDS) for (let i = 0; i < DESIGN.warmups; i++) warmups.push(invoke(backend, epoch, i, null));
            const orders = schedule(random);
            for (let round = 0; round < DESIGN.rounds; round++) for (const [position, backend] of orders[round].entries()) {
                const sample = invoke(backend, epoch, round, position);
                samples.push(sample);
                fs.appendFileSync(path.join(out, 'samples.jsonl'), JSON.stringify(sample) + '\n');
            }
        }
        for (const id of ['native', 'pwsh', 'whoami']) if (hash(config[id]) !== config.inputs[id].sha256) throw new Error('Launch input changed during measurement');
        if (hash(helper) !== config.helperSHA256 || hash(__filename) !== config.harnessSHA256) throw new Error('Measurement code changed');
        const value = { schema: 'native-pwsh-native-launch-v1', command: config.source, design: DESIGN, nativeRevision: config.nativeRevision ?? null,
            inputs: config.inputs, helperSHA256: config.helperSHA256, helperSourceSHA256: config.helperSourceSHA256,
            harnessSHA256: config.harnessSHA256, rustc: config.rustc, pwshVersion: version,
            host: { os: os.release(), arch: os.arch(), node: process.version, logicalProcessors: os.cpus().length, regime: 'Local shared host; no idle/cold-cache claim' },
            started, finished: new Date().toISOString(), profileRouting: { withoutNoProfile: profileRouting.mode, measured: nativeRouting.mode, execution: false },
            results: summarize(samples), allExactOutputsMatched: true, inputHashesUnchanged: true, warmupCount: warmups.length,
            privacy: 'whoami stdout/stderr/account identity is validated in memory only, never published or hashed' };
        fs.writeFileSync(path.join(out, 'report.json'), JSON.stringify(value, null, 2));
        fs.writeFileSync(path.join(out, 'report.md'), report(value));
        fs.writeFileSync(path.join(out, 'warmups.json'), JSON.stringify(warmups));
        console.log(report(value));
    } finally {
        if (expected) expected.fill(0);
        fs.rmSync(runtime, { recursive: true });
    }
}

module.exports = { DESIGN, BACKENDS, options, observation, summarize, schedule, randomizer, report };
if (require.main === module) {
    try {
        if (process.argv[2] === '--measure' && process.argv.length === 4) measure(process.argv[3]);
        else run(process.argv.slice(2));
    } catch (error) {
        console.error(error.message);
        process.exitCode = 1;
    }
}
