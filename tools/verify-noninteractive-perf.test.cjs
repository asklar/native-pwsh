// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { DESIGN, CASES, BACKENDS, childEnvironment, controlSource, releaseProfile, auditMatchedBinaries, validateObservation,
    schedule, randomizer, analyze, report, privateOutput } = require('./verify-noninteractive-perf.cjs');

const creation = 134000000000000000n;
function counters(c, ms = 10) {
    return { status: 0, wallNs: ms * 1e6, spawnNs: 2e6, creation100ns: creation.toString(),
        exit100ns: (creation + BigInt(ms * 10000)).toString(), kernel100ns: 0, user100ns: 0,
        cycles: '40000000', pageFaults: 1400, peakWorkingSetBytes: 6000000,
        workingSetBytes: 0, peakPagefileBytes: 500000, stdoutHex: Buffer.from(c.stdout).toString('hex'), stderrHex: '' };
}
const options = { epochs: 3, rounds: 6, bootstrap: 40, seed: DESIGN.seed };
function samples(delta = 0) {
    const permutations = BACKENDS.flatMap(a => BACKENDS.filter(b => b !== a)
        .map(b => [a, b, BACKENDS.find(c => c !== a && c !== b)]));
    const result = [];
    for (const c of CASES) for (let epoch = 0; epoch < options.epochs; epoch++)
        for (let round = 0; round < options.rounds; round++) for (const [position, backend] of permutations[round].entries()) {
            result.push({ case: c.id, backend, epoch, round, position,
                ...validateObservation(counters(c, 10 + (backend === 'current' ? delta : 0)), c) });
        }
    return result;
}
test('declared serial plan has exactly13824 retained launches and balanced positions/permutations', () => {
    assert.equal(DESIGN.epochs * DESIGN.rounds * BACKENDS.length * CASES.length, 13824);
    const orders = schedule(randomizer(DESIGN.seed));
    assert.equal(orders.length, DESIGN.rounds);
    const counts = new Map(), positions = new Map();
    for (const order of orders) {
        assert.deepEqual([...order].sort(), [...BACKENDS].sort());
        counts.set(order.join(','), (counts.get(order.join(',')) || 0) + 1);
        for (const [position, id] of order.entries()) {
            const key = `${id}:${position}`; positions.set(key, (positions.get(key) || 0) + 1);
        }
    }
    assert.equal(counts.size, 6);
    assert.ok([...counts.values()].every(n => n === DESIGN.rounds / 6));
    assert.ok([...positions.values()].every(n => n === DESIGN.rounds / 3));
});
test('exact64bit counters use bounded BigInt subtraction and retain measured zeroCPU', () => {
    const value = validateObservation(counters(CASES[0]), CASES[0]);
    assert.equal(value.creation100ns, creation.toString());
    assert.equal(value.lifecycleMs, 10);
    assert.equal(value.cpuMs, 0);
    assert.equal(value.cycleCount, 40000000);
});
test('missing, malformed, failed and unknown counters cannot qualify', () => {
    for (const change of [
        { status: 65 }, { status: undefined }, { cycles: undefined },
        { creation100ns: Number(creation) }, { creation100ns: '-1' }, { exit100ns: '0' },
        { cycles: '9007199254740992' }, { cycles: '0' }, { pageFaults: NaN }, { wallNs: -1 },
        { spawnNs: 2e7 }, { peakWorkingSetBytes: 0 }, { stdoutHex: '00' }, { stderrHex: '01' },
        { kernel100ns: Number.MAX_SAFE_INTEGER, user100ns: 1 }, { GITHUB_TOKEN: 'untrusted' },
    ]) assert.throws(() => validateObservation({ ...counters(CASES[0]), ...change }, CASES[0]));
    assert.throws(() => validateObservation(null, CASES[0]), /Missing/);
});
test('child inherits necessary environment but artifact profile is an explicit safe allowlist', () => {
    const { env, profile } = childEnvironment('C:\\owned\\runtime', {
        GITHUB_TOKEN: 'not-artifact-data', USERNAME: 'private', NATIVE_PWSH_PHASE_TIMINGS: '1', PWSH_TEST_ORACLE: 'private', Temp: 'private',
    });
    assert.equal(env.GITHUB_TOKEN, 'not-artifact-data');
    assert.equal(env.NATIVE_PWSH_PHASE_TIMINGS, undefined);
    assert.equal(env.PWSH_TEST_ORACLE, undefined);
    assert.equal(env.Temp, undefined);
    assert.equal(env.TEMP, 'C:\\owned\\runtime');
    assert.deepEqual(Object.keys(profile).sort(), ['TEMP', 'TMP', 'TMPDIR', 'TERM', 'NO_COLOR',
        'DOTNET_SYSTEM_GLOBALIZATION_USENLS', 'DOTNET_SYSTEM_GLOBALIZATION_INVARIANT', 'PSModuleAnalysisCachePath'].sort());
    assert.ok(!JSON.stringify(profile).includes('private'));
    assert.ok(!JSON.stringify(profile).includes('not-artifact-data'));
    assert.equal(profile.PSModuleAnalysisCachePath, '<owned runtime>\\NUL');
});
test('matched control removes only exactREPL import/module/dispatch, includingCRLF; ambiguous patterns fail', () => {
    const source = "use std::io::{IsTerminal, Write};\nmod repl;\n\n"
        + "fn noninteractive() {}\n    if options.repl_candidate && !options.explain && std::io::stdin().is_terminal() {\n"
        + "        return repl::run(options.no_logo);\n    }\nfn engine() {}\n";
    const expected = 'use std::io::Write;\nfn noninteractive() {}\nfn engine() {}\n';
    assert.equal(controlSource(source), expected);
    assert.equal(controlSource(source.replace(/\n/g, '\r\n')), expected.replace(/\n/g, '\r\n'));
    assert.throws(() => controlSource(source.replace('mod repl;', 'mod editor;')), /missing/);
    assert.throws(() => controlSource(source + 'use std::io::{IsTerminal, Write};'), /ambiguous/);
});
test('each archived release profile stays independent; currentLTO is not imposed on main', () => {
    const current = releaseProfile('[package]\nname="native"\n[profile.release]\nlto="thin"\ncodegen-units=1\n[dependencies]\nx="1"\n');
    assert.equal(current.configured, 'lto="thin"\ncodegen-units=1');
    assert.equal(releaseProfile('[package]\nname="native"\n').configured, null);
});
test('identical cached control images and changed matched inputs cannot qualify', () => {
    const current = { id: 'current', sha256: 'current', manifestSHA256: 'manifest',
        lockSHA256: 'lock', buildScriptSHA256: null, toolchainSHA256: 'compiler',
        releaseProfile: { configured: 'thin' } };
    const control = { ...current, id: 'control', sha256: 'control' };
    auditMatchedBinaries([current, control]);
    assert.throws(() => auditMatchedBinaries([current]), /Missing/);
    assert.throws(() => auditMatchedBinaries([current, { ...control, sha256: current.sha256 }]), /identical/);
    assert.throws(() => auditMatchedBinaries([current, { ...control, releaseProfile: {} }]), /inputs differ/);
});
test('paired backend quantile intervals distinguish positive effect from zero and material guards', () => {
    const result = analyze(samples(2), options);
    assert.equal(result.decision, 'confirmed-material-regression');
    for (const c of result.contrasts.filter(c => c.metric === 'childWallMs')) {
        assert.equal(c.medianDifference, 2); assert.equal(c.p95Difference, 2);
        assert.deepEqual(c.median95, [2, 2]); assert.deepEqual(c.p9595, [2, 2]);
    }
    assert.ok(result.guards.filter(g => g.metric === 'median').every(g => g.decision === 'confirmed-material-regression'));
    assert.ok(result.guards.filter(g => g.metric === 'p95').every(g => g.sign === 'positive-increase-supported'));
    assert.match(report(result), /not mathematical equality/);
    assert.equal(analyze(samples(), options).decision, 'no-material-regression-observed');
});
test('a supported small slowdown cannot clear the merge check merely by staying below the material guard', () => {
    const result = analyze(samples(.25), options);
    assert.equal(result.decision, 'no-material-regression-observed');
    assert.equal(result.mergeDecision, 'measurable-slowdown-observed');
    assert.equal(analyze(samples(), options).mergeDecision, 'no-measurable-slowdown-observed');
    assert.equal(result.slowAssociations.length, CASES.length * BACKENDS.length);
});
test('incomplete, duplicate, failed, misrouted or fabricated derived samples fail rather than trimming', () => {
    const all = samples();
    assert.throws(() => analyze(all.slice(1), options), /Missing/);
    const duplicate = structuredClone(all); duplicate[1] = duplicate[0];
    assert.throws(() => analyze(duplicate, options), /Duplicate/);
    for (const change of [{ status: 65 }, { backend: 'fallback' }, { epoch: 4 }, { round: -1 }, { childWallMs: 0 }]) {
        const bad = structuredClone(all); Object.assign(bad[0], change);
        assert.throws(() => analyze(bad, options));
    }
    const position = structuredClone(all); position[1].position = position[0].position;
    assert.throws(() => analyze(position, options), /position/);
});
test('an epoch material increase is not pooled away when other epochs are unchanged', () => {
    const all = samples();
    for (const r of all.filter(r => r.backend === 'current' && r.epoch === 0))
        Object.assign(r, validateObservation(counters(CASES.find(c => c.id === r.case), 13), CASES.find(c => c.id === r.case)));
    const result = analyze(all, options);
    assert.equal(result.decision, 'cannot-rule-out-material-regression');
    assert.ok(result.guards.filter(g => g.metric === 'median').every(g => g.conflict));
});
test('output cannot replaceRUNNER_TEMP, traverse outside it or target an existing benchmark indirectly', () => {
    assert.equal(privateOutput('C:\\temp\\owned', 'C:\\temp'), path.resolve('C:\\temp\\owned'));
    for (const output of ['C:\\temp', 'C:\\other', 'C:\\temp\\..\\other', 'relative'])
        assert.throws(() => privateOutput(output, 'C:\\temp'));
});
test('workflow is manual-only, dedicated, pinned and uploads failed-run evidence without credentials', () => {
    const workflow = fs.readFileSync(path.join(__dirname, '..', '.github', 'workflows', 'performance.yml'), 'utf8');
    assert.match(workflow, /workflow_dispatch/);
    assert.doesNotMatch(workflow, /^\s+(push|pull_request|schedule):/m);
    assert.match(workflow, /runs-on: windows-2025/);
    assert.match(workflow, /persist-credentials: false/);
    assert.match(workflow, /fetch-depth: 0/);
    assert.match(workflow, /node-version: "22"/);
    for (const line of workflow.split('\n').filter(line => line.includes('uses:'))) assert.match(line, /@[a-f0-9]{40}\b/);
    assert.match(workflow, /if: always\(\)/);
    assert.doesNotMatch(workflow, /pwsh\.exe|Get-ChildItem Env:|process\.env|git fetch|--fallback-pwsh/);
});
