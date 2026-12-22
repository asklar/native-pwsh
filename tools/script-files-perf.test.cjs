// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';
const { test } = require('node:test');
const assert = require('node:assert/strict');
const { DESIGN, CASES, BACKENDS, schedule, statistics, summarize } = require('./benchmark-script-files.cjs');

test('fixed schedule includes every case/backend once per round and is reproducible', () => {
    const rows = schedule(DESIGN.samples, DESIGN.seed);
    assert.deepEqual(schedule(DESIGN.samples, DESIGN.seed), rows);
    assert.equal(rows.length, 360);
    assert.equal(new Set(rows.map(r => `${r.round}/${r.case}/${r.backend}`)).size, 360);
});
test('summary distinguishes script fallback from native controls and rejects incomplete observations', () => {
    const rows = schedule(DESIGN.samples, DESIGN.seed).map(r => ({
        ...r, exactOutputMatched: true, status: 0, wallNs: 123000000,
        childWallMs: 123, peakPagefileBytes: 4096
    }));
    const results = summarize(rows);
    assert.equal(results.length, CASES.length * BACKENDS.length);
    assert.equal(results.find(r => r.case === 'file-parameter' && r.backend === 'released013').route, 'fallback');
    assert.equal(results.find(r => r.case === 'inline-literal' && r.backend === 'released013').route, 'native');
    assert(results.every(r => r.samples === 20 && r.medianMs === 123 && r.p95Ms === 123));
    assert.throws(() => summarize(rows.slice(1)));
    assert.throws(() => summarize(rows.map((r, i) => i ? r : { ...r, exactOutputMatched: false })));
});
test('median and nearest-rank p95 preserve observations without invented small-sample p95', () => {
    assert.deepEqual(statistics([4, 1, 3, 2]), { samples: 4, medianMs: 2.5, p95Ms: null });
    assert.equal(statistics(Array.from({ length: 20 }, (_, i) => i + 1)).p95Ms, 19);
});
