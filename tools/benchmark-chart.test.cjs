// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
const path=require('node:path');
const fs=require('node:fs');
const {FILES,measurements,render}=require('./benchmark-chart.cjs');
function fixture(){
    return {
        [FILES.full]:{failedCases:0,provenance:{inputsUnchanged:true},requestedIterationsPerBackend:20,cases:
            ['arrays-index-count','json-object-property','gci-name','fallback-dotnet-once'].map((id,i)=>({
                id,status:'passed',expectedEngineRoute:i===3?'fallback':'native',
                engine:{samples:20,medianLaunchToCompletionMs:10+i},pwsh:{samples:20,medianLaunchToCompletionMs:100+i}}))},
        [FILES.version]:{allExactOutputsMatched:true,inputHashesUnchanged:true,results:{native:{samples:96,medianMs:2},pwsh:{samples:96,medianMs:80}}},
        [FILES.external]:{allExactOutputsMatched:true,inputHashesUnchanged:true,results:{native:{samples:72,medianMs:20},pwsh:{samples:72,medianMs:120}}},
    };
}
test('chart uses paired per-command medians, preserves differing sample counts and includes fallback',()=>{
    const data=fixture(),rows=measurements(file=>JSON.stringify(data[path.basename(file)]));
    assert.deepEqual(rows.map(r=>r.samples),[96,20,20,20,72,20]);
    assert.equal(rows[1].native,10);assert.equal(rows[5].pwsh,103);
    assert.equal(rows[5].case,'fallback-dotnet-once');
    const svg=render(rows);
    for(const text of ['96 runs','72 runs','20 runs','not an overall workload score','role="img"'])assert.ok(svg.includes(text));
    assert.ok(!svg.includes('<script'));
    assert.ok(render([{label:'<unsafe & label>',native:1,pwsh:2,samples:20}]).includes('&lt;unsafe &amp; label&gt;'));
});
test('missing, failed, unequal or absent measurements cannot produce a chart',()=>{
    for(const mutate of [
        d=>{d[FILES.full].failedCases=1;},d=>{d[FILES.full].cases.pop();},
        d=>{d[FILES.full].cases[0].engine.samples=1;},
        d=>{d[FILES.version].results.native.medianMs=null;},
        d=>{d[FILES.external].results.pwsh.samples=71;},
        d=>{d[FILES.version].inputHashesUnchanged=false;},
    ]){
        const data=fixture();mutate(data);
        assert.throws(()=>measurements(file=>JSON.stringify(data[path.basename(file)])));
    }
});
test('committed SVG is regenerated exactly from the retained benchmark data',()=>{
    const expected=render(measurements());
    assert.equal(fs.readFileSync(path.join(__dirname,'..','benchmarks','launch-comparison.svg'),'utf8').replace(/\r\n/g,'\n'),expected);
});
