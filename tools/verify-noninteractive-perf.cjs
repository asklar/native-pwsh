// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { validatePublication } = require('./export-benchmark.cjs');

const ROOT = path.resolve(__dirname, '..');
const DESIGN = Object.freeze({ epochs: 3, rounds: 384, warmups: 5, bootstrap: 10000, seed: 0x13824c1 });
const BACKENDS = Object.freeze(['current', 'main', 'control']);
const CASES = Object.freeze([
    { id: 'literal', command: "'ready'", stdout: 'ready\r\n' },
    { id: 'arithmetic', command: '9 - 2', stdout: '7\r\n' },
    { id: 'filesystem', command: "Get-ChildItem -LiteralPath '.' -File | Sort-Object Name | Select-Object -ExpandProperty Name",
        stdout: 'alpha.txt\r\nbeta.txt\r\ngamma.txt\r\n' },
    { id: 'json', command: "ConvertFrom-Json -InputObject '{\"answer\":42}' | Select-Object -ExpandProperty answer", stdout: '42\r\n' },
]);
const COUNTERS = ['wallNs', 'spawnNs', 'kernel100ns', 'user100ns', 'pageFaults',
    'peakWorkingSetBytes', 'workingSetBytes', 'peakPagefileBytes'];
const EXACT = ['creation100ns', 'exit100ns', 'cycles'];
const sha = file => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const write = (out, file, value) => fs.writeFileSync(path.join(out, file), JSON.stringify(value, null, 2));
const json = file => JSON.parse(fs.readFileSync(file, 'utf8'));
const rows = file => fs.readFileSync(file, 'utf8').trim().split('\n').filter(Boolean).map(JSON.parse);

function command(executable, args, options = {}) {
    const r = spawnSync(executable, args, { encoding: 'utf8', windowsHide: false, ...options });
    if (r.error || r.status !== 0 || r.signal) {
        if (options.log) fs.writeFileSync(options.log, `${r.stdout || ''}\n${r.stderr || ''}`);
        throw new Error(`${path.basename(executable)} failed (${r.error?.code || r.signal || r.status})`);
    }
    if (options.log) fs.writeFileSync(options.log, `${r.stdout}\n${r.stderr}`);
    return r.stdout.trim();
}
function privateOutput(output, temp = process.env.RUNNER_TEMP) {
    if (!temp || !path.isAbsolute(output)) throw new Error('Absolute output inside RUNNER_TEMP required');
    const relative = path.relative(path.resolve(temp), path.resolve(output));
    if (!relative || relative.startsWith('..') || path.isAbsolute(relative))
        throw new Error('Output must be a dedicated RUNNER_TEMP descendant');
    return path.resolve(output);
}
function childEnvironment(runtime, base = process.env) {
    const overrides = {
        TEMP: runtime, TMP: runtime, TMPDIR: runtime, TERM: 'dumb', NO_COLOR: '1',
        DOTNET_SYSTEM_GLOBALIZATION_USENLS: '0', DOTNET_SYSTEM_GLOBALIZATION_INVARIANT: '0',
        PSModuleAnalysisCachePath: path.join(runtime, 'NUL'),
    };
    const overrideNames = new Set(Object.keys(overrides).map(name => name.toUpperCase()));
    const env = { ...Object.fromEntries(Object.entries(base).filter(([name]) => !overrideNames.has(name.toUpperCase()))), ...overrides };
    for (const name of Object.keys(env))
        if (/^(NATIVE_PWSH_PHASE_TIMINGS|PWSH_TEST_ORACLE|NATIVE_PWSH_TEST_PWSH|NATIVE_PWSH_CAPTURE_OVERWRITE)$/i.test(name))
            delete env[name];
    return { env, profile: { ...overrides, TEMP: '<owned runtime>', TMP: '<owned runtime>',
        TMPDIR: '<owned runtime>', PSModuleAnalysisCachePath: '<owned runtime>\\NUL' } };
}
function controlSource(source) {
    const eol = source.includes('\r\n') ? '\r\n' : '\n';
    const replacements = [
        ['use std::io::{IsTerminal, Write};', 'use std::io::Write;'],
        [`mod repl;${eol}${eol}`, ''],
        [`    if options.repl_candidate && !options.explain && std::io::stdin().is_terminal() {${eol}`
            + `        return repl::run(options.no_logo);${eol}    }${eol}`, ''],
    ];
    for (const [before, after] of replacements) {
        if (source.split(before).length !== 2) throw new Error('REPL control source pattern missing or ambiguous');
        source = source.replace(before, after);
    }
    return source;
}
function sourceFiles(directory, prefix = '') {
    return fs.readdirSync(directory, { withFileTypes: true }).flatMap(entry => {
        const name = path.join(prefix, entry.name);
        return entry.isDirectory() ? sourceFiles(path.join(directory, entry.name), name) : [name];
    }).sort();
}
function auditSources(current, control) {
    const files = sourceFiles(current);
    assert.deepEqual(sourceFiles(control), files, 'Source file set differs');
    const main = path.join('src', 'main.rs');
    assert.equal(fs.readFileSync(path.join(control, main), 'utf8'),
        controlSource(fs.readFileSync(path.join(current, main), 'utf8')), 'Control patch changed');
    return files.map(file => {
        const currentSHA256 = sha(path.join(current, file)), controlSHA256 = sha(path.join(control, file));
        if (file !== main && currentSHA256 !== controlSHA256) throw new Error(`Non-REPL source changed: ${file}`);
        return { file, currentSHA256, controlSHA256 };
    });
}
function releaseProfile(manifest) {
    const lines = manifest.replace(/\r\n/g, '\n').split('\n');
    const start = lines.findIndex(line => line.trim() === '[profile.release]');
    if (start < 0) return { configured: null, interpretation: 'Cargo default release profile; no manifest override' };
    const following = lines.slice(start + 1);
    const end = following.findIndex(line => /^\s*\[/.test(line));
    return { configured: following.slice(0, end < 0 ? following.length : end).join('\n').trim(),
        interpretation: 'Repository release profile used as written, not copied onto historical main' };
}
function auditMatchedBinaries(binaries) {
    const current = binaries.find(b => b.id === 'current'), control = binaries.find(b => b.id === 'control');
    if (!current || !control) throw new Error('Missing matched backend');
    for (const name of ['manifestSHA256', 'lockSHA256', 'buildScriptSHA256', 'toolchainSHA256', 'releaseProfile'])
        assert.deepEqual(current[name], control[name], 'Matched current build inputs differ');
    if (current.sha256 === control.sha256)
        throw new Error('Matched control binary is identical; stale/shared build output cannot qualify');
}
function imports(file) {
    const b = fs.readFileSync(file), pe = b.readUInt32LE(0x3c), optional = pe + 24;
    const directories = optional + (b.readUInt16LE(optional) === 0x20b ? 112 : 96);
    const sections = optional + b.readUInt16LE(pe + 20);
    function offset(rva) {
        for (let i = 0; i < b.readUInt16LE(pe + 6); i++) {
            const s = sections + i * 40, start = b.readUInt32LE(s + 12);
            if (rva >= start && rva - start < Math.max(b.readUInt32LE(s + 8), b.readUInt32LE(s + 16)))
                return b.readUInt32LE(s + 20) + rva - start;
        }
        throw new Error('Invalid PE import RVA');
    }
    function list(index, stride, nameOffset) {
        const rva = b.readUInt32LE(directories + index * 8);
        if (!rva) return [];
        const result = [];
        for (let entry = offset(rva); b.readUInt32LE(entry + nameOffset); entry += stride) {
            const name = offset(b.readUInt32LE(entry + nameOffset));
            result.push(b.subarray(name, b.indexOf(0, name)).toString('ascii'));
        }
        return result.sort();
    }
    return { machine: b.readUInt16LE(pe + 4).toString(16), eager: list(1, 20, 12), delay: list(13, 32, 4) };
}
function validateObservation(value, workload) {
    if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('Missing counter object');
    const fields = ['status', ...COUNTERS, ...EXACT, 'stdoutHex', 'stderrHex'];
    if (Object.keys(value).some(key => !fields.includes(key))) throw new Error('Unexpected counter field');
    if (value.status !== 0) throw new Error('Owned native-only child failed');
    for (const key of COUNTERS)
        if (!Number.isSafeInteger(value[key]) || value[key] < 0) throw new Error(`Invalid counter: ${key}`);
    for (const key of EXACT)
        if (typeof value[key] !== 'string' || !/^\d+$/.test(value[key])) throw new Error(`Invalid exact counter: ${key}`);
    const lifecycle = BigInt(value.exit100ns) - BigInt(value.creation100ns), cycles = BigInt(value.cycles);
    if (lifecycle < 0n || lifecycle > BigInt(Number.MAX_SAFE_INTEGER) || cycles <= 0n
        || cycles > BigInt(Number.MAX_SAFE_INTEGER)) throw new Error('Unbounded relative counter');
    if (value.spawnNs > value.wallNs || value.peakWorkingSetBytes === 0) throw new Error('Invalid process accounting');
    if (!Number.isSafeInteger(value.kernel100ns + value.user100ns)) throw new Error('Unbounded CPU counter sum');
    if (value.stdoutHex !== Buffer.from(workload.stdout).toString('hex') || value.stderrHex !== '')
        throw new Error('Exact synthetic output differs');
    return { ...value, childWallMs: value.wallNs / 1e6, spawnMs: value.spawnNs / 1e6,
        lifecycleMs: Number(lifecycle) / 1e4, cpuMs: (value.kernel100ns + value.user100ns) / 1e4,
        cycleCount: Number(cycles) };
}
function randomizer(seed) {
    return () => { seed ^= seed << 13; seed ^= seed >>> 17; seed ^= seed << 5; return (seed >>> 0) / 4294967296; };
}
function shuffle(input, random) {
    const a = [...input];
    for (let i = a.length - 1; i > 0; i--) {
        const j = Math.floor(random() * (i + 1)); [a[i], a[j]] = [a[j], a[i]];
    }
    return a;
}
function schedule(random) {
    const permutations = BACKENDS.flatMap(a => BACKENDS.filter(b => b !== a)
        .map(b => [a, b, BACKENDS.find(c => c !== a && c !== b)]));
    return shuffle(Array.from({ length: DESIGN.rounds / permutations.length }, () => shuffle(permutations, random)).flat(), random);
}
function host() {
    return { platform: os.platform(), release: os.release(), arch: os.arch(), node: process.version,
        logicalProcessors: os.cpus().length, cpuModel: os.cpus()[0]?.model,
        powerPlan: command('powercfg', ['/getactivescheme']),
        regime: process.env.GITHUB_ACTIONS === 'true' && process.env.RUNNER_ENVIRONMENT === 'github-hosted'
            ? 'Dedicated windows-2025 job/guest; underlying host activity uncontrolled, not an idle-host claim'
            : 'Local shared Windows host; ambient activity uncontrolled, not a dedicated/idle-host claim' };
}
function assertHost() {
    if (process.platform !== 'win32' || process.arch !== 'x64' || process.versions.node.split('.')[0] !== '22')
        throw new Error('Windows x64 / Node22 required');
}
function prepare(out) {
    assertHost();
    if (fs.existsSync(out)) throw new Error('Output already exists; never overwrite an experiment');
    fs.mkdirSync(out);
    try {
        for (const name of Object.keys(process.env))
            if (/^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_RUSTFLAGS|RUSTC_WRAPPER|RUSTC_WORKSPACE_WRAPPER|CARGO_PROFILE_RELEASE_|CARGO_TARGET_.*_RUSTFLAGS)/i.test(name))
                throw new Error('Unexpected release compiler override');
        const env = { ...process.env, RUSTUP_TOOLCHAIN: '1.100.0', CARGO_INCREMENTAL: '0' };
        const rustc = command('rustc', ['-Vv'], { cwd: ROOT, env });
        const cargo = command('cargo', ['-V'], { cwd: ROOT, env });
        if (!rustc.startsWith('rustc 1.100.0 ') || !cargo.startsWith('cargo 1.100.0 '))
            throw new Error('Pinned compiler version differs');
        if (command('git', ['status', '--porcelain'], { cwd: ROOT })) throw new Error('Checkout is not clean');
        const current = command('git', ['rev-parse', 'HEAD'], { cwd: ROOT });
        const main = command('git', ['rev-parse', 'refs/remotes/origin/main'], { cwd: ROOT });
        if (![current, main].every(x => /^[a-f0-9]{40,64}$/.test(x))) throw new Error('Invalid commit identity');
        for (const [id, revision] of [['current', current], ['main', main], ['control', current]]) {
            const directory = path.join(out, `${id}-source`);
            fs.mkdirSync(directory);
            const archive = path.join(out, `${id}.tar`);
            command('git', ['archive', '--format=tar', `--output=${archive}`, revision], { cwd: ROOT });
            command('tar', ['-xf', archive, '-C', directory]);
        }
        const currentSource = path.join(out, 'current-source'), control = path.join(out, 'control-source');
        const mainFile = path.join(control, 'src', 'main.rs');
        fs.writeFileSync(mainFile, controlSource(fs.readFileSync(mainFile, 'utf8')));
        const sourceAudit = auditSources(currentSource, control);
        const diff = spawnSync('git', ['--no-pager', 'diff', '--no-index', '--',
            'current-source\\src\\main.rs', 'control-source\\src\\main.rs'], { cwd: out, encoding: 'utf8' });
        if (diff.error || diff.status !== 1 || diff.signal) throw new Error('Unable to preserve exact control patch');
        fs.writeFileSync(path.join(out, 'control.patch'), diff.stdout);
        const binaries = [];
        for (const [index, id] of BACKENDS.entries()) {
            const source = path.join(out, `${id}-source`), target = path.join(out, 'build', id);
            const buildEnv = { ...env, CARGO_TARGET_DIR: target };
            command('cargo', ['build', '--release', '--locked'], { cwd: source, env: buildEnv, log: path.join(out, `${id}-build.log`) });
            const relative = path.join('bins', `s00${index}`, 'native-pwsh.exe');
            fs.mkdirSync(path.dirname(path.join(out, relative)), { recursive: true });
            fs.copyFileSync(path.join(target, 'release', 'native-pwsh.exe'), path.join(out, relative));
            const pe = imports(path.join(out, relative));
            if (pe.machine !== '8664' || pe.eager.some(n => /^(user32|advapi32)\.dll$/i.test(n)))
                throw new Error('Unexpected eager interactive import / architecture');
            binaries.push({ id, relative, sha256: sha(path.join(out, relative)), bytes: fs.statSync(path.join(out, relative)).size, imports: pe,
                manifestSHA256: sha(path.join(source, 'Cargo.toml')), lockSHA256: sha(path.join(source, 'Cargo.lock')),
                buildScriptSHA256: fs.existsSync(path.join(source, 'build.rs')) ? sha(path.join(source, 'build.rs')) : null,
                toolchainSHA256: sha(path.join(source, 'rust-toolchain.toml')),
                sourceHashes: sourceFiles(source).map(file => ({ file, sha256: sha(path.join(source, file)) })),
                releaseProfile: releaseProfile(fs.readFileSync(path.join(source, 'Cargo.toml'), 'utf8')) });
            if (fs.existsSync(path.join(source, 'tests', 'captured_reference.rs'))) {
                command('cargo', ['test', '--release', '--locked', '--test', 'captured_reference', 'captured_', '--', '--nocapture'], {
                    cwd: source, env: { ...buildEnv, TERM: 'dumb', NO_COLOR: '1',
                        DOTNET_SYSTEM_GLOBALIZATION_USENLS: '0', DOTNET_SYSTEM_GLOBALIZATION_INVARIANT: '0',
                        PWSH_TEST_ORACLE: 'C:\\native-perf-deliberately-absent\\pwsh.exe' },
                    log: path.join(out, `${id}-captured.log`),
                });
            }
        }
        const helper = path.join(out, 'perf-child.exe');
        command('rustc', [path.join(ROOT, 'test-support', 'perf-child.rs'), '--edition', '2021',
            '--crate-name', 'perf_child', '-O', '-o', helper], { cwd: currentSource, env, log: path.join(out, 'helper-build.log') });
        const manifest = { schema: 1, revisions: { current, main }, binaries, sourceAudit,
            compiler: { rustc, cargo, git: command('git', ['--version']), tar: command('tar', ['--version']) },
            archives: BACKENDS.map(id => ({ id, sha256: sha(path.join(out, `${id}.tar`)) })),
            helperSHA256: sha(helper), helperSourceSHA256: sha(path.join(ROOT, 'test-support', 'perf-child.rs')),
            harnessSHA256: sha(__filename), controlPatchSHA256: sha(path.join(out, 'control.patch')),
            design: DESIGN, cases: CASES, preparedHost: host(),
            guards: { median: 'max(1ms,5% baseline median)', p95: 'max(5ms,10% baseline p95)',
                confirmation: 'Pooled lower95% bound and delta exceed guard; positive direction all3epochs',
                inconclusive: 'Upper95% bound exceeds guard or material epoch conflicts',
                strict: 'Any positive latency increase supported by familywise95% intervals fails the merge check, even below the material guard; signed95% intervals remain visible, never called zero or mathematical equality' },
            priorEvidence: 'Independent current-build comparison in the recorded execution environment; does not replace earlier positive deltas, failed-to-clear evidence or confirmations' };
        auditMatchedBinaries(binaries);
        manifest.profileInterpretation = 'Each backend uses its own exact archived release profile. Current/main may intentionally differ in release optimization; current/control differ only in main.rs REPL removal. Old local default-profile results are not relabelled.';
        write(out, 'manifest.json', manifest);
        command(helper, ['console', process.execPath, __filename, '--qualify', out], { cwd: ROOT, env, log: path.join(out, 'qualification.log') });
        manifest.qualificationSHA256 = sha(path.join(out, 'qualification.json'));
        manifest.ready = true;
        write(out, 'manifest.json', manifest);
    } catch (error) {
        write(out, 'failure.json', { phase: 'prepare', error: error.message });
        throw error;
    }
}
function run(out, qualify) {
    assertHost();
    const manifest = json(path.join(out, 'manifest.json'));
    if (!qualify && (!manifest.ready || sha(path.join(out, 'qualification.json')) !== manifest.qualificationSHA256))
        throw new Error('Qualification missing or changed');
    if (sha(__filename) !== manifest.harnessSHA256 || sha(path.join(out, 'perf-child.exe')) !== manifest.helperSHA256)
        throw new Error('Harness/helper changed');
    function verifyFrozen() {
        if (sha(__filename) !== manifest.harnessSHA256 || sha(path.join(out, 'perf-child.exe')) !== manifest.helperSHA256)
            throw new Error('Frozen harness/helper changed');
        for (const b of manifest.binaries) {
            if (sha(path.join(out, b.relative)) !== b.sha256) throw new Error('Frozen binary changed');
            const source = path.join(out, `${b.id}-source`);
            if (b.sourceHashes.some(f => sha(path.join(source, f.file)) !== f.sha256))
                throw new Error('Frozen source changed');
            assert.deepEqual(sourceFiles(source), b.sourceHashes.map(f => f.file), 'Source file set changed');
        }
        assert.deepEqual(auditSources(path.join(out, 'current-source'), path.join(out, 'control-source')), manifest.sourceAudit);
        for (const archive of manifest.archives)
            if (sha(path.join(out, `${archive.id}.tar`)) !== archive.sha256) throw new Error('Frozen archive changed');
    }
    verifyFrozen();
    const rawFile = qualify ? 'qualification.jsonl' : 'raw.jsonl';
    if (fs.existsSync(path.join(out, rawFile))) throw new Error('Timing/qualification already exists');
    const fixture = fs.mkdtempSync(path.join(out, 'fixture-'));
    const cwd = path.join(fixture, 'cwd'), runtime = path.join(fixture, 'runtime');
    fs.mkdirSync(cwd); fs.mkdirSync(runtime);
    for (const name of ['alpha.txt', 'beta.txt', 'gamma.txt']) fs.writeFileSync(path.join(cwd, name), 'synthetic\r\n');
    const { env, profile } = childEnvironment(runtime);
    const metadata = { phase: qualify ? 'qualify' : 'measure', started: new Date().toISOString(), manifestSHA256: sha(path.join(out, 'manifest.json')),
        environmentProfile: profile, console: 'Exclusively owned UTF8; windowsHide=false on every backend',
        hostBefore: host(), timer: 'Native owned-child spawn through output/exit; outer wrapper wall separate; no subtraction' };
    fs.writeFileSync(path.join(out, rawFile), '');
    if (!qualify) fs.writeFileSync(path.join(out, 'warmups.jsonl'), '');
    const random = randomizer(DESIGN.seed);
    let sequence = 0;
    function invoke(id, workload, epoch, round, position, timed) {
        const b = manifest.binaries.find(b => b.id === id);
        const outerStarted = process.hrtime.bigint();
        const r = spawnSync(path.join(out, 'perf-child.exe'), ['metrics', path.join(out, b.relative),
            '--mode', 'native-only', '-NoLogo', '-NoProfile', '-NonInteractive', '-Command', workload.command],
        { cwd, env, input: '', windowsHide: false, encoding: 'utf8', timeout: 30000, maxBuffer: 64 * 1024 });
        const row = { sequence: sequence++, backend: id, case: workload.id, epoch, round, position,
            outerWallMs: Number(process.hrtime.bigint() - outerStarted) / 1e6,
            wrapperStatus: r.status, wrapperSignal: r.signal, wrapperErrorCode: r.error?.code ?? null,
            wrapperStdout: r.stdout ?? '', wrapperStderr: r.stderr ?? '' };
        fs.appendFileSync(path.join(out, qualify ? 'qualification-attempts.jsonl' : 'attempts.jsonl'), JSON.stringify(row) + '\n');
        if (r.error || r.status !== 0 || r.signal || r.stderr) throw new Error('Counter wrapper failed; attempt retained');
        const observation = validateObservation(JSON.parse(r.stdout), workload);
        fs.appendFileSync(path.join(out, qualify ? rawFile : timed ? rawFile : 'warmups.jsonl'),
            JSON.stringify({ sequence: row.sequence, backend: id, case: workload.id, epoch, round, position,
                outerWallMs: row.outerWallMs, ...observation }) + '\n');
    }
    try {
        if (qualify) {
            for (const c of CASES) for (const id of BACKENDS) invoke(id, c, null, null, null, false);
        } else {
            for (let epoch = 0; epoch < DESIGN.epochs; epoch++) {
                for (const c of shuffle(CASES, random)) for (const id of shuffle(BACKENDS, random))
                    for (let warmup = 0; warmup < DESIGN.warmups; warmup++) invoke(id, c, epoch, warmup, null, false);
                const orders = Object.fromEntries(CASES.map(c => [c.id, schedule(random)]));
                for (let round = 0; round < DESIGN.rounds; round++) for (const c of shuffle(CASES, random))
                    for (const [position, id] of orders[c.id][round].entries()) invoke(id, c, epoch, round, position, true);
            }
        }
        verifyFrozen();
        if (sha(path.join(out, 'manifest.json')) !== metadata.manifestSHA256) throw new Error('Frozen manifest changed during run');
        for (const name of fs.readdirSync(cwd)) assert.equal(fs.readFileSync(path.join(cwd, name), 'utf8'), 'synthetic\r\n');
        assert.deepEqual(fs.readdirSync(cwd).sort(), ['alpha.txt', 'beta.txt', 'gamma.txt']);
        metadata.complete = true;
        metadata.frozenBeforeAfterVerified = true;
    } catch (error) {
        metadata.error = error.message;
        fs.writeFileSync(path.join(out, 'report.md'), `# Performance run failed\n\n${error.message}\n\nAll attempts retained; incomplete data cannot clear the guard.\n`);
        throw error;
    } finally {
        metadata.finished = new Date().toISOString();
        metadata.hostAfter = host();
        fs.rmSync(fixture, { recursive: true });
        metadata.fixtureRemoved = !fs.existsSync(fixture);
        metadata.retained = rows(path.join(out, rawFile)).length;
        write(out, qualify ? 'qualification.json' : 'metadata.json', metadata);
    }
    const retained = DESIGN.epochs * DESIGN.rounds * BACKENDS.length * CASES.length;
    const warmups = DESIGN.epochs * DESIGN.warmups * BACKENDS.length * CASES.length;
    if (metadata.retained !== (qualify ? 12 : retained)) throw new Error('Retained sample count differs');
    if (!qualify) {
    if (rows(path.join(out, 'warmups.jsonl')).length !== warmups || rows(path.join(out, 'attempts.jsonl')).length !== retained + warmups)
        throw new Error('Warmup/attempt count differs');
        const summary = analyze(rows(path.join(out, rawFile)));
        summary.provenance = { revisions: manifest.revisions, binaries: manifest.binaries,
            compiler: manifest.compiler, profileInterpretation: manifest.profileInterpretation,
            hostBefore: metadata.hostBefore, hostAfter: metadata.hostAfter, environmentProfile: metadata.environmentProfile };
        write(out, 'summary.json', summary);
        fs.writeFileSync(path.join(out, 'report.md'), report(summary));
        if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, report(summary));
        if (summary.mergeDecision !== 'no-measurable-slowdown-observed')
            throw new Error(`Performance check did not clear: ${summary.mergeDecision}`);
    }
}
const median = a => { const b = [...a].sort((a, b) => a - b), m = Math.floor(b.length / 2); return b.length % 2 ? b[m] : (b[m - 1] + b[m]) / 2; };
const quantile = (a, q) => [...a].sort((a, b) => a - b)[Math.ceil(a.length * q) - 1];
const statistics = a => ({ n: a.length, median: median(a), p95: quantile(a, .95), min: Math.min(...a), max: Math.max(...a), raw: a });
function analyze(observations, options = DESIGN) {
    for (const name of ['epochs', 'rounds', 'bootstrap'])
        if (!Number.isInteger(options[name]) || options[name] < 1) throw new Error('Invalid analysis design');
    const expected = options.epochs * options.rounds * BACKENDS.length * CASES.length;
    if (!Array.isArray(observations) || observations.length !== expected) throw new Error('Missing/extra samples');
    const seen = new Set();
    for (const r of observations) {
        const c = CASES.find(c => c.id === r.case);
        if (!c || !BACKENDS.includes(r.backend) || !Number.isInteger(r.epoch) || r.epoch < 0 || r.epoch >= options.epochs
            || !Number.isInteger(r.round) || r.round < 0 || r.round >= options.rounds
            || !Number.isInteger(r.position) || r.position < 0 || r.position >= 3) throw new Error('Invalid sample routing/order');
        const validated = validateObservation(Object.fromEntries(['status', ...COUNTERS, ...EXACT, 'stdoutHex', 'stderrHex'].map(k => [k, r[k]])), c);
        for (const key of ['childWallMs', 'lifecycleMs', 'cpuMs', 'cycleCount', 'spawnMs'])
            if (r[key] !== validated[key]) throw new Error('Derived metric differs from exact counters');
        const key = `${r.case}:${r.epoch}:${r.round}:${r.backend}`;
        if (seen.has(key)) throw new Error('Duplicate sample'); seen.add(key);
    }
    for (const c of CASES) {
        const positions = {};
        for (let epoch = 0; epoch < options.epochs; epoch++) for (let round = 0; round < options.rounds; round++) {
            const paired = observations.filter(r => r.case === c.id && r.epoch === epoch && r.round === round);
            if (new Set(paired.map(r => r.position)).size !== BACKENDS.length) throw new Error('Duplicate paired position');
            for (const r of paired) {
                const key = `${r.backend}:${r.position}`;
                positions[key] = (positions[key] || 0) + 1;
            }
        }
        if (new Set(Object.values(positions)).size !== 1) throw new Error('Backend positions are unbalanced');
    }
    const summaries = [], contrasts = [], guards = [], slowAssociations = [];
    const random = randomizer(options.seed);
    const metrics = ['childWallMs', 'lifecycleMs', 'cpuMs', 'cycleCount', 'pageFaults', 'peakWorkingSetBytes', 'workingSetBytes', 'peakPagefileBytes', 'spawnMs'];
    for (const c of CASES) for (const epoch of [...Array.from({ length: options.epochs }, (_, i) => i), 'pooled']) {
        const selected = observations.filter(r => r.case === c.id && (epoch === 'pooled' || r.epoch === epoch));
        for (const id of BACKENDS) {
            const a = selected.filter(r => r.backend === id);
            if (a.length !== options.rounds * (epoch === 'pooled' ? options.epochs : 1)) throw new Error('Unequal samples');
            summaries.push({ case: c.id, epoch, backend: id, metrics: Object.fromEntries(metrics.map(m => [m, statistics(a.map(r => r[m]))])) });
        }
        for (const baseline of ['main', 'control']) {
            const pairs = selected.filter(r => r.backend === 'current').map(a => ({ a,
                b: selected.find(b => b.backend === baseline && b.epoch === a.epoch && b.round === a.round) }));
            if (pairs.some(p => !p.b)) throw new Error('Missing paired sample');
            for (const metric of ['childWallMs', ...(epoch === 'pooled' ? ['cycleCount', 'pageFaults', 'peakWorkingSetBytes'] : [])]) {
                const a = pairs.map(p => p.a[metric]), b = pairs.map(p => p.b[metric]);
                const estimates = { median: [], p95: [] };
                for (let i = 0; i < options.bootstrap; i++) {
                    const sa = [], sb = [];
                    for (let j = 0; j < pairs.length; j++) { const p = pairs[Math.floor(random() * pairs.length)]; sa.push(p.a[metric]); sb.push(p.b[metric]); }
                    estimates.median.push(median(sa) - median(sb));
                    estimates.p95.push(quantile(sa, .95) - quantile(sb, .95));
                }
                const familyTail = .05 / (2 * CASES.length * 2 * 2);
                contrasts.push({ case: c.id, epoch, baseline, metric, n: pairs.length,
                    medianDifference: median(a) - median(b), p95Difference: quantile(a, .95) - quantile(b, .95),
                    median95: [quantile(estimates.median, .025), quantile(estimates.median, .975)],
                    p9595: [quantile(estimates.p95, .025), quantile(estimates.p95, .975)],
                    medianFamily95: [quantile(estimates.median, familyTail), quantile(estimates.median, 1 - familyTail)],
                    p95Family95: [quantile(estimates.p95, familyTail), quantile(estimates.p95, 1 - familyTail)] });
            }
        }
    }
    for (const c of CASES) for (const id of BACKENDS) {
        const a = observations.filter(r => r.case === c.id && r.backend === id);
        const thresholdMs = c.id === 'filesystem' ? 200 : 25;
        const slow = a.filter(r => r.childWallMs > thresholdMs), ordinary = a.filter(r => r.childWallMs <= thresholdMs);
        const group = values => values.length ? Object.fromEntries(metrics.map(metric => [metric,
            statistics(values.map(r => r[metric]))])) : null;
        slowAssociations.push({ case: c.id, backend: id, descriptiveThresholdMs: thresholdMs,
            notAPerformanceGuard: true, slowN: slow.length, ordinaryN: ordinary.length,
            slow: group(slow), ordinary: group(ordinary) });
    }
    for (const c of CASES) for (const baseline of ['main', 'control']) {
        const pooled = contrasts.find(x => x.case === c.id && x.baseline === baseline && x.epoch === 'pooled' && x.metric === 'childWallMs');
        const bs = summaries.find(x => x.case === c.id && x.backend === baseline && x.epoch === 'pooled').metrics.childWallMs;
        const epochs = contrasts.filter(x => x.case === c.id && x.baseline === baseline && x.epoch !== 'pooled' && x.metric === 'childWallMs');
        for (const metric of ['median', 'p95']) {
            const delta = pooled[`${metric}Difference`], ci = pooled[metric === 'median' ? 'median95' : 'p9595'];
            const threshold = Math.max(metric === 'median' ? 1 : 5, bs[metric] * (metric === 'median' ? .05 : .10));
            const epochDeltas = epochs.map(x => x[`${metric}Difference`]);
            const exceeds = epochs.map(x => {
                const b = summaries.find(s => s.case === c.id && s.backend === baseline && s.epoch === x.epoch).metrics.childWallMs;
                return x[`${metric}Difference`] > Math.max(metric === 'median' ? 1 : 5, b[metric] * (metric === 'median' ? .05 : .10));
            });
            const conflict = exceeds.some(Boolean) && !exceeds.every(Boolean);
            const confirmed = delta > threshold && ci[0] > threshold && epochDeltas.every(x => x > 0);
            const family95 = pooled[metric === 'median' ? 'medianFamily95' : 'p95Family95'];
            guards.push({ case: c.id, baseline, metric, delta, ci, family95, threshold, epochDeltas, conflict,
                decision: confirmed ? 'confirmed-material-regression' : ci[1] < threshold && !conflict
                    ? 'no-material-regression-observed' : 'cannot-rule-out-material-regression',
                sign: ci[0] > 0 ? 'positive-increase-supported' : ci[1] < 0 ? 'negative-decrease-supported' : 'signed-effect-unresolved' });
        }
    }
    const decision = guards.some(g => g.decision === 'confirmed-material-regression') ? 'confirmed-material-regression'
        : guards.every(g => g.decision === 'no-material-regression-observed') ? 'no-material-regression-observed' : 'cannot-rule-out-material-regression';
    const mergeDecision = guards.some(g => g.family95[0] > 0) ? 'measurable-slowdown-observed'
        : decision === 'no-material-regression-observed' ? 'no-measurable-slowdown-observed' : decision;
    return { schema: 1, decision, mergeDecision, summaries, contrasts, guards, slowAssociations,
        cpuAccountingValues: [...new Set(observations.map(r => r.cpuMs))].sort((a, b) => a - b),
        limits: 'Paired-round backend-quantile bootstrap; no subtraction/trimming. Familywise95% intervals use Bonferroni tails for16 pooled latency contrasts; ordinary95% intervals/signs remain visible. A supported positive slowdown fails even below the material guard. Passing is not mathematical equality or zero signed impact. CPU units may be coarse; cycles are not time; faults do not distinguish hard/soft.',
        priorEvidence: 'Independent experiment in the recorded execution environment, not replacement of retained earlier positive deltas or failed-to-clear evidence' };
}
function report(s) {
    const lines = ['# Noninteractive performance qualification', '', `**Merge check: ${s.mergeDecision}. Material guard: ${s.decision}.**`, '',
        s.limits, '', s.priorEvidence];
    if (s.provenance) {
        lines.push('', s.provenance.hostBefore.regime, '', s.provenance.profileInterpretation, '', '| Backend | Bytes | SHA256 | Actual release profile |',
            '|---|---:|---|---|');
        for (const b of s.provenance.binaries) {
            const profile = (b.releaseProfile.configured || 'Cargo defaults').replace(/\n/g, '; ').replace(/\|/g, '&#124;');
            lines.push(`| ${b.id} | ${b.bytes} | ${b.sha256} | ${profile} |`);
        }
    }
    lines.push('', '| Workload / backend | n | Median ms | p95 ms | Median cycles | Median faults | Median peak WS bytes |',
        '|---|---:|---:|---:|---:|---:|---:|');
    for (const x of s.summaries.filter(x => x.epoch === 'pooled')) lines.push(`| ${x.case} / ${x.backend} | ${x.metrics.childWallMs.n} | ${x.metrics.childWallMs.median.toFixed(3)} | ${x.metrics.childWallMs.p95.toFixed(3)} | ${x.metrics.cycleCount.median} | ${x.metrics.pageFaults.median} | ${x.metrics.peakWorkingSetBytes.median} |`);
    lines.push('', '| Workload / contrast / metric | Signed delta ms | 95% interval ms | Familywise95% interval ms | Guard ms | Result / sign |', '|---|---:|---|---|---:|---|');
    for (const g of s.guards) lines.push(`| ${g.case} / current-${g.baseline} / ${g.metric} | ${g.delta.toFixed(3)} | [${g.ci.map(x => x.toFixed(3)).join(', ')}] | [${g.family95.map(x => x.toFixed(3)).join(', ')}] | ${g.threshold.toFixed(3)} | ${g.decision}; ${g.sign} |`);
    lines.push('', '| Workload / contrast / resource | Median delta | 95% interval |', '|---|---:|---|');
    for (const c of s.contrasts.filter(c => c.epoch === 'pooled' && c.metric !== 'childWallMs'))
        lines.push(`| ${c.case} / current-${c.baseline} / ${c.metric} | ${c.medianDifference.toFixed(3)} | [${c.median95.map(x => x.toFixed(3)).join(', ')}] |`);
    lines.push('', 'Resource units: cycles are process CPU cycles, faults are aggregate page-fault counts, peak working set is bytes. They are not elapsed time. Separate kernel/user counters, lifecycle/spawn intervals and descriptive slow-launch groups remain in JSON.');
    lines.push('', 'Only the owned child is assigned to a kill-on-close job for timeout cleanup; no affinity or priority flags are set. Counter/job/console API notices fail qualification rather than silently changing protocol.');
    lines.push('', 'Raw counter/stream/status arrays, resource intervals, equal-size epochs and source/import/host/profile proof are retained as JSON. No zero-impact certification or merge authorization is implied.', '');
    return lines.join('\n');
}

function performancePublication(manifest, metadata, summary, raw, warmups, design = DESIGN) {
    if (!metadata.complete || !metadata.frozenBeforeAfterVerified || !metadata.fixtureRemoved
        || metadata.retained !== design.epochs * design.rounds * BACKENDS.length * CASES.length
        || raw.length !== metadata.retained
        || warmups.length !== design.epochs * design.warmups * BACKENDS.length * CASES.length)
        throw new Error('Only complete, verified performance observations can be exported');
    if (typeof metadata.hostBefore?.powerPlan !== 'string' || typeof metadata.hostAfter?.powerPlan !== 'string')
        throw new Error('Recorded power-policy comparison is missing');
    assert.deepEqual(manifest.cases, CASES, 'Only the fixed synthetic cases may be exported');
    assert.deepEqual(manifest.design, design, 'Publication design differs');
    const numericFields = ['sequence', 'outerWallMs', ...COUNTERS];
    function sample(row) {
        const workload = CASES.find(c => c.id === row.case);
        if (!workload || !BACKENDS.includes(row.backend)) throw new Error('Unexpected public sample route');
        const observed = validateObservation(Object.fromEntries(
            ['status', ...COUNTERS, ...EXACT, 'stdoutHex', 'stderrHex'].map(key => [key, row[key]])), workload);
        const result = { case: workload.id, backend: row.backend };
        for (const key of numericFields) {
            if (!Number.isFinite(row[key]) || row[key] < 0) throw new Error('Invalid public numeric sample');
            result[key] = row[key];
        }
        for (const key of ['epoch', 'round', 'position']) {
            if (row[key] !== null && (!Number.isSafeInteger(row[key]) || row[key] < 0))
                throw new Error('Invalid public sample order');
            result[key] = row[key];
        }
        for (const key of EXACT) result[key] = observed[key];
        return { ...result, status: observed.status, streamsValidated: true };
    }
    const metrics = ['childWallMs', 'lifecycleMs', 'cpuMs', 'cycleCount', 'pageFaults',
        'peakWorkingSetBytes', 'workingSetBytes', 'peakPagefileBytes', 'spawnMs'];
    const decisions = ['confirmed-material-regression', 'no-material-regression-observed',
        'cannot-rule-out-material-regression', 'measurable-slowdown-observed', 'no-measurable-slowdown-observed'];
    const labels = new Set([...CASES.map(c => c.id), ...BACKENDS, ...metrics, ...decisions,
        'pooled', 'median', 'p95', 'positive-increase-supported', 'negative-decrease-supported', 'signed-effect-unresolved']);
    const keys = new Set(['case', 'epoch', 'backend', 'metrics', ...metrics, 'n', 'median', 'p95',
        'min', 'max', 'raw', 'baseline', 'metric', 'medianDifference', 'p95Difference', 'median95', 'p9595',
        'medianFamily95', 'p95Family95', 'delta', 'ci', 'family95', 'threshold', 'epochDeltas', 'conflict', 'decision', 'sign',
        'descriptiveThresholdMs', 'notAPerformanceGuard', 'slowN', 'ordinaryN', 'slow', 'ordinary']);
    function analysis(value) {
        if (value === null || typeof value === 'boolean') return value;
        if (typeof value === 'number' && Number.isFinite(value)) return value;
        if (typeof value === 'string' && labels.has(value)) return value;
        if (Array.isArray(value)) return value.map(analysis);
        if (value && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([key, child]) => {
            if (!keys.has(key)) throw new Error('Unexpected analysis field in public export');
            return [key, analysis(child)];
        }));
        throw new Error('Unexpected analysis value in public export');
    }
    if (!decisions.includes(summary.decision) || !decisions.includes(summary.mergeDecision))
        throw new Error('Unknown qualification outcome');
    const publicSummary = { schema: 1, decision: summary.decision, mergeDecision: summary.mergeDecision,
        limits: 'Signed paired backend-quantile/resource intervals; no sample trimming. CPU accounting may be coarse; cycles are not time. Passing is not mathematical equality or zero impact.',
        priorEvidence: 'This export preserves the recorded outcome, including failure to clear a performance guard.' };
    for (const key of ['summaries', 'contrasts', 'guards', 'slowAssociations', 'cpuAccountingValues'])
        publicSummary[key] = analysis(summary[key]);
    const revisions = {};
    for (const key of ['current', 'main']) {
        if (!/^[a-f0-9]{40,64}$/.test(manifest.revisions[key])) throw new Error('Invalid public revision');
        revisions[key] = manifest.revisions[key];
    }
    assert.deepEqual(manifest.binaries.map(image => image.id).sort(), [...BACKENDS].sort(), 'Image identities are incomplete');
    const images = manifest.binaries.map(image => {
        if (!BACKENDS.includes(image.id) || !Number.isSafeInteger(image.bytes) || image.bytes < 1)
            throw new Error('Invalid public image identity');
        const result = { backend: image.id, bytes: image.bytes };
        for (const key of ['sha256', 'manifestSHA256', 'lockSHA256', 'buildScriptSHA256', 'toolchainSHA256']) {
            if (image[key] !== null && !/^[a-f0-9]{64}$/i.test(image[key])) throw new Error('Invalid public input hash');
            result[key] = image[key];
        }
        return result;
    });
    const measurementCode = {};
    for (const key of ['harnessSHA256', 'helperSHA256', 'helperSourceSHA256', 'controlPatchSHA256']) {
        if (!/^[a-f0-9]{64}$/i.test(manifest[key])) throw new Error('Measurement code hash is missing');
        measurementCode[key] = manifest[key];
    }
    measurementCode.publicationToolSHA256 = sha(__filename);
    const publication = { schema: 'native-pwsh-performance-publication-v1', revisions, images,
        measurementCode, design, cases: CASES.map(({ id, command }) => ({ id, command })),
        analysis: publicSummary, raw: raw.map(sample), warmups: warmups.map(sample),
        host: { platform: 'windows', architecture: 'x64',
            executionEnvironment: metadata.hostBefore?.regime?.startsWith('Dedicated windows-2025')
                ? 'Dedicated hosted guest; underlying activity uncontrolled'
                : 'Local shared host; ambient activity uncontrolled',
            powerPolicyUnchanged: metadata.hostBefore?.powerPlan === metadata.hostAfter?.powerPlan },
        conditions: 'Warm caches; private UTF-8 console; captured streams and null stdin; owned temporary fixtures. Source/archive/image hashes verified before and after the run. All exact output/status checks passed.',
        privacy: 'Only fixed case labels, software hashes, numeric measurements and qualification outcomes are exported. No output payloads, environment values, device/account identifiers, logs, source archives or binaries.' };
    validatePublication(publication);
    return publication;
}

function publish(out) {
    const destination = path.join(out, 'publication');
    if (fs.existsSync(destination)) throw new Error('Public output already exists');
    fs.mkdirSync(destination);
    try {
        const publication = performancePublication(json(path.join(out, 'manifest.json')),
            json(path.join(out, 'metadata.json')), json(path.join(out, 'summary.json')),
            rows(path.join(out, 'raw.jsonl')), rows(path.join(out, 'warmups.jsonl')));
        write(destination, 'performance.json', publication);
        fs.writeFileSync(path.join(destination, 'report.md'), report(publication.analysis));
    } catch {
        write(destination, 'failure.json', { schema: 'native-pwsh-performance-publication-v1',
            status: 'failed', reason: 'Preparation, measurement or privacy-checked export did not complete. Private diagnostics are not uploaded.' });
        throw new Error('Privacy-checked performance export failed; private diagnostics were not uploaded');
    }
}

module.exports = { DESIGN, CASES, BACKENDS, childEnvironment, controlSource, releaseProfile, auditMatchedBinaries, validateObservation, schedule, randomizer, analyze, report, privateOutput, performancePublication };
if (require.main === module) {
    try {
        if (process.argv.length !== 4 || !['--prepare', '--qualify', '--measure', '--publish'].includes(process.argv[2]))
            throw new Error('Usage: node tools\\verify-noninteractive-perf.cjs --prepare|--qualify|--measure|--publish <RUNNER_TEMP output>');
        const out = privateOutput(process.argv[3]);
        if (process.argv[2] === '--prepare') prepare(out);
        else if (process.argv[2] === '--publish') publish(out);
        else run(out, process.argv[2] === '--qualify');
    } catch (error) {
        console.error(error.message);
        process.exitCode = 1;
    }
}
