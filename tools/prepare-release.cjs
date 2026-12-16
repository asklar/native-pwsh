// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const ROOT = path.resolve(__dirname, '..');
const { PACKAGE_FILES } = require('./package-release.cjs');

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
    const files=fs.readdirSync(directory);
    if (files.length!==PACKAGE_FILES.length || files.some(file=>!PACKAGE_FILES.includes(file)))
        throw new Error('Release package must contain exactly the five runtime files');
    if (identity.schema !== 'native-pwsh-local-package-v2' || identity.version !== release.version
        || identity.revision !== revision || identity.platform !== 'win32' || identity.architecture !== architecture)
        throw new Error('Downloaded package version, platform or qualified revision differs');
    const editor = identity.interactiveComponent;
    if (identity.executable !== 'native-pwsh.exe' || editor?.file !== 'native_pwsh_repl.dll'
        || editor.interface !== 'native_pwsh_editor_v3')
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
    read('README.md');
    const license=read('LICENSE.txt'),bundle=identity.licenses;
    const digest=bytes=>crypto.createHash('sha256').update(bytes).digest('hex');
    if (!bundle || bundle.file!=='LICENSE.txt' || digest(license)!==bundle.sha256
        || !Array.isArray(bundle.dependencies) || bundle.dependencies.length===0
        || !Array.isArray(identity.notices) || identity.notices.length!==1 || identity.notices[0]!=='LICENSE.txt')
        throw new Error('Consolidated dependency license inventory is missing or changed');
    function segment(record) {
        if (!record || !Number.isSafeInteger(record.offset) || record.offset<0
            || !Number.isSafeInteger(record.bytes) || record.bytes<1
            || record.offset>license.length-record.bytes
            || digest(license.subarray(record.offset,record.offset+record.bytes))!==record.sha256)
            throw new Error('An embedded project or dependency notice differs from its source');
    }
    segment(bundle.project);
    for (const dependency of bundle.dependencies) {
        if (typeof dependency.name!=='string' || !/^[A-Za-z0-9_-]+$/.test(dependency.name)
            || typeof dependency.version!=='string' || !/^[0-9A-Za-z.+-]+$/.test(dependency.version)
            || !Array.isArray(dependency.notices) || dependency.notices.length===0)
            throw new Error('Malformed embedded dependency notices');
        dependency.notices.forEach(segment);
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
