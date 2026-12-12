// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const path = require('node:path');
const fs = require('node:fs');
const { artifactPath, checkArtifact, environment, run } = require('./test-fast.cjs');

function options(args) {
    if (args.length !== 3 || args[0] !== '--overwrite' || args[1] !== '--oracle'
        || !path.win32.isAbsolute(args[2]) || path.win32.basename(args[2]).toLowerCase() !== 'pwsh.exe') {
        throw new Error('Usage: node tools\\capture-references.cjs --overwrite --oracle C:\\path\\to\\pwsh.exe (must be PowerShell 7.7.1)');
    }
    return args[2];
}

async function refresh(args, {
    exists = fs.existsSync, check = checkArtifact, execute = run, base = process.env, log = console.log,
} = {}) {
    const oracle = options(args);
    // Existing stale/partial artifacts are not silently replaced, even with
    // --overwrite. Source/ID/profile changes require review and explicit removal.
    if (exists(artifactPath)) check();
    const env = {
        ...environment(base),
        PWSH_TEST_ORACLE: oracle,
        NATIVE_PWSH_CAPTURE_OVERWRITE: 'reviewed-fixed-synthetic-v1',
    };
    await execute('cargo', [
        'test', '--test', 'captured_reference', 'captured_refresh',
        '--', '--ignored', '--exact', '--nocapture',
    ], env);
    log('Reference refresh completed; pinned identity and all exact native comparisons passed.');
}

module.exports = { options, refresh };
if (require.main === module) {
    refresh(process.argv.slice(2)).catch(error => { console.error(error.message); process.exitCode = 1; });
}
