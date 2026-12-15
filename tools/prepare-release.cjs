// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const ROOT = path.resolve(__dirname, '..');

function packageVersion(manifest) {
    const section = manifest.replace(/\r\n/g, '\n').match(/^\[package\][^\S\n]*\n([\s\S]*?)(?=^\[|(?![\s\S]))/m);
    const version = section?.[1].match(/^version\s*=\s*"([^"]+)"\s*$/m)?.[1];
    if (!version) throw new Error('Missing package version');
    return version;
}

function releaseVersion(tag, manifest, editorManifest) {
    const core = '(?:0|[1-9][0-9]*)';
    const identifier = '(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)';
    const pattern = new RegExp(`^v(${core}\\.${core}\\.${core})(?:-(${identifier}(?:\\.${identifier})*))?(?:\\+([0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*))?$`);
    const match = typeof tag === 'string' && tag.match(pattern);
    if (!match || match[0] !== tag) throw new Error('Release tag must be v followed by a valid semantic version');
    const version = tag.slice(1);
    if (packageVersion(manifest) !== version || packageVersion(editorManifest) !== version)
        throw new Error('Release tag must match both executable and editor package versions');
    return { tag, version, prerelease: Boolean(match[2]) };
}

function archiveName(release, architecture) {
    if (!['x64', 'arm64'].includes(architecture)) throw new Error('Unsupported release architecture');
    return `native-pwsh-${release.tag}-windows-${architecture}.zip`;
}

function validatePackage(directory, release, revision, architecture) {
    archiveName(release, architecture);
    if (!/^[a-f0-9]{40,64}$/.test(revision)) throw new Error('Exact qualified revision required');
    const read = name => {
        const file = path.join(directory, name);
        if (!fs.lstatSync(file).isFile()) throw new Error(`Not a regular package file: ${name}`);
        return fs.readFileSync(file);
    };
    const identity = JSON.parse(read('build-identity.json'));
    if (identity.schema !== 'native-pwsh-local-package-v1' || identity.version !== release.version
        || identity.revision !== revision || identity.platform !== 'win32' || identity.architecture !== architecture)
        throw new Error('Downloaded package version, platform or qualified revision differs');
    const editor = identity.interactiveComponent;
    if (identity.executable !== 'native-pwsh.exe' || editor?.file !== 'native_pwsh_repl.dll'
        || editor.interface !== 'native_pwsh_editor_v2')
        throw new Error('Qualified package is missing the matching editor interface');
    for (const [file, hash] of [[identity.executable, identity.sha256], [editor.file, editor.sha256]]) {
        const bytes=read(file);
        const actual = crypto.createHash('sha256').update(bytes).digest('hex');
        if (!/^[a-f0-9]{64}$/i.test(hash) || actual !== hash.toLowerCase())
            throw new Error(`Qualified component hash differs: ${file}`);
        const pe=bytes.length>=64 && bytes.readUInt16LE(0)===0x5a4d ? bytes.readUInt32LE(0x3c) : -1;
        if (pe<0 || pe+6>bytes.length || bytes.readUInt32LE(pe)!==0x4550
            || bytes.readUInt16LE(pe+4)!==(architecture==='arm64'?0xaa64:0x8664))
            throw new Error(`Qualified component architecture differs: ${file}`);
    }
    for (const file of ['LICENSE.txt', 'Cargo.lock', 'README.md', 'coverage.json', 'benchmark-viewer.html']) read(file);
    const notices = JSON.parse(read('third-party-notices.json'));
    if (!Array.isArray(notices) || notices.length === 0) throw new Error('Dependency notices are missing');
    for (const notice of notices) {
        if (typeof notice.name !== 'string' || typeof notice.version !== 'string'
            || !/^[A-Za-z0-9_-]+$/.test(notice.name) || !/^[0-9A-Za-z.+-]+$/.test(notice.version)
            || !Array.isArray(notice.files) || notice.files.length === 0)
            throw new Error('Malformed dependency notice inventory');
        for (const file of notice.files) {
            if (typeof file !== 'string' || /[\\/:]/.test(file) || file === '.' || file === '..')
                throw new Error('Unsafe dependency notice filename');
            read(path.join('third-party', `${notice.name}-${notice.version}`, file));
        }
    }
    return identity;
}

if (require.main === module) {
    try {
        const [tag, directory, revision, architecture, ...extra] = process.argv.slice(2);
        if (extra.length || !tag || (directory ? !revision || !architecture : revision || architecture))
            throw new Error('Usage: node tools\\prepare-release.cjs <vSemVer> [qualified-package exact-revision x64|arm64]');
        const release = releaseVersion(tag, fs.readFileSync(path.join(ROOT, 'Cargo.toml'), 'utf8'),
            fs.readFileSync(path.join(ROOT, 'repl', 'Cargo.toml'), 'utf8'));
        if (directory) validatePackage(path.resolve(directory), release, revision, architecture);
        if (process.env.GITHUB_OUTPUT) {
            fs.appendFileSync(process.env.GITHUB_OUTPUT,
                `version=${release.version}\nprerelease=${release.prerelease}\n`);
        }
        console.log(JSON.stringify(release));
    } catch (error) {
        console.error(error.message);
        process.exitCode = 1;
    }
}

module.exports = { packageVersion, releaseVersion, archiveName, validatePackage };
