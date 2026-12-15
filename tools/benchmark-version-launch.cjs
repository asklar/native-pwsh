// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { options: launchOptions } = require('./benchmark-native-launch.cjs');
const { childEnvironment, validateObservation } = require('./verify-noninteractive-perf.cjs');

const ROOT = path.resolve(__dirname, '..');
const DESIGN = Object.freeze({ epochs: 3, rounds: 32, warmups: 5 });
const BACKENDS = Object.freeze(['native', 'pwsh']);
const CONDITIONS = Object.freeze({
    boundary: 'Owned child spawn through captured stdout/stderr and exit completion; not pure startup or first byte',
    order: 'Fixed alternating native,pwsh then pwsh,native; 16 of each order per epoch',
    caches: 'Five warmups/backend/epoch; warm executable/filesystem caches, not a cold-start experiment',
    environment: 'Fresh owned TEMP; no user profiles; null stdin, captured streams, private UTF-8 console; phase diagnostics removed',
    host: 'Local shared host; ambient activity uncontrolled; no idle-host claim',
    scope: 'Standalone own-version output, not PowerShell engine execution; separate from full634 and whoami',
});
const hash = file => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const write = (out, file, value) => fs.writeFileSync(path.join(out, file), JSON.stringify(value, null, 2));
function options(args) {
    const index = args.indexOf('--pwsh-version');
    if (index < 0 || !/^\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?$/.test(args[index + 1] || '')
        || args.lastIndexOf('--pwsh-version') !== index) throw new Error('Explicit --pwsh-version <known package version> required');
    const rest = [...args]; rest.splice(index, 2);
    return { ...launchOptions(rest), pwshVersion: args[index + 1] };
}
function schedule() {
    return Array.from({ length: DESIGN.rounds }, (_, i) => i % 2 ? ['pwsh', 'native'] : ['native', 'pwsh']);
}
function observation(raw, expected) {
    return { ...validateObservation(raw, { stdout: expected }), exactOutputMatched: true };
}
const median = values => {
    const sorted = [...values].sort((a, b) => a - b), m = Math.floor(sorted.length / 2);
    return sorted.length % 2 ? sorted[m] : (sorted[m - 1] + sorted[m]) / 2;
};
const p95 = values => [...values].sort((a, b) => a - b)[Math.ceil(values.length * .95) - 1];
function summarize(samples, expectedOutputs) {
    if (samples.length !== DESIGN.epochs * DESIGN.rounds * BACKENDS.length) throw new Error('Incomplete version comparison');
    const keys = new Set();
    for (const sample of samples) {
        const { epoch, round, position, backend } = sample;
        if (!Number.isInteger(epoch) || epoch < 0 || epoch >= DESIGN.epochs
            || !Number.isInteger(round) || round < 0 || round >= DESIGN.rounds
            || !Number.isInteger(position) || position < 0 || position >= BACKENDS.length
            || schedule()[round][position] !== backend || !sample.exactOutputMatched)
            throw new Error('Invalid fixed version schedule');
        const key = `${epoch}:${round}:${backend}`;
        if (keys.has(key)) throw new Error('Duplicate version observation');
        keys.add(key);
        const raw = Object.fromEntries(Object.entries(sample).filter(([key]) =>
            ['status', 'wallNs', 'spawnNs', 'kernel100ns', 'user100ns', 'pageFaults',
                'peakWorkingSetBytes', 'workingSetBytes', 'peakPagefileBytes', 'creation100ns',
                'exit100ns', 'cycles', 'stdoutHex', 'stderrHex'].includes(key)));
        const checked = observation(raw, expectedOutputs[backend]);
        for (const [name, value] of Object.entries(checked))
            if (sample[name] !== value) throw new Error('Derived version counter differs');
    }
    return Object.fromEntries(BACKENDS.map(backend => {
        const values = samples.filter(s => s.backend === backend).map(s => s.childWallMs);
        return [backend, { samples: values.length, medianMs: median(values), p95Ms: p95(values),
            rawLaunchThroughCompletionMs: values }];
    }));
}
function checked(executable, args, settings = {}) {
    const result = spawnSync(executable, args, { timeout: 60000, maxBuffer: 128 * 1024, windowsHide: false, ...settings });
    if (result.error || result.signal || result.status !== 0) throw new Error(`Owned version process failed (${result.error?.code || result.signal || result.status})`);
    return result;
}
function report(value) {
    return ['# Minimal version launch through completion', '',
        '| Invocation | Samples | Median ms | p95 ms |', '|---|---:|---:|---:|',
        ...BACKENDS.map(id => `| ${id === 'native' ? 'native-pwsh' : 'pwsh'} -Version | ${value.results[id].samples} | ${value.results[id].medianMs.toFixed(3)} | ${value.results[id].p95Ms.toFixed(3)} |`),
        '', ...Object.values(CONDITIONS), '',
        `Exact stdout: native=${JSON.stringify(value.expectedOutputs.native)}, pwsh=${JSON.stringify(value.expectedOutputs.pwsh)}; empty stderr and exit 0 for every child.`,
        'Three epochs × 32 paired rounds = 96 samples/backend; 5 warmups/backend/epoch (30 retained), plus two retained qualification observations. No trimming or rerun-until-favorable.', ''].join('\n');
}
function run(args) {
    if (process.platform !== 'win32' || process.arch !== 'x64') throw new Error('Windows x64 measurement required');
    const config = options(args);
    if (fs.existsSync(config.output)) throw new Error('Output already exists; experiments cannot be overwritten');
    fs.mkdirSync(config.output);
    const out = config.output;
    config.design = DESIGN;
    config.conditions = CONDITIONS;
    config.nativeVersion = fs.readFileSync(path.join(ROOT, 'Cargo.toml'), 'utf8').match(/^version = "([^"]+)"$/m)[1];
    config.expectedOutputs = { native: `native-pwsh ${config.nativeVersion}\n`, pwsh: `PowerShell ${config.pwshVersion}\r\n` };
    config.revision = checked('git', ['rev-parse', 'HEAD'], { cwd: ROOT }).stdout.toString().trim();
    config.sourceDiffSHA256 = crypto.createHash('sha256').update(checked('git', ['diff', 'HEAD', '--', 'src'], { cwd: ROOT }).stdout).digest('hex');
    config.conditionsRecorded = new Date().toISOString();
    write(out, 'design.json', config); // Freeze the finite design before any measured child starts.
    const helper = path.join(out, 'perf-child.exe');
    checked('rustc', ['+1.100.0', path.join(ROOT, 'test-support', 'perf-child.rs'),
        '--edition', '2021', '--crate-name', 'version_metrics', '-O', '-o', helper], { cwd: ROOT });
    config.native = path.join(out, 'native-pwsh.exe');
    fs.copyFileSync(options(args).native, config.native, fs.constants.COPYFILE_EXCL);
    config.inputs = Object.fromEntries(['native', 'pwsh'].map(id => [id, { sha256: hash(config[id]) }]));
    config.hashes = { helper: hash(helper), harness: hash(__filename), helperSource: hash(path.join(ROOT, 'test-support', 'perf-child.rs')),
        node: hash(process.execPath), manifest: hash(path.join(ROOT, 'Cargo.toml')), lock: hash(path.join(ROOT, 'Cargo.lock')) };
    config.rustc = checked('rustc', ['+1.100.0', '--version']).stdout.toString().trim();
    write(out, 'config.json', config);
    checked(helper, ['console', process.execPath, __filename, '--measure', out], { stdio: 'inherit', timeout: 600000 });
}
function measure(out) {
    const config = JSON.parse(fs.readFileSync(path.join(out, 'config.json'), 'utf8'));
    const runtime = fs.mkdtempSync(path.join(out, 'runtime-'));
    const { env, profile } = childEnvironment(runtime);
    for (const name of Object.keys(env)) if (name.toUpperCase() === 'PATH') delete env[name];
    env.PATH = path.join(process.env.SystemRoot, 'System32');
    const helper = path.join(out, 'perf-child.exe'), samples = [], warmups = [], qualification = [];
    const verifyHashes = () => {
        for (const id of BACKENDS) if (hash(config[id]) !== config.inputs[id].sha256) throw new Error('Frozen version executable changed');
        if (hash(helper) !== config.hashes.helper || hash(__filename) !== config.hashes.harness
            || hash(process.execPath) !== config.hashes.node
            || hash(path.join(ROOT, 'test-support', 'perf-child.rs')) !== config.hashes.helperSource)
            throw new Error('Frozen version measurement code changed');
    };
    const invoke = (backend, epoch, round, position, phase) => {
        const child = checked(helper, ['metrics', config[backend], '-Version'], { cwd: runtime, env });
        if (child.stderr.length) throw new Error('Unexpected version counter diagnostics');
        const sample = { backend, epoch, round, position, phase,
            ...observation(JSON.parse(child.stdout), config.expectedOutputs[backend]) };
        fs.appendFileSync(path.join(out, `${phase}.jsonl`), JSON.stringify(sample) + '\n');
        return sample;
    };
    const started = new Date().toISOString();
    try {
        verifyHashes();
        for (const backend of BACKENDS) qualification.push(invoke(backend, null, null, null, 'qualification'));
        for (let epoch = 0; epoch < DESIGN.epochs; epoch++) {
            for (const backend of BACKENDS) for (let i = 0; i < DESIGN.warmups; i++)
                warmups.push(invoke(backend, epoch, i, null, 'warmups'));
            for (const [round, order] of schedule().entries()) for (const [position, backend] of order.entries())
                samples.push(invoke(backend, epoch, round, position, 'samples'));
        }
        verifyHashes();
        const value = { schema: 'native-pwsh-version-launch-v1', design: DESIGN, conditions: CONDITIONS,
            revision: config.revision, sourceDiffSHA256: config.sourceDiffSHA256, inputs: config.inputs, hashes: config.hashes,
            rustc: config.rustc, expectedOutputs: config.expectedOutputs, arguments: ['-Version'], environment: profile,
            host: { os: os.release(), arch: os.arch(), node: process.version, logicalProcessors: os.cpus().length },
            conditionsRecorded: config.conditionsRecorded, started, finished: new Date().toISOString(),
            results: summarize(samples, config.expectedOutputs), warmupCount: warmups.length,
            qualificationCount: qualification.length, allExactOutputsMatched: true, inputHashesUnchanged: true };
        write(out, 'report.json', value);
        fs.writeFileSync(path.join(out, 'report.md'), report(value));
        console.log(report(value));
    } finally {
        fs.rmSync(runtime, { recursive: true });
    }
}
module.exports = { DESIGN, BACKENDS, CONDITIONS, options, schedule, observation, summarize, report };
if (require.main === module) {
    try {
        if (process.argv[2] === '--measure' && process.argv.length === 4) measure(process.argv[3]);
        else run(process.argv.slice(2));
    } catch (error) { console.error(error.message); process.exitCode = 1; }
}
