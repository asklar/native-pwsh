// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const os=require('node:os');
const crypto=require('node:crypto');
const {packageVersion,releaseVersion,archiveName,validatePackage}=require('./prepare-release.cjs');
const revision='a'.repeat(40);
const manifest=version=>`[package]\nname="fixture"\nversion="${version}"\n\n[dependencies]\n`;
const hash=bytes=>crypto.createHash('sha256').update(bytes).digest('hex');
function fixture(architecture) {
    const root=fs.mkdtempSync(path.join(os.tmpdir(),'native-pwsh-release-test-'));
    const pe=Buffer.alloc(128);pe.writeUInt16LE(0x5a4d,0);pe.writeUInt32LE(64,0x3c);
    pe.writeUInt32LE(0x4550,64);pe.writeUInt16LE(architecture==='arm64'?0xaa64:0x8664,68);
    const license=Buffer.from('fixture project license\nfixture dependency notice');
    const projectBytes=Buffer.byteLength('fixture project license');
    const dependencyBytes=Buffer.byteLength('fixture dependency notice');
    const notices=[{name:'fixture-dependency',version:'1.0.0',notices:[
        {name:'LICENSE-MIT',offset:projectBytes+1,bytes:dependencyBytes,sha256:hash(license.subarray(projectBytes+1))}]}];
    const identity={schema:'native-pwsh-local-package-v2',version:'0.1.0',revision,platform:'win32',architecture,
        executable:'native-pwsh.exe',sha256:hash(pe),
        interactiveComponent:{file:'native_pwsh_repl.dll',sha256:hash(pe),interface:'native_pwsh_editor_v2'},
        notices:['LICENSE.txt'],licenses:{file:'LICENSE.txt',sha256:hash(license),
            project:{offset:0,bytes:projectBytes,sha256:hash(license.subarray(0,projectBytes))},dependencies:notices}};
    for(const name of ['native-pwsh.exe','native_pwsh_repl.dll'])fs.writeFileSync(path.join(root,name),pe);
    fs.writeFileSync(path.join(root,'README.md'),'fixed fixture');
    fs.writeFileSync(path.join(root,'LICENSE.txt'),license);
    fs.writeFileSync(path.join(root,'build-identity.json'),JSON.stringify(identity));
    return {root,identity,notices,cleanup:()=>fs.rmSync(root,{recursive:true})};
}
test('release tags match both manifest versions and distinguish preview from stable',()=>{
    assert.equal(packageVersion(manifest('0.1.0')),'0.1.0');
    assert.equal(packageVersion(manifest('0.1.0').replace(/\n/g,'\r\n')),'0.1.0');
    for(const version of ['0.1.0','1.2.3-preview.1','1.2.3+build.2']){
        const release=releaseVersion('v'+version,manifest(version),manifest(version));
        assert.equal(release.version,version);assert.equal(release.prerelease,version.includes('-'));
        for(const arch of ['x64','arm64'])assert.equal(archiveName(release,arch),`native-pwsh-v${version}-windows-${arch}.zip`);
    }
    for(const tag of ['0.1.0','v01.1.0','v1.0.0-01','v1.0','v1.0.0;echo bad','v0.1.0\n'])
        assert.throws(()=>releaseVersion(tag,manifest('0.1.0'),manifest('0.1.0')),/semantic version|match both/);
    assert.throws(()=>releaseVersion('v0.1.0',manifest('0.2.0'),manifest('0.1.0')),/match both/);
    assert.throws(()=>releaseVersion('v0.1.0',manifest('0.1.0'),manifest('0.2.0')),/match both/);
    assert.throws(()=>packageVersion('[dependencies]\nversion="not a package"'),/Missing/);
    assert.throws(()=>archiveName({tag:'v0.1.0'},'x86'),/Unsupported/);
});
test('both native architectures require exact revision, component hashes, interface and notices',()=>{
    for(const architecture of ['x64','arm64']){
        const f=fixture(architecture);
        try{
            const release=releaseVersion('v0.1.0',manifest('0.1.0'),manifest('0.1.0'));
            assert.equal(validatePackage(f.root,release,revision,architecture).architecture,architecture);
            assert.throws(()=>validatePackage(f.root,release,revision,architecture==='x64'?'arm64':'x64'),/differs/);
            assert.throws(()=>validatePackage(f.root,release,'b'.repeat(40),architecture),/differs/);
            fs.appendFileSync(path.join(f.root,'native_pwsh_repl.dll'),'tampered');
            assert.throws(()=>validatePackage(f.root,release,revision,architecture),/hash differs/);
        }finally{f.cleanup();}
    }
});
test('wrong machine type cannot be relabelled as another architecture even with matching hashes',()=>{
    const f=fixture('x64');
    try{
        f.identity.architecture='arm64';
        fs.writeFileSync(path.join(f.root,'build-identity.json'),JSON.stringify(f.identity));
        assert.throws(()=>validatePackage(f.root,{version:'0.1.0',tag:'v0.1.0'},revision,'arm64'),/architecture differs/);
    }finally{f.cleanup();}
});
test('missing files, legacy editor APIs, extra files and changed or omitted license segments fail closed',()=>{
    for(const mutation of ['license','license-bytes','interface','notice','segment','out-of-bounds','revision','extra','directory']){
        const f=fixture('x64');
        try{
            if(mutation==='license')fs.unlinkSync(path.join(f.root,'LICENSE.txt'));
            if(mutation==='license-bytes')fs.appendFileSync(path.join(f.root,'LICENSE.txt'),'changed');
            if(mutation==='interface'){f.identity.interactiveComponent.interface='native_pwsh_repl_v1';fs.writeFileSync(path.join(f.root,'build-identity.json'),JSON.stringify(f.identity));}
            if(mutation==='notice'){f.identity.licenses.dependencies=[];fs.writeFileSync(path.join(f.root,'build-identity.json'),JSON.stringify(f.identity));}
            if(mutation==='segment'){f.notices[0].notices[0].offset=0;fs.writeFileSync(path.join(f.root,'build-identity.json'),JSON.stringify(f.identity));}
            if(mutation==='out-of-bounds'){f.notices[0].notices[0].bytes=Number.MAX_SAFE_INTEGER;fs.writeFileSync(path.join(f.root,'build-identity.json'),JSON.stringify(f.identity));}
            if(mutation==='extra')fs.writeFileSync(path.join(f.root,'unwanted.txt'),'extra');
            if(mutation==='directory')fs.mkdirSync(path.join(f.root,'unwanted'));
            assert.throws(()=>validatePackage(f.root,{version:'0.1.0',tag:'v0.1.0'},mutation==='revision'?'short':revision,'x64'));
        }finally{f.cleanup();}
    }
});
test('publishing waits for both architecture qualification and has narrowly scoped write permissions',()=>{
    const workflow=fs.readFileSync(path.join(__dirname,'..','.github','workflows','release.yml'),'utf8');
    const qualification=fs.readFileSync(path.join(__dirname,'..','.github','workflows','windows.yml'),'utf8');
    assert.match(workflow,/tags: \["v\*"\]/);
    assert.match(workflow,/needs: \[version, qualify\]/);
    assert.match(workflow,/uses: \.\/\.github\/workflows\/windows\.yml/);
    assert.equal((workflow.match(/contents: write/g)||[]).length,1);
    assert.match(workflow,/--verify-tag/);assert.match(workflow,/--prerelease/);
    assert.match(workflow,/'--draft'/);
    assert.match(workflow,/gh release edit \$env:RELEASE_TAG --draft=false/);
    assert.ok(workflow.indexOf('gh @arguments')<workflow.indexOf('gh release edit'));
    assert.doesNotMatch(workflow,/--clobber|release delete|continue-on-error|secrets: inherit/);
    assert.match(workflow,/'x64', 'arm64'/);assert.match(workflow,/Get-FileHash/);
    assert.match(qualification,/workflow_call:/);assert.match(qualification,/runner: windows-11-arm/);
    assert.match(qualification,/1\.100\.0-aarch64-pc-windows-msvc/);
    for(const line of workflow.split('\n').filter(line=>line.includes('uses: actions/')))assert.match(line,/@[a-f0-9]{40}\b/);
});
