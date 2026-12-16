// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';
const fs=require('node:fs');
const path=require('node:path');
const ROOT=path.resolve(__dirname,'..');
const FILES={
    full:'windows-x64-7538d0a-warm-20.json',
    version:'windows-x64-39be316-version-launch.json',
    external:'windows-x64-7538d0a-whoami.json',
};
function measurements(read=file=>fs.readFileSync(file,'utf8')) {
    const data=Object.fromEntries(Object.entries(FILES).map(([id,file])=>[id,JSON.parse(read(path.join(ROOT,'benchmarks',file)))]));
    if(data.full.failedCases!==0 || !data.full.provenance?.inputsUnchanged
        || !data.version.allExactOutputsMatched || !data.external.allExactOutputsMatched
        || !data.version.inputHashesUnchanged || !data.external.inputHashesUnchanged)
        throw new Error('Chart requires completed successful benchmark comparisons');
    function row(label,group,id,route) {
        let native,pwsh,samples;
        if(group==='full') {
            const c=data.full.cases.find(c=>c.id===id);
            if(!c || c.status!=='passed' || c.expectedEngineRoute!==route
                || c.engine.samples!==c.pwsh.samples || c.engine.samples!==data.full.requestedIterationsPerBackend)
                throw new Error('Chart case is missing, failed or has unequal samples');
            native=c.engine.medianLaunchToCompletionMs;pwsh=c.pwsh.medianLaunchToCompletionMs;samples=c.engine.samples;
        }else{
            const r=data[group].results;
            if(r.native.samples!==r.pwsh.samples)throw new Error('Unequal chart samples');
            native=r.native.medianMs;pwsh=r.pwsh.medianMs;samples=r.native.samples;
        }
        if(![native,pwsh].every(n=>Number.isFinite(n)&&n>0) || !Number.isSafeInteger(samples)||samples<1)
            throw new Error('Chart requires real finite measurements and sample counts');
        return {label,native,pwsh,samples,source:FILES[group],case:id};
    }
    return [
        row('Print version and exit','version','-Version'),
        row('Arrays: index and count','full','arrays-index-count','native'),
        row('JSON: parse and property','full','json-object-property','native'),
        row('List fixture file names','full','gci-name','native'),
        row('External command: whoami','external','whoami.exe'),
        row('Unsupported .NET call (fallback)','full','fallback-dotnet-once','fallback'),
    ];
}
const escape=value=>String(value).replace(/[&<>"']/g,ch=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&apos;'}[ch]));
function render(rows) {
    const left=330,width=680,maximum=Math.ceil(Math.max(...rows.flatMap(r=>[r.native,r.pwsh]))/100)*100;
    const elements=[
        '<svg xmlns="http://www.w3.org/2000/svg" width="1120" height="760" viewBox="0 0 1120 760" role="img" aria-labelledby="title description">',
        '<title id="title">native-pwsh versus PowerShell: median launch-through-completion time</title>',
        `<desc id="description">${escape(rows.map(r=>`${r.label}: native-pwsh ${r.native.toFixed(1)} ms, PowerShell ${r.pwsh.toFixed(1)} ms, ${r.samples} samples each`).join('. '))}. Different fixed Windows x64 runs; not an overall workload score.</desc>`,
        '<rect width="1120" height="760" fill="#ffffff"/>',
        '<g font-family="Segoe UI, Arial, sans-serif" fill="#24292f">',
        '<text x="24" y="34" font-size="24" font-weight="600">native-pwsh vs PowerShell</text>',
        '<text x="24" y="60" font-size="15">Time to launch and finish a command · median milliseconds · lower is better</text>',
        '<rect x="720" y="26" width="18" height="14" fill="#238636"/><text x="746" y="39" font-size="14">native-pwsh</text>',
        '<rect x="880" y="26" width="18" height="14" fill="#0969da"/><text x="906" y="39" font-size="14">PowerShell 7.7.1</text>',
    ];
    for(let n=0;n<=maximum;n+=100){
        const x=left+n/maximum*width;
        elements.push(`<line x1="${x}" x2="${x}" y1="112" y2="658" stroke="#d8dee4"/>`,
            `<text x="${x}" y="102" text-anchor="middle" font-size="12" fill="#57606a">${n}</text>`);
    }
    rows.forEach((r,index)=>{
        const y=130+index*90;
        elements.push(`<text x="24" y="${y+16}" font-size="15" font-weight="600">${escape(r.label)}</text>`,
            `<text x="24" y="${y+37}" font-size="13" fill="#57606a">${r.samples} runs per program</text>`);
        for(const [offset,key,color] of [[0,'native','#238636'],[27,'pwsh','#0969da']]){
            const bar=r[key]/maximum*width;
            elements.push(`<rect x="${left}" y="${y+offset}" width="${bar.toFixed(3)}" height="19" rx="2" fill="${color}"/>`,
                `<text x="${(left+bar+6).toFixed(3)}" y="${y+offset+15}" font-size="13">${r[key].toFixed(1)}</text>`);
        }
    });
    elements.push('<text x="24" y="699" font-size="13" fill="#57606a">Separate fixed Windows x64 runs; sample counts are shown. Other shared-host activity was uncontrolled.</text>',
        '<text x="24" y="720" font-size="13" fill="#57606a">Includes process launch, captured output and exit. Fixture setup is excluded. Version-only does not execute the engine.</text>',
        '<text x="24" y="741" font-size="13" fill="#57606a">Version build: 39be316; other rows: 7538d0a. Selected examples, including fallback—not an overall workload score.</text>',
        '</g></svg>');
    return elements.join('\n')+'\n';
}
if(require.main===module){
    try{
        if(process.argv.length!==2)throw new Error('Usage: node tools\\benchmark-chart.cjs');
        fs.writeFileSync(path.join(ROOT,'benchmarks','launch-comparison.svg'),render(measurements()));
    }catch(error){console.error(error.message);process.exitCode=1;}
}
module.exports={FILES,measurements,render};
