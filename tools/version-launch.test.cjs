// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { DESIGN, BACKENDS, options, schedule, observation, summarize, report } = require('./benchmark-version-launch.cjs');
const expected = { native: 'native-pwsh 0.1.0\n', pwsh: 'PowerShell 7.7.1\r\n' };
function counters(backend, ms) {
    return { status: 0, wallNs: ms * 1e6, spawnNs: 1e6, kernel100ns: 0, user100ns: 0,
        creation100ns: '134000000000000000', exit100ns: '134000000000100000', cycles: '20000000',
        pageFaults: 1000, peakWorkingSetBytes: 4000000, workingSetBytes: 0, peakPagefileBytes: 200000,
        stdoutHex: Buffer.from(expected[backend]).toString('hex'), stderrHex: '' };
}
function samples() {
    return Array.from({ length: DESIGN.epochs }, (_, epoch) => schedule().flatMap((order, round) =>
        order.map((backend, position) => ({ epoch, round, backend, position,
            ...observation(counters(backend, (backend === 'native' ? 5 : 100) + epoch), expected[backend]) })))).flat();
}
test('requires explicit absolute paths and known real-pwsh version', () => {
    const args = ['--native', 'C:\\owned\\native.exe', '--pwsh', 'C:\\owned\\pwsh.exe',
        '--output', 'C:\\owned\\new', '--pwsh-version', '7.7.1'];
    assert.equal(options(args).pwshVersion, '7.7.1');
    for (const invalid of [args.slice(0, -2), [...args, '--pwsh-version', '7.7.1'],
        [...args.slice(0, -1), 'arbitrary output'], [...args, '--source', 'private']])
        assert.throws(() => options(invalid));
});
test('finite fixed paired schedule balances each backend position in every epoch', () => {
    const orders = schedule();
    assert.equal(orders.length, 32);
    for (const id of BACKENDS) for (const position of [0, 1])
        assert.equal(orders.filter(order => order[position] === id).length, 16);
    assert.deepEqual(schedule(), orders);
});
test('retains and checks exact distinct own-version bytes, exit and streams', () => {
    const raw = counters('native', 5), sample = observation(raw, expected.native);
    assert.equal(sample.stdoutHex, Buffer.from(expected.native).toString('hex'));
    assert.equal(sample.childWallMs, 5);
    for (const bad of [{ status: 1 }, { stderrHex: '41' }, { stdoutHex: Buffer.from(expected.pwsh).toString('hex') }])
        assert.throws(() => observation({ ...raw, ...bad }, expected.native));
});
test('reports separate 96/backend medians, p95 and untrimmed sample arrays', () => {
    const values = samples(), results = summarize(values, expected);
    assert.equal(results.native.samples, 96);
    assert.equal(results.native.medianMs, 6);
    assert.equal(results.native.p95Ms, 7);
    assert.equal(results.pwsh.medianMs, 101);
    assert.equal(results.native.rawLaunchThroughCompletionMs.length, 96);
    const text = report({ results, expectedOutputs: expected });
    assert.match(text, /not pure startup or first byte/);
    assert.match(text, /separate from full634 and whoami/);
    assert.match(text, /ambient activity uncontrolled/);
});
test('incomplete, duplicate, reordered, wrong-output and fabricated results cannot pass', () => {
    const values = samples();
    assert.throws(() => summarize(values.slice(1), expected), /Incomplete/);
    const duplicate = structuredClone(values); duplicate[1] = duplicate[0];
    assert.throws(() => summarize(duplicate, expected), /Duplicate/);
    for (const change of [{ position: 1 }, { epoch: 3 }, { status: 65 }, { childWallMs: 1 },
        { stdoutHex: '41' }, { exactOutputMatched: false }, { backend: 'fallback' }]) {
        const invalid = structuredClone(values); Object.assign(invalid[0], change);
        assert.throws(() => summarize(invalid, expected));
    }
});
