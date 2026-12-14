// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { DESIGN, BACKENDS, options, observation, summarize, schedule, randomizer, report } = require('./benchmark-native-launch.cjs');

const privateOutput = Buffer.from([0xff, 0x41, 0x0d, 0x0a]);
function counters(ms = 20) {
    return { status: 0, wallNs: ms * 1e6, spawnNs: 1e6, kernel100ns: 0, user100ns: 0,
        creation100ns: '134000000000000000', exit100ns: '134000000000100000', cycles: '20000000',
        pageFaults: 1000, peakWorkingSetBytes: 4000000, workingSetBytes: 0, peakPagefileBytes: 200000,
        stdoutHex: privateOutput.toString('hex'), stderrHex: '' };
}
function samples() {
    const result = [], random = randomizer(DESIGN.seed);
    for (let epoch = 0; epoch < DESIGN.epochs; epoch++)
        for (const [round, order] of schedule(random).entries())
            for (const [position, backend] of order.entries()) {
                const ms = { native: 20, pwsh: 100, direct: 5 }[backend] + epoch;
                result.push({ backend, epoch, round, position, ...observation(counters(ms), privateOutput) });
            }
    return result;
}
test('requires explicit absolute paths and rejects unrecognized, repeated or missing options', () => {
    const args = ['--native', 'C:\\owned\\native.exe', '--pwsh', 'C:\\owned\\pwsh.exe', '--output', 'C:\\owned\\new'];
    assert.equal(options(args).native, args[1]);
    for (const invalid of [[], args.slice(0, -1), [...args, '--source', 'private'],
        [...args, '--native', args[1]], ['native', ...args.slice(1)],
        ['--native', 'relative', ...args.slice(2)]]) assert.throws(() => options(invalid));
});
test('every fixed epoch balances all six orders and all backend positions', () => {
    const orders = schedule(randomizer(DESIGN.seed));
    assert.equal(orders.length, DESIGN.rounds);
    const counts = {}, positions = Object.fromEntries(BACKENDS.map(id => [id, [0, 0, 0]]));
    for (const order of orders) {
        counts[order.join(',')] = (counts[order.join(',')] || 0) + 1;
        order.forEach((id, position) => positions[id][position]++);
    }
    assert.equal(Object.keys(counts).length, 6);
    assert.ok(Object.values(counts).every(n => n === 4));
    assert.ok(Object.values(positions).flat().every(n => n === 8));
});
test('compares raw identity bytes only in memory and strips output from persisted observations', () => {
    const value = observation(counters(), privateOutput);
    assert.equal(value.childWallMs, 20);
    assert.equal(value.cpuMs, 0);
    assert.equal(value.exactOutputMatched, true);
    assert.equal(value.stdoutHex, undefined);
    assert.equal(value.stderrHex, undefined);
    assert.ok(!JSON.stringify(value).includes(privateOutput.toString('hex')));
    assert.throws(() => observation({ ...counters(), stdoutHex: '41' }, privateOutput), /output differs/);
    assert.throws(() => observation({ ...counters(), status: 1 }, privateOutput), /failed/);
});
test('reports separate complete native, real-pwsh and direct-executable distributions with paired overhead', () => {
    const values = samples(), result = summarize(values);
    assert.equal(values.length, 216);
    assert.equal(result.native.samples, 72);
    assert.equal(result.native.medianMs, 21);
    assert.equal(result.pwsh.medianMs, 101);
    assert.equal(result.direct.medianMs, 6);
    assert.equal(result.native.p95Ms, 22);
    assert.equal(result.native.medianPairedAddedVsDirectMs, 15);
    assert.equal(result.pwsh.medianPairedAddedVsDirectMs, 95);
    const text = report({ results: result });
    assert.match(text, /native-pwsh -NoProfile/);
    assert.match(text, /72/);
    assert.match(text, /not pure/);
    assert.match(text, /never retained, hashed, or printed/);
});
test('partial, duplicate, failed or fabricated observations cannot become a successful comparison', () => {
    const values = samples();
    assert.throws(() => summarize(values.slice(1)), /Incomplete/);
    const duplicate = structuredClone(values); duplicate[1] = duplicate[0];
    assert.throws(() => summarize(duplicate), /Duplicate/);
    for (const change of [{ status: 65 }, { childWallMs: 1 }, { backend: 'fallback' }, { exactOutputMatched: false }]) {
        const invalid = structuredClone(values); Object.assign(invalid[0], change);
        assert.throws(() => summarize(invalid), /Invalid/);
    }
    const positions = structuredClone(values); positions[1].position = positions[0].position;
    assert.throws(() => summarize(positions), /positions/);
});
