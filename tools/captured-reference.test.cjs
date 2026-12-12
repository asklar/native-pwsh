// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { root, artifactPath, sourceFingerprint, checkArtifact, environment, fast, run } = require('./test-fast.cjs');
const { options, refresh } = require('./capture-references.cjs');
const { EventEmitter } = require('node:events');

test('fast build target is checkout-local unless explicitly overridden', () => {
    assert.equal(environment({}).CARGO_TARGET_DIR,path.join(root,'target','fast'));
    assert.equal(environment({CARGO_TARGET_DIR:'C:\\owned\\target'}).CARGO_TARGET_DIR,'C:\\owned\\target');
});

test('committed synthetic references have current source/fixture fingerprint', () => {
    const artifact = checkArtifact();
    assert.equal(new Set(artifact.cases.map(record => record.id)).size, artifact.cases.length);
    for (const record of artifact.cases) {
        assert.equal(record.route, 'native-only');
        assert.equal(record.exitCode, 0);
        assert.deepEqual(record.stderr, []);
        assert.ok(Array.isArray(record.stdout));
        assert.ok(record.filesystem['parent.txt']);
    }
});

test('missing/stale captures fail read-only, without regeneration or launches', async () => {
    const before = fs.readFileSync(artifactPath);
    const changedRead = (file, encoding) => file === artifactPath
        ? JSON.stringify({ ...JSON.parse(before), sourceFingerprint: 'stale' })
        : fs.readFileSync(file, encoding);
    assert.throws(() => checkArtifact(changedRead), /stale/);
    assert.throws(() => checkArtifact(() => { throw new Error('missing'); }), /missing/);
    let launched = false;
    await assert.rejects(fast({
        check: () => { throw new Error('stale'); },
        execute: () => { launched = true; },
    }), /stale/);
    assert.equal(launched, false);
    assert.deepEqual(fs.readFileSync(artifactPath), before);
    assert.notEqual(sourceFingerprint(() => Buffer.from('changed fixture')), sourceFingerprint());
    assert.equal(sourceFingerprint(() => Buffer.from('source\nlines\n')),
        sourceFingerprint(() => Buffer.from('source\r\nlines\r\n')));
});

test('fast runner starts independent tooling and native-only filtered lanes in parallel', async () => {
    const calls = [];
    const pending = [];
    const env = environment({ PWSH_TEST_ORACLE: 'C:\\private\\pwsh.exe' });
    const task = fast({
        check: () => ({ cases: [{ id: 'synthetic' }] }), env, log: () => {},
        execute: (command, args, actualEnv) => {
            calls.push({ command, args, env: actualEnv });
            return new Promise(resolve => pending.push(resolve));
        },
    });
    assert.equal(calls.length, 7, 'all lanes launched before any completed');
    assert.ok(calls.every(call => !call.command.toLowerCase().includes('pwsh')));
    assert.deepEqual(calls[1].args, [
        'test', '--test', 'captured_reference', 'captured_', '--', '--nocapture',
    ]);
    assert.deepEqual(calls[2].args, ['test', '--lib', 'type_defaults_']);
    assert.deepEqual(calls[3].args, ['test', '--test', 'session', 'clear_host_']);
    assert.deepEqual(calls[4].args, ['test', '--test', 'host_output', 'host_output_without_oracle_']);
    assert.deepEqual(calls[5].args, ['test', '--lib', 'native_decoder_']);
    assert.deepEqual(calls[6].args, ['test', '--test', 'native_pipeline',
        'native_byte_chains_preserve_binary_data_without_engine_text_buffering']);
    for (const call of calls) {
        assert.equal(call.env.PWSH_TEST_ORACLE, 'C:\\native-pwsh-deliberately-absent\\pwsh.exe');
        assert.equal(call.env.NATIVE_PWSH_CAPTURE_OVERWRITE, '');
        assert.equal(call.env.CARGO_TARGET_DIR, env.CARGO_TARGET_DIR);
    }
    pending.forEach(resolve => resolve());
    await task;
});

test('failed child and failed fast lane cannot report success', async () => {
    await assert.rejects(run('cargo', [], {}, () => {
        const child = new EventEmitter();
        process.nextTick(() => child.emit('exit', 1));
        return child;
    }), /failed/);
    for (const failedSelector of ['captured_', 'type_defaults_', 'clear_host_', 'host_output_without_oracle_',
        'native_decoder_', 'native_byte_chains_preserve_binary_data_without_engine_text_buffering']) {
        await assert.rejects(fast({
            check: () => ({ cases: [] }),
            execute: async (command, args) => {
                if (command === 'cargo' && args.includes(failedSelector)) throw new Error('native failed');
            },
        }), /native failed/);
    }
});

test('refresh is explicit, pins only the fixed harness, and refuses stale metadata', async () => {
    for (const args of [[], ['--oracle', 'C:\\pwsh.exe'], ['--overwrite', '--oracle', 'pwsh'],
        ['--overwrite', '--oracle', 'C:\\pwsh.exe', '--source', 'private']]) {
        assert.throws(() => options(args), /Usage/);
    }
    const args = ['--overwrite', '--oracle', 'C:\\synthetic\\pwsh.exe'];
    let launched = false;
    await assert.rejects(refresh(args, {
        exists: () => true, check: () => { throw new Error('stale'); },
        execute: async () => { launched = true; },
    }), /stale/);
    assert.equal(launched, false);
    await refresh(args, {
        exists: () => false, log: () => {},
        execute: async (command, actualArgs, env) => {
            launched = true;
            assert.equal(command, 'cargo');
            assert.deepEqual(actualArgs, ['test', '--test', 'captured_reference', 'captured_refresh',
                '--', '--ignored', '--exact', '--nocapture']);
            assert.equal(env.PWSH_TEST_ORACLE, args[2]);
            assert.equal(env.NATIVE_PWSH_CAPTURE_OVERWRITE, 'reviewed-fixed-synthetic-v1');
        },
    });
    assert.equal(launched, true);
    await assert.rejects(refresh(args, {
        exists: () => false, execute: async () => { throw new Error('capture failed'); },
    }), /capture failed/);
});
