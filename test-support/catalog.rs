// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Fixed, synthetic differential workloads shared by integration tests and benchmarks.
//! Unproven domains remain explicit frontend admission limitations, not native
//! coverage. Ordering uses the shared pinned ICU profile; regex is bounded ASCII.
//! Singleton hashtables avoid PowerShell's unspecified multi-key display order.
//! Each launch gets a newly created directory instance at the same absolute path.
//! Timings include suspended-child job containment/direct-thread resume and exit
//! observation, not just uninstrumented executable startup. Child temp paths are
//! owned; the module-analysis cache uses the Windows NUL device, so persistent
//! PowerShell module-cache reuse is deliberately not measured.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, FileTimes, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExpectedRoute {
    Native,
    Fallback,
}

#[derive(Clone, Copy, Debug)]
pub struct Case {
    pub id: &'static str,
    pub feature: &'static str,
    pub source: &'static str,
    pub route: ExpectedRoute,
    pub stdin: Option<&'static [u8]>,
    pub invocation: Option<&'static [&'static str]>,
}

macro_rules! native {
    ($id:literal, $feature:literal, $source:literal) => {
        Case {
            id: $id,
            feature: $feature,
            source: $source,
            route: ExpectedRoute::Native,
            stdin: None,
            invocation: if $id.as_bytes().len() >= 5
                && $id.as_bytes()[0] == b'j'
                && $id.as_bytes()[1] == b's'
                && $id.as_bytes()[2] == b'o'
                && $id.as_bytes()[3] == b'n'
                && $id.as_bytes()[4] == b'-'
            {
                Some(&["-NoLogo", "-nop", "-noni", "-Command", $source])
            } else {
                None
            },
        }
    };
}

macro_rules! fallback {
    ($id:literal, $feature:literal, $source:literal) => {
        Case {
            id: $id,
            feature: $feature,
            source: $source,
            route: ExpectedRoute::Fallback,
            stdin: None,
            invocation: None,
        }
    };
}

macro_rules! cli {
    ($id:literal, $source:literal, $route:ident, [$($argument:literal),* $(,)?]) => {
        Case {
            id: $id,
            feature: "invocation:pwsh-options",
            source: $source,
            route: ExpectedRoute::$route,
            stdin: None,
            invocation: Some(&[$($argument),*]),
        }
    };
}

macro_rules! filesystem_case {
    ($route:ident, $id:literal, $feature:literal, $source:literal) => {
        Case {
            id: $id,
            feature: $feature,
            source: $source,
            route: ExpectedRoute::$route,
            stdin: None,
            invocation: Some(&["-nop", "-noni", "-Command", $source]),
        }
    };
}

macro_rules! grammar {
    ($id:literal, $route:ident, $source:literal) => {
        Case {
            id: $id,
            feature: "language:grammar-boundaries",
            source: $source,
            route: ExpectedRoute::$route,
            stdin: None,
            invocation: Some(&["-NoLogo", "-nop", "-noni", "-Command", $source]),
        }
    };
}

pub fn cases() -> &'static [Case] {
    const CASES: &[Case] = &[
        native!("v1-cross-integer-adapters", "integration:v1", "$a=ConvertFrom-Json '[1,2]' -NoEnumerate; $a.Count -is [int]; $a.LongLength -is [long]; $h=ConvertFrom-Json '{\"Name\":\"x\"}' -AsHashtable; $h.Count -is [int]; $d=ConvertFrom-Json '\"2026-01-02T03:04:05Z\"'; $d.Year -is [int]; $d.Ticks -is [long]; $b=ConvertFrom-Json '18446744073709551616'; $b.Sign -is [int]"),
        native!("v1-cross-config-function-warning", "integration:v1", "function Read-Config { Get-Content 'config.json' -Raw | ConvertFrom-Json }; Set-Content 'config.json' '{\"outer\":{\"inner\":{\"value\":7}}}' -NoNewline; $data=Read-Config; $data.outer.inner.value; $json=$data | ConvertTo-Json -Depth 0 -Compress; $json; 'after'"),
        native!("v1-cross-files-function-projection", "integration:v1", "function Read-Names { param($path) Get-ChildItem -LiteralPath $path -File | Sort-Object Name | Select-Object @{Name='Label';Expression={$_.Name}} }; Read-Names '.' | Select-Object -ExpandProperty Label"),
        native!("v1-cross-projection-schema-subset", "integration:v1", "function Read-Names { Get-ChildItem -File | Select-Object @{Name='Label';Expression={$_.Name}},@{Name='Size';Expression={$_.Length}} }; Read-Names | Select-Object label | Select-Object -ExpandProperty Label"),
        fallback!("v1-cross-projection-missing-field", "integration:v1", "function Read-Names { Get-ChildItem -File | Select-Object @{Name='Label';Expression={$_.Name}} }; 'once' >> 'trace.txt'; Read-Names | Select-Object -ExpandProperty Missing"),
        native!("v1-cross-location-content-search", "integration:v1", "Set-Location 's?c'; Get-Content -LiteralPath 'module.txt' | Select-String 'synthetic' -Raw; Get-Location | Select-Object -ExpandProperty Path"),
        fallback!("v1-cross-empty-pipe-function", "integration:v1", "function Unused { if ($false) { Write-Output 'ready' |; Select-Object -First 1 } }; 'once' >> 'trace.txt'; 'after'"),
        native!("source-lines-filter-first", "streams:source-v1", "Get-Content -LiteralPath 'data\\lines.txt' | Where-Object { $_ } | ForEach-Object { $_ } | Select-Object -First 1; $?"),
        native!("source-lines-redirect", "streams:source-v1", "Get-Content -LiteralPath 'data\\lines.txt' | Select-Object -First 2 > 'prefix.txt'; Get-Content 'prefix.txt' -Raw"),
        native!("source-lines-totalcount", "streams:source-v1", "Get-Content -LiteralPath 'data\\lines.txt' -TotalCount 1 | ForEach-Object { $_ }"),
        native!("source-lines-zero", "streams:source-v1", "Get-Content -LiteralPath 'data\\lines.txt' -TotalCount 0 | Select-Object -First 0; $?; 'done'"),
        native!("source-lines-capture", "streams:source-v1", "$lines=Get-Content -LiteralPath 'data\\lines.txt' | ForEach-Object { $_ } | Select-Object -First 2; $lines"),
        native!("source-lines-empty", "streams:source-v1", "Get-Content 'empty.txt' | Select-Object -First 1; $?; 'done'"),
        native!("source-lines-paths", "streams:source-v1", "Get-Content -LiteralPath 'data\\lines.txt','empty.txt' -TotalCount 1 | ForEach-Object { $_ }"),
        native!("source-lines-missing-later", "streams:source-v1", "Get-Content -LiteralPath 'data\\lines.txt','missing.txt' | Select-Object -First 1"),
        native!("source-lines-directory-later", "streams:source-v1", "Get-Content -LiteralPath 'data\\lines.txt','subdir' | Select-Object -First 1"),
        native!("source-lines-zero-missing", "streams:source-v1", "Get-Content -LiteralPath 'missing.txt' -TotalCount 0; $?"),
        fallback!("source-lines-effectful-first", "streams:source-v1", "'once' >> 'trace.txt'; Get-Content -LiteralPath 'data\\lines.txt' | ForEach-Object { $_; 'unreachable' >> 'trace.txt' } | Select-Object -First 1"),
        native!("stats-unsigned-line-arithmetic", "statistics:v1", "$m='a' | Select-String 'a'; $n=$m.LineNumber + 1; $n; $n -is [ulong]; $z=$m.LineNumber - 1; $z; $z -is [ulong]; $d=$m.LineNumber - 2; $d; $d -is [double]; $negative=-$m.LineNumber; $negative -is [double]"),
        fallback!("stats-unknown-clr-boundary", "statistics:v1", "'once' >> 'trace.txt'; 1 -is [decimal]"),
        native!("search-runtime-unicode-regex", "search:v1", "Set-Content 'search.txt' @('雪 alpha','雪 ALPHA','雪 beta'); Get-Content 'search.txt' | Select-String 'alpha|beta' -Raw"),
        native!("search-direct-unicode-file", "search:v1", "Set-Content 'search.txt' @('雪 alpha','雪 ALPHA','雪 beta'); Select-String '^雪' 'search.txt' -Raw"),
        native!("search-simple-cjk", "search:v1", "Set-Content 'search.txt' @('雪 alpha','雪 beta'); Select-String '雪' 'search.txt' -SimpleMatch -Raw"),
        native!("search-sensitive-unicode", "search:v1", "Set-Content 'search.txt' @('雪 ALPHA','雪 alpha'); Select-String 'alpha' 'search.txt' -CaseSensitive -Raw"),
        native!("search-capture-state", "search:v1", "'seed' -match '(seed)'; '雪 alpha' | Select-String '(?<Word>alpha)' -Raw; $Matches[1]"),
        native!("search-cjk-quantifier", "search:v1", "'雪雪 alpha' | Select-String '^雪+'"),
        native!("search-utf16-file", "search:v1", "Set-Content 'search.txt' @('雪 alpha','雪 beta') -Encoding Unicode; Select-String 'alpha' 'search.txt' -Encoding Unicode -Raw"),
        native!("search-after-location", "search:v1", "Set-Content 'subdir\\search.txt' '雪 alpha'; Set-Location 'subdir'; Select-String 'alpha' 'search.txt' -Raw"),
        native!("search-unicode-prefix-spans", "search:v1", "'😀 alpha','café alpha','ａｌｐｈａ' | Select-String 'alpha'"),
        fallback!("search-unicode-culture-boundary", "search:v1", "'once' >> 'trace.txt'; 'İ' | Select-String 'i'"),
        fallback!("search-unicode-dot-boundary", "search:v1", "'once' >> 'trace.txt'; '雪' | Select-String '.'"),
        fallback!("search-simple-culture-boundary", "search:v1", "'once' >> 'trace.txt'; 'café' | Select-String 'é' -SimpleMatch"),
        fallback!("search-missing-path-binding", "search:v1", "'once' >> 'trace.txt'; Select-String 'alpha'"),
        native!("stats-count-integer-type", "statistics:v1", "$m=1,2 | Measure-Object -AllStats; $m.Count -is [int]; $m.Count -is [long]; $m.Count -is [double]"),
        native!("stats-zero-type-provenance", "statistics:v1", "$m=@() | Measure-Object -Sum -Average; $m.Count -is [int]; $m.Sum -is [double]; $m.Average -is [double]; 0 -is [int]; $j=ConvertFrom-Json '0'; $j -is [long]; $j -is [int]; $f=Get-Item 'empty.txt'; $f.Length -is [long]; $f.Length -is [int]"),
        native!("stats-runtime-count-provenance", "statistics:v1", "$m=Get-ChildItem -File | Measure-Object Length -Sum -Average; $m.Count -is [int]; $m.Count -is [long]; $m.Sum -is [double]; $m.Average -is [double]"),
        native!("stats-count-adapter-types", "statistics:v1", "'abc'.Length -is [int]; @(1,2).Count -is [int]; @{X=1}.Count -is [int]"),
        native!("stats-match-line-type", "statistics:v1", "$m='a' | Select-String 'a'; $m.LineNumber -is [ulong]; $m.LineNumber -is [int]; $m.LineNumber -is [long]"),
        native!("stats-integer-promotion", "statistics:v1", "$x=2147483647 + 1; $x -is [double]; $x -is [long]; $j=ConvertFrom-Json '7'; ($j + 1) -is [long]; (1 + 2) -is [int]"),
        native!("stats-integer-negative-boundary", "statistics:v1", "$x=-2147483648; $x -is [int]; (-$x) -is [double]; -2147483649 -is [long]"),
        native!("stats-capture-integer-key-type", "statistics:v1", "'ab' -match '(a)(b)'; $Matches[1]; $n=ConvertFrom-Json '1'; $Matches[$n]; 'done'"),
        native!("stats-fractional-literals", "statistics:v1", "1.5,2.25 | Measure-Object -AllStats"),
        native!("stats-fractional-average", "statistics:v1", "1,2 | Measure-Object -Average | Select-Object -ExpandProperty Average"),
        native!("stats-numeric-strings", "statistics:v1", "'1.5','2.25','1e2' | Measure-Object -AllStats"),
        native!("stats-numeric-text-forms", "statistics:v1", "'0x10','1,000','' | Measure-Object -AllStats"),
        native!("stats-zero-input", "statistics:v1", "@() | Measure-Object -AllStats"),
        native!("stats-single-input", "statistics:v1", "1.25 | Measure-Object -AllStats"),
        native!("stats-null-order", "statistics:v1", "@(@{X=2},@{X=$null}) | Measure-Object X -AllStats; @(@{X=$null},@{X=2}) | Measure-Object X -AllStats"),
        native!("stats-double-fields", "statistics:v1", "$m=1.5,2.25 | Measure-Object -AllStats; $m.Sum -is [double]; $m.Average -is [double]; $m.Minimum -is [double]; $m.Maximum -is [double]; $m.StandardDeviation -is [double]; $m.Sum -is [int]; $m.Sum -is [long]"),
        native!("stats-runtime-field-types", "statistics:v1", "$m=Get-ChildItem -File | Measure-Object Length -Sum -Average; $m.Sum -is [double]; $m.Average -is [double]; $m.Sum"),
        native!("stats-function-files", "statistics:v1", "function Files { Get-ChildItem -File }; Files | Measure-Object Length -AllStats"),
        native!("stats-function-content-sort", "statistics:v1", "function Lines { Get-Content 'data\\lines.txt' }; Lines | Sort-Object"),
        native!("stats-function-calculated", "statistics:v1", "function Files { Get-ChildItem -File }; Files | Select-Object @{Name='Title';Expression={$_.Name}}"),
        native!("stats-function-average", "statistics:v1", "function Lengths { Get-ChildItem -File | ForEach-Object {$_.Length} }; Lengths | Measure-Object -Average"),
        native!("stats-float-sort", "statistics:v1", "1.5,2,-1.25,0.0 | Sort-Object"),
        native!("stats-runtime-float-calculation", "statistics:v1", "Get-Content 'data\\lines.txt' | Select-Object @{Name='Adjusted';Expression={$_.Length + 0.5}}"),
        native!("stats-scientific-literals", "statistics:v1", "1e+2,1e-2,.5,-2.25 | Measure-Object -Sum -Average"),
        native!("stats-large-sum", "statistics:v1", "2147483647,1 | Measure-Object -AllStats"),
        native!("stats-float-display-precision", "statistics:v1", "1.2345678901234567; ConvertFrom-Json '1.2345678901234567'; 1e16; ConvertTo-Json -InputObject 1.2345678901234567 -Compress"),
        fallback!("stats-overflow-domain", "statistics:v1", "'once' >> 'trace.txt'; 1e308,1e308 | Measure-Object -Sum"),
        fallback!("stats-invalid-known", "statistics:v1", "'once' >> 'trace.txt'; 'notnumeric' | Measure-Object -Sum"),
        native!("streams-filter-map-first", "streams:v1", "1,2,3 | Where-Object { $_ -gt 1 } | ForEach-Object { $_ + 2 } | Select-Object -First 1; $?"),
        native!("streams-write-output-first", "streams:v1", "1,2,3 | ForEach-Object { Write-Output $_ } | Select-Object -First 1"),
        native!("streams-interpolation-first", "streams:v1", "'a','b' | ForEach-Object { \"item:$_\" } | Select-Object -First 1"),
        native!("streams-nested-first", "streams:v1", "1,2,3 | ForEach-Object { $_,$_ } | Select-Object -First 3 | Where-Object { $true } | Select-Object -First 1"),
        native!("streams-noenumerate", "streams:v1", "Write-Output -NoEnumerate @(1,2) | Select-Object -First 1 | ForEach-Object { $_ }"),
        native!("streams-expand-first", "streams:v1", "1,2,3 | ForEach-Object { $_,$_ } | Select-Object -First 3"),
        native!("streams-first-zero", "streams:v1", "1,2,3 | ForEach-Object { $_ } | Select-Object -First 0; $?; 'done'"),
        native!("streams-first-downstream", "streams:v1", "1,2,3 | Select-Object -First 1 | ForEach-Object { 'once' >> 'trace.txt'; $_ }"),
        native!("streams-callback-order", "streams:v1", "1,2 | ForEach-Object { 'up' >> 'trace.txt'; $_ } | ForEach-Object { 'down' >> 'trace.txt'; $_ }"),
        native!("streams-file-table", "streams:v1", "'aaa','b' | Select-Object Length > 'rows.txt'; Get-Content 'rows.txt' -Raw"),
        native!("streams-capture-table", "streams:v1", "$rows='aaa','b' | Select-Object Length; $rows"),
        native!("streams-error-continue", "streams:v1", "1,2 | ForEach-Object { Write-Error 'catalog boom'; $_ } | ForEach-Object { $_ }; $?"),
        native!("streams-error-file", "streams:v1", "1,2 | ForEach-Object { Write-Error 'catalog boom'; $_ } | ForEach-Object { $_ } 2> 'errors.txt'; $?; Get-Content 'errors.txt' -Raw"),
        native!("streams-stop-no-replay", "streams:v1", "'once' >> 'trace.txt'; 1,2 | ForEach-Object { $_; Write-Error 'catalog boom' -ErrorAction Stop } | ForEach-Object { $_ }; 'unreachable' >> 'trace.txt'"),
        native!("streams-exit", "streams:v1", "1,2 | ForEach-Object { $_; exit 17 } | ForEach-Object { $_ }; 'unreachable'"),
        native!("streams-merge-before-file", "streams:v1", "Write-Error 'catalog boom' 2>&1 > 'merged.txt'; Get-Content 'merged.txt' -Raw"),
        native!("streams-merge-after-file", "streams:v1", "Write-Error 'catalog boom' > 'merged.txt' 2>&1; Get-Content 'merged.txt' -Raw"),
        native!("streams-merge-null", "streams:v1", "Write-Error 'catalog boom' 2>&1 > $null; $?"),
        fallback!("streams-effectful-first", "streams:v1", "'once' >> 'trace.txt'; 1,2 | ForEach-Object { $_; 'unreachable' >> 'trace.txt' } | Select-Object -First 1"),
        grammar!("grammar-newline-if-chain", Native, "'once' >> 'trace.txt'; if($false)\n{'first'}\nelseif($false)\n{'second'}\nelse\n{'third'}"),
        grammar!("grammar-newline-foreach", Native, "'once' >> 'trace.txt'; foreach($value in @('first','second'))\n{$value}"),
        grammar!("grammar-newline-assignment-binary", Native, "'once' >> 'trace.txt'; $value=\n1 +\n2; $value"),
        grammar!("grammar-newline-commas", Native, "'once' >> 'trace.txt'; Write-Output 'first',\n'second'; 'third',\n'fourth'"),
        grammar!("grammar-newline-group", Native, "'once' >> 'trace.txt'; (\n'body')"),
        grammar!("grammar-newline-hash", Native, "'once' >> 'trace.txt'; $value=@{\nName=\n'body'\n\nOther='other';;}; $value.Name; $value.Other"),
        grammar!("grammar-statement-separators", Native, "function Emit-Value {param($value='function');; $value}; 'once' >> 'trace.txt'; & {; 'block'}; @(;'array'); $(;'subexpression'); Emit-Value"),
        grammar!("grammar-function-body-separators", Native, "function Emit-Value {;; 'body'}; 'once' >> 'trace.txt'; Emit-Value"),
        grammar!("grammar-invalid-if-body", Fallback, "'once' >> 'trace.txt'; if($true); {'body'}"),
        grammar!("grammar-invalid-elseif-body", Fallback, "'once' >> 'trace.txt'; if($false){'first'} elseif($true); {'second'}"),
        grammar!("grammar-invalid-else-body", Fallback, "'once' >> 'trace.txt'; if($false){'first'} else; {'second'}"),
        grammar!("grammar-invalid-foreach-body", Fallback, "'once' >> 'trace.txt'; foreach($value in @('body')); {$value}"),
        grammar!("grammar-invalid-function-body", Fallback, "'once' >> 'trace.txt'; function Emit-Value; {'body'}"),
        grammar!("grammar-invalid-call-semicolon", Fallback, "'once' >> 'trace.txt'; &; {'body'}"),
        grammar!("grammar-invalid-call-newline", Fallback, "'once' >> 'trace.txt'; &\n{'body'}"),
        grammar!("grammar-invalid-hash-rhs", Fallback, "'once' >> 'trace.txt'; $value=@{Name=;'body'}; $value.Name"),
        grammar!("grammar-invalid-assignment-rhs", Fallback, "'once' >> 'trace.txt'; $value=;'body'; $value"),
        grammar!("grammar-invalid-argument-comma", Fallback, "'once' >> 'trace.txt'; Write-Output 'first',;'second'"),
        grammar!("grammar-invalid-expression-comma", Fallback, "'once' >> 'trace.txt'; 'first',;'second'"),
        grammar!("grammar-invalid-binary-rhs", Fallback, "'once' >> 'trace.txt'; 1 +; 2"),
        grammar!("grammar-invalid-group-leading", Fallback, "'once' >> 'trace.txt'; (;'body')"),
        grammar!("grammar-invalid-hash-leading", Fallback, "'once' >> 'trace.txt'; $value=@{\n;Name='body'}; $value.Name"),
        grammar!("grammar-invalid-unused-body", Fallback, "function Emit-Unused {if($true); {'body'}}; 'once' >> 'trace.txt'; 'done'"),
        grammar!("grammar-invalid-dead-body", Fallback, "'once' >> 'trace.txt'; if($false){$value=;\n'body'}; 'done'"),
        grammar!("grammar-command-else", Fallback, "'once' >> 'trace.txt'; if($false){'first'}; else {'second'}; 'done'"),
        grammar!("grammar-command-elseif", Fallback, "'once' >> 'trace.txt'; if($false){'first'}; elseif($true){'second'}; 'done'"),
        grammar!("grammar-command-param", Fallback, "function Emit-Value {; param($value='body') $value}; 'once' >> 'trace.txt'; Emit-Value; 'done'"),
        native!("language-function-parameters", "language:v1", "function Emit-Values { param($first='default',$second=$first) $first; $second }; Emit-Values; Emit-Values -second 'named' 'positional'; Emit-Values -first:'colon'"),
        native!("language-function-default-scope", "language:v1", "function Emit-Defaults { param($first=$second,$second=2) \"$first,$second\" }; $second=5; Emit-Defaults; Emit-Defaults -second 7; $second"),
        native!("language-function-dynamic-scope", "language:v1", "function Read-Outer { $value }; function Invoke-Outer { param($value) Read-Outer; $value='child'; Read-Outer }; $value='parent'; Invoke-Outer 'argument'; $value"),
        native!("language-function-return-stream", "language:v1", "function Emit-Result { param($value) 'before'; if ($value) { return @(1,2) }; 'after' }; Emit-Result $true; Emit-Result $false; 'caller'"),
        native!("language-function-return-cardinality", "language:v1", "function Emit-Empty { return }; function Emit-One { return ,@(1,2) }; function Emit-Null {return $null}; $empty=@(Emit-Empty); $one=@(Emit-One); $nulls=@(Emit-Null); $empty.Count; $one.Count; $nulls.Count; Emit-One"),
        native!("language-function-composition", "language:v1", "function Emit-Number { param($value) return ($value+1) }; function Emit-Twice { param($value) Emit-Number $value; Emit-Number ($value+1) }; Emit-Twice 4 | Measure-Object | Select-Object -ExpandProperty Count"),
        native!("language-function-nested-argument", "language:v1", "function Emit-Value { param($value) $value }; Emit-Value (Emit-Value 'nested'); Write-Output (Emit-Value 'argument')"),
        native!("language-function-filesystem", "language:v1", "function Write-Entry { param($name,$value='default') Set-Content -LiteralPath 'entry.txt' -Value $value; Get-Content -LiteralPath 'entry.txt'; $name }; Write-Entry 'first' 'text'; Write-Entry -name 'second'"),
        native!("language-for-continue", "language:v1", "for($i=0;$i -lt 5;$i++){if($i -eq 1){continue};if($i -eq 4){break};$i};$i"),
        native!("language-while-composition", "language:v1", "$m=@(1,2,3) | Measure-Object; $i=0; while($i -lt $m.Count){$i+=1;Write-Output $i};$i"),
        native!("language-do-while", "language:v1", "$i=0;do {$i+=1;if($i -eq 2){continue};$i} while($i -lt 3);$i"),
        native!("language-do-until", "language:v1", "$i=3;do {$i-=1;$i} until($i -le 0);$i"),
        native!("language-loop-zero-and-once", "language:v1", "$i=0;while($false){$i+=1};$i;do {$i+=1} while($false);$i"),
        native!("language-nested-loop-boundaries", "language:v1", "for($i=0;$i -lt 3;$i++){for($j=0;$j -lt 3;$j++){if($j -eq 1){break};\"$i,$j\"};if($i -eq 1){continue};'tail'}"),
        native!("language-foreach-local-control", "language:v1", "$sum=0;foreach($value in @(1,2,3,4)){if($value -eq 2){continue};if($value -eq 4){break};$sum+=$value;$value};$sum;$value"),
        native!("language-function-loop-return", "language:v1", "function Emit-Until { param($limit=3) for($i=0;$i -lt $limit;$i++){if($i -eq 2){return 'done'};$i};'end' }; Emit-Until; 'caller'"),
        native!("language-loop-output-capture", "language:v1", "$i=0;$values=@(while($i -lt 3){$i+=1;$i});$values.Count;$values[0];$values[2];$i"),
        native!("language-loop-effects-order", "language:v1", "for($i=0;$i -lt 3;$i++){Add-Content -LiteralPath 'ordered.txt' -Value \"$i\";if($i -eq 1){continue};Get-Content -LiteralPath 'ordered.txt'};Get-Content -LiteralPath 'ordered.txt'"),
        native!("language-integer-branch-proof", "language:v1", "$i=0;$total=0;while($i -lt 3){if($i -eq 0){$total+=2}else{$total+=1};$i++};$total;$i -is [string];$i -is [object]"),
        native!("language-function-unused", "language:v1", "function Emit-Unused { param($value='unused') $value }; 'done'"),
        native!("language-function-status-binding", "language:v1", "function Emit-Status {param($first,$second=$?) \"$first,$second,$?\"};Write-Error 'suppressed' 2>$null;Emit-Status $?;Write-Error 'suppressed' 2>$null;Emit-Status $? $?"),
        native!("language-function-callback", "language:v1", "function Emit-Value {param($value) 'before';return $value;'after'};@(1,2) | ForEach-Object {Emit-Value $_;'callback'}"),
        native!("language-function-exit-boundary", "language:v1", "function Stop-Invocation {'inside';exit 17};'before';Stop-Invocation;'after'"),
        native!("language-foreach-runtime-content", "language:v1", "$lines=Get-Content -LiteralPath 'data\\lines.txt';foreach($line in $lines){Write-Output $line};'after'"),
        native!("language-foreach-runtime-files", "language:v1", "$files=Get-ChildItem 'src' -File;$sum=0;foreach($file in $files){if($file.Length -gt 0){$sum+=$file.Length;$file.Name}};$sum"),
        native!("language-runtime-array-index", "language:v1", "$i=0;$values=@(while($i -lt 3){$i++;$i});for($j=0;$j -lt $values.Count;$j++){$values[$j]};$values[-1]"),
        native!("language-empty-loop-capture", "language:v1", "$values=@(while($true){break});$values.Count;$i=0;$values=@(do {$i++;continue} while($i -lt 2));$values.Count;$i"),
        fallback!("language-fallback-recursive", "language:v1", "function Invoke-Recursive { if($false){Invoke-Recursive};'done' }; 'once' >> 'trace.txt'; Invoke-Recursive"),
        fallback!("language-fallback-mutual-recursive", "language:v1", "function Invoke-First {if($false){Invoke-Second};'first'};function Invoke-Second {Invoke-First};'once' >> 'trace.txt';Invoke-First"),
        fallback!("language-fallback-nested-definition", "language:v1", "function Invoke-Outer {if($false){function Invoke-Inner {'inner'}};'outer'};'once' >> 'trace.txt';Invoke-Outer"),
        fallback!("language-fallback-dynamic-call", "language:v1", "function Emit-Value {'value'};'once' >> 'trace.txt';if($false){$name='Emit-Value';& $name};'done'"),
        fallback!("language-fallback-unused-body", "language:v1", "function Invoke-Unused {if($false){Get-Date}};'once' >> 'trace.txt';'done'"),
        fallback!("language-fallback-dead-loop", "language:v1", "'once' >> 'trace.txt';while($false){Get-Date};'done'"),
        fallback!("language-fallback-nonlocal-control", "language:v1", "function Stop-Outer {break};'once' >> 'trace.txt';if($false){foreach($i in @(1)){Stop-Outer}};'done'"),
        fallback!("language-fallback-labeled-control", "language:v1", "'once' >> 'trace.txt';if($false){:outer while($true){break outer}};'done'"),
        fallback!("language-fallback-type-changing-loop", "language:v1", "'once' >> 'trace.txt';$i=0;while($i -lt 1){$i='text'};'done'"),
        fallback!("language-fallback-argument-scope", "language:v1", "function Emit-Value {param($value) $value};'once' >> 'trace.txt';$x='old';Emit-Value $($x='new';$x);$x"),
        fallback!("language-fallback-early-stop-effects", "language:v1", "function Emit-Effect {'effect' >> 'effect.txt';1;2};'once' >> 'trace.txt';Emit-Effect | Select-Object -First 1"),
        fallback!("native-argv-legacy-empty", "process:argument-boundaries", "'once' >> 'trace.txt'; cmd.exe /d /c echo ''"),
        fallback!("native-argv-null", "process:argument-boundaries", "'once' >> 'trace.txt'; cmd.exe /d /c echo $null"),
        fallback!("native-argv-stop-marker", "process:argument-boundaries", "'once' >> 'trace.txt'; cmd.exe /d /c echo '--%'"),
        native!("pipe-newline-continuation", "language:pipeline-grammar", "'once' >> 'trace.txt'; 'first','second' |\n Select-Object -First 1"),
        native!("pipe-comment-continuation", "language:pipeline-grammar", "'once' >> 'trace.txt'; 'first','second' | # continued\r\n # another comment\r\n Select-Object -First 1"),
        fallback!("pipe-empty-end", "language:pipeline-grammar", "'once' >> 'trace.txt'; Write-Output 'ready' |"),
        fallback!("pipe-empty-end-comment", "language:pipeline-grammar", "'once' >> 'trace.txt'; Write-Output 'ready' | # incomplete"),
        fallback!("pipe-empty-semicolon", "language:pipeline-grammar", "'once' >> 'trace.txt'; Write-Output 'ready' |; Select-Object -First 1"),
        fallback!("pipe-empty-comment-semicolon", "language:pipeline-grammar", "'once' >> 'trace.txt'; Write-Output 'ready' | # incomplete\n; Select-Object -First 1"),
        fallback!("pipe-empty-dead-branch", "language:pipeline-grammar", "'once' >> 'trace.txt'; if ($false) { Write-Output 'ready' |; Select-Object -First 1 }; 'after'"),
        fallback!("pipe-explicit-write-output", "language:pipeline-grammar", "'once' >> 'trace.txt'; 'ready' |\n Write-Output 'after'"),
        native!("integration-json-types", "integration:parity", "$o=ConvertFrom-Json -InputObject '{\"Name\":\"api\"}'; $o -is [pscustomobject]; $o -is [hashtable]; $o -isnot [pscustomobject]; $null -is [pscustomobject]"),
        native!("integration-json-regex-captures", "integration:parity", "$o=ConvertFrom-Json -InputObject '{\"Name\":\"api\"}'; $o.Name -cmatch '^(?<Service>a)(pi)$'; $Matches['Service']; $Matches[1]"),
        native!("integration-json-where-regex", "integration:parity", "ConvertFrom-Json -InputObject '[{\"Name\":\"api\"},{\"Name\":\"web\"}]' | Where-Object Name -Match '^a' | Select-Object -ExpandProperty Name"),
        native!("integration-json-regex-roundtrip", "integration:parity", "$o=ConvertFrom-Json -InputObject '{\"Name\":\"api\"}'; if ($o.Name -match '^a') { ConvertTo-Json -InputObject $o -Compress }"),
        fallback!("integration-selected-type-fallback", "integration:parity", "'once' >> 'trace.txt'; Get-Item 'alpha.txt' | Select-Object Name | ForEach-Object { $_ -is [pscustomobject] }"),
        cli!("cli-command-full", "Write-Output 'ready'", Native,
            ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "Write-Output 'ready'"]),
        cli!("cli-command-short", "Write-Output 'ready'", Native,
            ["-nol", "-nop", "-noni", "-c", "Write-Output 'ready'"]),
        cli!("cli-command-case", "'ready'", Native,
            ["-NoPro", "-NoNIn", "-NoL", "-Co", "'ready'"]),
        cli!("cli-command-tail", "Write-Output 'tail' ; 7", Native,
            ["-nop", "-noni", "-c", "Write-Output", "'tail'", ";", "7"]),
        cli!("cli-command-option-tail", "Write-Output '-explain' ; '-mode'", Native,
            ["-nop", "-noni", "-c", "Write-Output", "'-explain'", ";", "'-mode'"]),
        cli!("cli-command-repeated-switches", "7", Native,
            ["-nop", "-NoProfile", "-noni", "-NonInteractive", "-c", "7"]),
        cli!("cli-command-exit", "'ready'; exit 37", Native,
            ["-nop", "-noni", "-c", "'ready'; exit 37"]),
        cli!("cli-fallback-source", "'once' >> 'trace.txt'; [Console]::WriteLine('{0}', 'fallback'); exit 17", Fallback,
            ["-nop", "-noni", "-c", "'once' >> 'trace.txt'; [Console]::WriteLine('{0}', 'fallback'); exit 17"]),
        cli!("cli-fallback-output-format", "'ready'", Fallback,
            ["-nop", "-noni", "-OutputFormat", "XML", "-c", "'ready'"]),
        cli!("cli-fallback-encoded", "7", Fallback,
            ["-nop", "-noni", "-EncodedCommand", "NwA="]),
        cli!("cli-fallback-missing-command", "<missing command>", Fallback,
            ["-nop", "-noni", "-Command"]),
        cli!("cli-fallback-invalid-switch", "<invalid invocation option>", Fallback,
            ["-nop", "-noni", "-InvalidNativePwshTestOption"]),
        cli!("cli-fallback-file", "'file'; $args; exit 23", Fallback,
            ["-nop", "-noni", "-File", ".\\cli-script.ps1", "-mode", "-explain"]),
        Case {
            id: "cli-fallback-stdin-source",
            feature: "invocation:pwsh-options",
            source: "Write-Output 'stdin-source'",
            route: ExpectedRoute::Fallback,
            stdin: Some(b"Write-Output 'stdin-source'\r\n"),
            invocation: Some(&["-nop", "-noni", "-Command", "-"]),
        },
        native!("gci-alias-noargs", "Get-ChildItem", "gci"),
        native!("gci-full-noargs", "Get-ChildItem", "Get-ChildItem"),
        native!("gci-dot", "Get-ChildItem", "gci ."),
        native!("gci-full-dot", "Get-ChildItem", "Get-ChildItem ."),
        native!("gci-path-dot", "Get-ChildItem", "Get-ChildItem -Path ."),
        native!("gci-literal-dot", "Get-ChildItem", "Get-ChildItem -LiteralPath ."),
        native!("gci-quoted-dot", "Get-ChildItem", "gci '.'"),
        native!("gci-relative-dot", "Get-ChildItem", r"gci .\"),
        native!("gci-relative-child", "Get-ChildItem", r"gci .\subdir"),
        native!("gci-parent", "Get-ChildItem", "gci .."),
        native!("gci-quoted-parent", "Get-ChildItem", "gci '..'"),
        native!("gci-name", "Get-ChildItem", "Get-ChildItem -Name"),
        native!("gci-file", "Get-ChildItem", "Get-ChildItem -File | Select-Object -ExpandProperty Name"),
        native!("gci-directory", "Get-ChildItem", "Get-ChildItem -Directory | Select-Object -ExpandProperty Name"),
        native!("gci-force", "Get-ChildItem", "Get-ChildItem -Force"),
        native!("fallback-recursion-known-limitation", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse | Select-Object -ExpandProperty Name"),
        native!("fallback-wildcard-known-limitation", "Get-ChildItem", "Get-ChildItem '*.txt' -Name"),
        native!("gci-recursive-name", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -Name"),
        native!("gci-recursive-file", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -File | Select-Object -ExpandProperty Name"),
        native!("gci-recursive-directory", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -Directory -Name"),
        native!("gci-recursive-filter", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -Filter '*.txt'"),
        native!("gci-filter-name", "Get-ChildItem", "Get-ChildItem -Filter '*.txt' -Name"),
        native!("gci-filter-explicit-file", "Get-ChildItem", "Get-ChildItem 'alpha.txt' -Filter '*.log' -Name"),
        native!("gci-wildcard-objects", "Get-ChildItem", "Get-ChildItem '*.txt'"),
        native!("gci-wildcard-force-name", "Get-ChildItem", "Get-ChildItem '*.txt' -Force -Name"),
        native!("gci-wildcard-hidden-name", "Get-ChildItem", "Get-ChildItem '*.txt' -Hidden -Name"),
        native!("gci-recursive-wildcard-name", "Get-ChildItem", r"Get-ChildItem 'subdir\*.txt' -Recurse -Name"),
        native!("gci-wildcard-empty", "Get-ChildItem", "Get-ChildItem '*.absent' -Name"),
        native!("gci-recursive-default", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse"),
        native!("gci-literal-brackets", "Get-ChildItem", r"Get-ChildItem -LiteralPath 'data\literal[1].txt' -Name"),
        native!("gci-unicode-wildcard", "Get-ChildItem", r"Get-ChildItem 'data\*.txt' -Name"),
        native!("gci-recursive-unicode-name", "Get-ChildItem", "Get-ChildItem 'data' -Recurse -Name"),
        filesystem_case!(Native, "gci-depth-zero", "Get-ChildItem", "Get-ChildItem 'subdir' -Depth 0 -Name"),
        filesystem_case!(Native, "gci-depth-one-name", "Get-ChildItem", "Get-ChildItem 'subdir' -Depth 1 -Name"),
        filesystem_case!(Native, "gci-depth-object", "Get-ChildItem", "Get-ChildItem 'subdir' -Depth 1 | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-depth-filter", "Get-ChildItem", "Get-ChildItem 'subdir' -Depth 1 -Filter '*.txt' -Name"),
        filesystem_case!(Native, "gci-depth-recurse-zero", "Get-ChildItem", "Get-ChildItem 'subdir' -Depth 0 -Recurse -Name"),
        filesystem_case!(Native, "gci-provider-star", "Get-ChildItem", "Get-ChildItem 'a*.txt' -Name"),
        filesystem_case!(Native, "gci-provider-question", "Get-ChildItem", "Get-ChildItem 'alph?.txt' -Name"),
        filesystem_case!(Native, "gci-provider-class", "Get-ChildItem", "Get-ChildItem '[a-g]*.txt' -Name"),
        filesystem_case!(Native, "gci-filter-question", "Get-ChildItem", "Get-ChildItem -Filter 'alpha?.txt' -Name"),
        filesystem_case!(Native, "gci-filter-many-question", "Get-ChildItem", "Get-ChildItem -Filter 'alpha??.txt' -Name; Get-ChildItem -Filter 'src.???' -Name"),
        filesystem_case!(Native, "gci-filter-prefix", "Get-ChildItem", "Get-ChildItem -Filter 'a*.txt' -Name"),
        filesystem_case!(Native, "gci-filter-all-dots", "Get-ChildItem", "Get-ChildItem -Filter '*.*' -Name"),
        filesystem_case!(Native, "gci-filter-empty", "Get-ChildItem", "Get-ChildItem -Filter '' -Name"),
        filesystem_case!(Native, "gci-include-name", "Get-ChildItem", "Get-ChildItem -Include '*.txt' -Name"),
        filesystem_case!(Native, "gci-include-exclude-name", "Get-ChildItem", "Get-ChildItem -Include '*.txt','*.log' -Exclude 'a*' -Name"),
        filesystem_case!(Native, "gci-include-recursive-name", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -Include '*.txt' -Name"),
        filesystem_case!(Native, "gci-exclude-recursive-name", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -Exclude 'deep' -Name"),
        filesystem_case!(Native, "gci-literal-include-ignored", "Get-ChildItem", "Get-ChildItem -LiteralPath 'subdir' -Include '*.txt' -Name"),
        filesystem_case!(Native, "gci-include-recursive-object", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -Include '*.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-exclude-recursive-object", "Get-ChildItem", "Get-ChildItem 'subdir' -Recurse -Exclude 'deep' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-include-nonrecursive-object", "Get-ChildItem", "Get-ChildItem 'subdir' -Include '*.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-path-array", "Get-ChildItem", "Get-ChildItem -Path 'alpha.txt','subdir' -Name"),
        filesystem_case!(Native, "gci-literal-array", "Get-ChildItem", "Get-ChildItem -LiteralPath 'alpha.txt','data\\literal[1].txt' -Name"),
        filesystem_case!(Native, "gci-intermediate-name", "Get-ChildItem", r"Get-ChildItem 'sub*\*.txt' -Name"),
        filesystem_case!(Native, "gci-intermediate-object", "Get-ChildItem", r"Get-ChildItem 'sub*\*.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "get-item-provider-class", "Get-Item", "Get-Item '[a-g]*.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "get-item-array", "Get-Item", "Get-Item -Path 'alpha.txt','beta.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "get-item-intermediate", "Get-Item", r"Get-Item 'sub*\*.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "test-path-array", "Test-Path", "Test-Path -Path 'alpha.txt','missing.txt'"),
        filesystem_case!(Native, "test-path-wildcard-type", "Test-Path", "Test-Path '*.txt' -PathType Leaf; Test-Path '*.txt' -PathType Container"),
        filesystem_case!(Native, "test-path-mixed-type", "Test-Path", "Test-Path '*' -PathType Leaf; Test-Path '*' -PathType Container"),
        filesystem_case!(Native, "test-path-intermediate", "Test-Path", r"Test-Path 'sub*\*.txt'; Test-Path 'absent*\*.txt'"),
        filesystem_case!(Native, "gci-unicode-provider-class", "Get-ChildItem", r"Get-ChildItem 'data\[雪]*.txt' -Name"),
        filesystem_case!(Native, "gci-unicode-provider-question", "Get-ChildItem", r"Get-ChildItem 'data\?.txt' -Name"),
        filesystem_case!(Native, "gci-unicode-filter-question", "Get-ChildItem", r"Get-ChildItem 'data' -Filter '雪?.txt' -Name"),
        filesystem_case!(Native, "gci-unicode-include", "Get-ChildItem", r"Get-ChildItem 'data' -Include '雪*' -Name"),
        filesystem_case!(Native, "gci-escaped-literal", "Get-ChildItem", r"Get-ChildItem 'data\literal`[1`].txt' -Name"),
        filesystem_case!(Native, "gci-escaped-parent", "Get-ChildItem", r"Get-ChildItem 'data\literal`[1`]\*.txt' -Name"),
        filesystem_case!(Native, "get-item-escaped-literal", "Get-Item", r"Get-Item 'data\literal`[1`].txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "test-path-escaped-literal", "Test-Path", r"Test-Path 'data\literal`[1`].txt'"),
        filesystem_case!(Native, "gci-depth-recurse-false-last", "Get-ChildItem", "Get-ChildItem subdir -Depth 1 -Recurse:$false -Name"),
        filesystem_case!(Native, "gci-depth-recurse-false-first", "Get-ChildItem", "Get-ChildItem subdir -Recurse:$false -Depth 1 -Name"),
        filesystem_case!(Native, "gci-depth-recurse-false-last-objects", "Get-ChildItem", "Get-ChildItem subdir -Depth 1 -Recurse:$false | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-depth-recurse-false-first-objects", "Get-ChildItem", "Get-ChildItem subdir -Recurse:$false -Depth 1 | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-exclude-wildcard-object", "Get-ChildItem", r"Get-ChildItem 'subdir\*' -Exclude '*.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-include-recursive-file", "Get-ChildItem", "Get-ChildItem subdir -Recurse -Include '*' -File | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-exclude-recursive-directory", "Get-ChildItem", "Get-ChildItem subdir -Recurse -Exclude '*.txt' -Directory | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-recursive-intermediate-objects", "Get-ChildItem", r"Get-ChildItem 'sub*\*.txt' -Recurse | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-recursive-filter-wildcard", "Get-ChildItem", r"Get-ChildItem 'subdir\*' -Recurse -Filter '*.txt' | Select-Object -ExpandProperty Name"),
        filesystem_case!(Native, "gci-filter-extensionless", "Get-ChildItem", "Get-ChildItem -Filter 'subdir.*' -Name"),
        filesystem_case!(Native, "gci-filter-trailing-dot", "Get-ChildItem", "Get-ChildItem -Filter '*.' -Name"),
        filesystem_case!(Native, "gci-recursive-wildcard-explicit-include", "Get-ChildItem", r"Get-ChildItem 'subdir\*.txt' -Recurse -Include 'n*' | Select-Object -ExpandProperty Name"),
        native!("get-item-default", "Get-Item", "Get-Item -LiteralPath 'alpha.txt'"),
        native!("get-item-properties", "Get-Item", "Get-Item 'alpha.txt' | Select-Object Name,Length"),
        native!("get-item-directory", "Get-Item", "Get-Item 'subdir' | Select-Object Name,Length,Count"),
        native!("get-item-wildcard", "Get-Item", "Get-Item '*.txt' | Select-Object -ExpandProperty Name"),
        native!("get-item-wildcard-empty", "Get-Item", "Get-Item '*.absent' | Select-Object -ExpandProperty Name"),
        native!("get-item-literal-brackets", "Get-Item", r"Get-Item -LiteralPath 'data\literal[1].txt' | Select-Object -ExpandProperty Name"),
        native!("test-path-leaf", "Test-Path", "Test-Path -LiteralPath 'alpha.txt' -PathType Leaf"),
        native!("test-path-container", "Test-Path", "Test-Path 'subdir' -PathType Container"),
        native!("test-path-missing", "Test-Path", "Test-Path 'missing.txt'"),
        native!("test-path-wildcard", "Test-Path", "Test-Path '*.txt'"),
        native!("test-path-wildcard-missing", "Test-Path", "Test-Path '*.absent'"),
        native!("test-path-literal-brackets", "Test-Path", r"Test-Path -LiteralPath 'data\literal[1].txt'"),
        native!("resolve-path-default", "Resolve-Path", "Resolve-Path -LiteralPath 'alpha.txt'"),
        native!("resolve-path-property", "Resolve-Path", "Resolve-Path '.' | Select-Object -ExpandProperty Path"),
        native!("join-path", "Join-Path", "Join-Path -Path 'subdir' -ChildPath 'nested.txt'"),
        native!("split-path-leaf", "Split-Path", r"Split-Path -Path 'subdir\nested.txt' -Leaf"),
        native!("split-path-parent", "Split-Path", r"Split-Path -Path 'subdir\nested.txt' -Parent"),
        native!("get-location-default", "Get-Location", "Get-Location"),
        native!("get-location-property", "Get-Location", "Get-Location | Select-Object -ExpandProperty Path"),
        native!("set-location", "Set-Location", "Set-Location 'subdir'; Get-Content 'nested.txt'; Set-Location '..'; Get-Location"),
        filesystem_case!(Native, "set-location-glob-one", "Set-Location", "$env:TEMP; Set-Location 'sub*'; $?; $PWD.Path; $env:TEMP; $env:NATIVE_PWSH_CASE_STATE"),
        filesystem_case!(Native, "set-location-glob-multiple", "Set-Location", "cd 's*'"),
        filesystem_case!(Native, "set-location-glob-zero", "Set-Location", "Set-Location 'absent*'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-glob-files", "Set-Location", "Set-Location '*.txt'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-glob-mixed", "Set-Location", r"Set-Location 'data\literal*'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-glob-intermediate", "Set-Location", r"Set-Location 'sub*\d*'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-escaped", "Set-Location", r"Set-Location 'data\literal`[1`]'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-literal-brackets", "Set-Location", r"Set-Location -LiteralPath 'data\literal[1]'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-canonical-case", "Set-Location", "Set-Location 'SUBDIR'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-error-no-replay", "Set-Location", "'before'; Set-Location 'absent*'; $?; 'after'; $PWD.Path"),
        filesystem_case!(Native, "set-location-glob-missing-parent", "Set-Location", r"Set-Location 'absent\*'; $?; $PWD.Path"),
        filesystem_case!(Native, "set-location-glob-relative-content", "Set-Location", "Set-Location 'sub*'; Get-Content 'nested.txt'; Set-Location '..'; $PWD.Path"),
        filesystem_case!(Fallback, "fallback-filesystem-set-location-after-write", "Set-Location", "'once' >> 'trace.txt'; Set-Location 'sub*'; $PWD.Path"),
        filesystem_case!(Fallback, "fallback-filesystem-set-location-after-location", "Set-Location", r"'once' >> 'trace.txt'; Set-Location 'subdir'; Set-Location '..\sub*'; $PWD.Path"),
        filesystem_case!(Fallback, "fallback-filesystem-set-location-invalid-class", "Set-Location", r"'once' >> 'trace.txt'; Set-Location 'subdir\['"),
        native!("new-item-file", "New-Item", "New-Item -Path 'created.txt' -ItemType File | Select-Object -ExpandProperty Name"),
        native!("new-item-directory", "New-Item", "New-Item -Path 'created-dir' -ItemType Directory | Select-Object -ExpandProperty Name"),
        native!("copy-item", "Copy-Item", "Copy-Item -LiteralPath 'copy-source.txt' -Destination 'copied.txt'; Get-Content 'copied.txt' -Raw"),
        native!("move-item", "Move-Item", "Move-Item -LiteralPath 'move-source.txt' -Destination 'moved.txt'; Test-Path 'move-source.txt'; Get-Content 'moved.txt' -Raw"),
        native!("rename-item", "Rename-Item", "Rename-Item -LiteralPath 'rename-source.txt' -NewName 'renamed.txt'; Test-Path 'rename-source.txt'; Get-Content 'renamed.txt' -Raw"),
        native!("remove-item-file", "Remove-Item", "Remove-Item -LiteralPath 'remove-source.txt'; Test-Path 'remove-source.txt'"),
        native!("remove-item-tree", "Remove-Item", "Remove-Item -LiteralPath 'remove-tree' -Recurse; Test-Path 'remove-tree'"),
        native!("get-content-lines", "Get-Content", "Get-Content -LiteralPath 'data\\lines.txt'"),
        native!("get-content-raw", "Get-Content", "Get-Content -LiteralPath 'data\\lines.txt' -Raw"),
        native!("get-content-empty", "Get-Content", "Get-Content 'empty.txt'; Get-Content 'empty.txt' -Raw"),
        native!("set-content", "Set-Content", "Set-Content -LiteralPath 'written.txt' -Value 'snow 雪'; Get-Content 'written.txt' -Raw"),
        native!("set-content-no-newline", "Set-Content", "Set-Content 'written.txt' -Value 'alpha' -NoNewline; Get-Content 'written.txt' -Raw"),
        native!("add-content", "Add-Content", "Add-Content -LiteralPath 'alpha.txt' -Value 'tail'; Get-Content 'alpha.txt' -Raw"),
        native!("select-string-default", "Select-String", "'alpha','beta','alphabet' | Select-String -Pattern 'alpha' -SimpleMatch"),
        native!("select-string-property", "Select-String", "'alpha','beta' | Select-String -Pattern 'alpha' -SimpleMatch | Select-Object -ExpandProperty Line"),
        native!("out-file", "Out-File", "'snow 雪' | Out-File -FilePath 'out.txt'; Get-Content 'out.txt' -Raw"),
        native!("out-file-append", "Out-File", "'first' | Out-File 'out.txt'; 'second' | Out-File 'out.txt' -Append; Get-Content 'out.txt' -Raw"),
        native!("where-object", "Where-Object", "Get-ChildItem -File | Where-Object { $_.Name -eq 'alpha.txt' } | Select-Object -ExpandProperty Name"),
        native!("where-numeric-callback-known-limitation", "Where-Object", "1,2,3 | Where-Object { $_ -gt 1 }"),
        native!("where-alias", "Where-Object", "Get-ChildItem -File | where { $_.Name -eq 'alpha.txt' } | Select-Object -ExpandProperty Name"),
        native!("where-question-alias", "Where-Object", "Get-ChildItem -File | ? { $_.Name -eq 'alpha.txt' } | Select-Object -ExpandProperty Name"),
        native!("where-named-filter-script", "Where-Object", "'api','web' | Where-Object -FilterScript { $_ -like 'a*' }"),
        native!("foreach-object", "ForEach-Object", "'alpha','beta' | ForEach-Object { \"item:$_\" }"),
        native!("foreach-numeric-callback-known-limitation", "ForEach-Object", "1,2,3 | ForEach-Object { $_ + 2 }"),
        native!("foreach-percent", "ForEach-Object", "'alpha','beta' | % { \"item:$_\" }"),
        native!("select-object", "Select-Object", "Get-ChildItem 'subdir' | Select-Object Name,Length"),
        native!("select-expand", "Select-Object", "Get-Item 'alpha.txt' | Select-Object -ExpandProperty Name"),
        native!("write-output", "Write-Output", "Write-Output -InputObject 'ready'; Write-Output 7"),
        native!("write-output-array", "Write-Output", "Write-Output -InputObject @('alpha','beta')"),
        native!("write-error", "Write-Error", "Write-Error 'catalog boom'"),
        native!("write-error-continue", "Write-Error", "Write-Error 'catalog boom'; $?; 'continued'"),
        native!("write-error-stop", "Write-Error", "Write-Error 'catalog boom' -ErrorAction Stop; 'unreachable'"),
        native!("native-error-no-replay", "language:errors", "'once' >> 'trace.txt'; Write-Error 'catalog boom' -ErrorAction Stop; 'unreachable' >> 'trace.txt'"),
        native!("write-error-suppressed", "Write-Error", "Write-Error 'catalog boom' 2>$null; $?; 'continued'"),
        native!("write-error-merged", "Write-Error", "Write-Error 'catalog boom' 2>&1"),
        native!("measure-object-count", "Measure-Object", "1,2,3 | Measure-Object"),
        native!("measure-object-projection", "Measure-Object", "@(1,2) | Measure-Object | Select-Object -ExpandProperty Count"),
        native!("sort-object-known-limitation", "Sort-Object", "3,1,2 | Sort-Object"),
        native!("measure-sum-known-limitation", "Measure-Object", "1,2,3 | Measure-Object -Sum | Select-Object -ExpandProperty Sum"),
        native!("v1-sort-descending", "Sort-Object", "3,1,2,-1 | Sort-Object -Descending"),
        native!("v1-sort-unique", "Sort-Object", "'b','A','a','B' | Sort-Object -Unique"),
        native!("v1-sort-icu", "Sort-Object", "'z','a-b','ab','é','E','雪','a b' | Sort-Object -Stable"),
        native!("v1-sort-null", "Sort-Object", "$null,3,$null,1 | Sort-Object"),
        native!("v1-sort-property-stable", "Sort-Object", "@(@{K=2;N='first'},@{K=1;N='second'},@{K=2;N='third'}) | Sort-Object K -Stable | Select-Object -ExpandProperty N"),
        native!("v1-sort-multiple", "Sort-Object", "@(@{A=2;B=1},@{A=1;B=3},@{A=1;B=2}) | Sort-Object A,B -Stable | Select-Object -ExpandProperty B"),
        native!("v1-sort-files", "Sort-Object", "Get-ChildItem -File | Sort-Object Length,Name -Stable | Select-Object -ExpandProperty Name"),
        native!("v1-sort-content", "Sort-Object", "Get-Content 'data\\lines.txt' | Sort-Object -Descending"),
        native!("v1-sort-json", "Sort-Object", "'[{\"K\":2,\"N\":\"two\"},{\"K\":1,\"N\":\"one\"}]' | ConvertFrom-Json | Sort-Object K -Stable | Select-Object -ExpandProperty N"),
        native!("v1-sort-inputobject", "Sort-Object", "Sort-Object -InputObject 7"),
        native!("v1-sort-output-input", "Sort-Object", "Write-Output -InputObject @(3,1,2) | Sort-Object"),
        native!("v1-runtime-sort-wrapper", "Sort-Object", "& { Get-ChildItem -File } | Sort-Object Name | Select-Object -ExpandProperty Name"),
        native!("v1-runtime-sort-created-content", "Sort-Object", "Set-Content 'runtime.txt' @('zeta','alpha'); & { Get-Content 'runtime.txt' } | Sort-Object"),
        native!("v1-runtime-sort-local", "Sort-Object", "$rows=Get-Content 'data\\lines.txt'; $rows | Sort-Object"),
        native!("v1-runtime-sort-callback", "Sort-Object", "Get-ChildItem -File | ForEach-Object {$_.Name} | Sort-Object"),
        native!("v1-runtime-sort-projected", "Sort-Object", "Get-ChildItem -File | Select-Object Name | Sort-Object Name"),
        native!("v1-measure-options", "Measure-Object", "1,2,3 | Measure-Object -Sum -Minimum -Maximum -Average"),
        native!("v1-measure-coercion", "Measure-Object", "'1',' 2 ','3' | Measure-Object -Sum -Minimum -Maximum -Average"),
        native!("v1-measure-bools", "Measure-Object", "$true,$false | Measure-Object -Sum"),
        native!("v1-measure-null-property", "Measure-Object", "@(@{X=$null},@{X=2}) | Measure-Object X -Sum -Minimum -Maximum -Average"),
        native!("v1-measure-empty", "Measure-Object", "@() | Measure-Object -Sum -Minimum -Maximum -Average"),
        native!("v1-measure-content", "Measure-Object", "Get-Content 'data\\lines.txt' | Measure-Object Length -Sum -Minimum -Maximum"),
        native!("v1-measure-files", "Measure-Object", "Get-ChildItem -File | Measure-Object Length -Sum -Minimum -Maximum | Select-Object -ExpandProperty Sum"),
        native!("v1-measure-inputobject", "Measure-Object", "Measure-Object -InputObject 7 -Sum -Minimum -Maximum -Average"),
        native!("v1-measure-array-inputobject", "Measure-Object", "Measure-Object -InputObject @(1,2) | Select-Object -ExpandProperty Count"),
        native!("v1-runtime-measure-wrapper", "Measure-Object", "& { Get-ChildItem -File } | Measure-Object Length -Sum -Minimum -Maximum"),
        native!("v1-runtime-measure-callback", "Measure-Object", "Get-ChildItem -File | ForEach-Object {$_.Length} | Measure-Object -Sum"),
        native!("v1-select-calculated-file", "Select-Object", "Get-Item 'alpha.txt' | Select-Object Name,@{Label='Bytes';Expression={$_.Length + 1}}"),
        native!("v1-select-calculated-content", "Select-Object", "Get-Content 'data\\lines.txt' | Select-Object @{n='Size';e={$_.Length}}"),
        native!("v1-select-calculated-chain", "Select-Object", "1,2 | Select-Object @{Name='Adjusted';Expression={$_ + 1}} | Select-Object -ExpandProperty Adjusted"),
        native!("v1-select-inputobject", "Select-Object", "Select-Object -InputObject @{Name='api';Count=2} Name,@{n='Next';e={$_.Count + 1}}"),
        native!("v1-runtime-select-wrapper", "Select-Object", "& { Get-ChildItem -File } | Select-Object @{Name='Title';Expression={$_.Name}}"),
        native!("v1-runtime-select-length", "Select-Object", "Get-Content 'data\\lines.txt' | Select-Object @{Name='Adjusted';Expression={$_.Length + 1}}"),
        native!("v1-string-regex", "Select-String", "'alpha','beta','alphabet' | Select-String '^a.*a'"),
        native!("v1-string-sensitive", "Select-String", "'Alpha','alpha','beta' | Select-String '^a' -CaseSensitive -Raw"),
        native!("v1-string-notmatch", "Select-String", "'alpha','beta','alphabet' | Select-String '^a' -NotMatch"),
        native!("v1-string-file", "Select-String", "Select-String -LiteralPath 'data\\lines.txt' -Pattern '^a'"),
        native!("v1-string-file-list", "Select-String", "Select-String '^a' 'data\\lines.txt' -List -Raw"),
        native!("v1-string-file-quiet", "Select-String", "Select-String '^z' 'data\\lines.txt' -Quiet"),
        native!("v1-string-content", "Select-String", "Get-Content 'data\\lines.txt' | Select-String 'a(lpha|bet)' -Raw"),
        native!("v1-string-simple-file", "Select-String", "Select-String -Path 'data\\lines.txt' -Pattern 'ALPHA' -SimpleMatch -Raw"),
        native!("v1-where-presence", "Where-Object", "@(@{Name='no';Enabled=0},@{Name='yes';Enabled=1},@{Name='text';Enabled='false'}) | Where-Object Enabled | Select-Object -ExpandProperty Name"),
        native!("v1-where-presence-files", "Where-Object", "Get-ChildItem | Where-Object PSIsContainer | Select-Object -ExpandProperty Name"),
        native!("v1-where-inputobject", "Where-Object", "Where-Object -InputObject @{Name='api';Enabled=$true} Enabled | Select-Object -ExpandProperty Name"),
        native!("v1-where-inputobject-block", "Where-Object", "Where-Object -InputObject @{Name='api'} -FilterScript {$_.Name -eq 'api'} | Select-Object -ExpandProperty Name"),
        fallback!("v1-sort-mixed-fallback", "Sort-Object", "'once' >> 'trace.txt'; 1,'two' | Sort-Object"),
        native!("v1-measure-fractional-fallback", "Measure-Object", "'once' >> 'trace.txt'; 1,2 | Measure-Object -Average"),
        fallback!("v1-string-regex-fallback", "Select-String", "'once' >> 'trace.txt'; 'alpha' | Select-String '(?=a)'"),
        native!("v1-string-mutated-source-fallback", "Select-String", "'once' >> 'trace.txt'; Set-Content 'new.txt' 'alpha'; Select-String '^a' 'new.txt'"),
        fallback!("v1-select-effect-fallback", "Select-Object", "'once' >> 'trace.txt'; 1,2 | Select-Object @{n='X';e={ 'calculation' >> 'calc.txt'; $_ }}"),
        fallback!("v1-explicit-pipeline-fallback", "Measure-Object", "'once' >> 'trace.txt'; 1,2 | Measure-Object -InputObject 3 -Sum"),
        native!("json-to-integer", "ConvertTo-Json", "ConvertTo-Json -InputObject 7 -Compress"),
        native!("json-to-string", "ConvertTo-Json", "ConvertTo-Json -InputObject 'snow 雪' -Compress"),
        native!("json-to-boolean", "ConvertTo-Json", "ConvertTo-Json -InputObject $true -Compress"),
        native!("json-from-array", "ConvertFrom-Json", "ConvertFrom-Json -InputObject '[null,true,7]'"),
        native!("json-from-null", "ConvertFrom-Json", "ConvertFrom-Json -InputObject 'null'"),
        native!("json-object-ordered-display", "ConvertFrom-Json", r#"ConvertFrom-Json -InputObject '{"z":7,"a":"value"}'"#),
        native!("json-object-array-display", "ConvertFrom-Json", r#"'[{"z":7,"a":"first"},{"z":8,"a":"second"}]' | ConvertFrom-Json"#),
        native!("json-object-array-different-fields", "ConvertFrom-Json", r#"'[{"z":7,"a":"first"},{"b":8,"z":2}]' | ConvertFrom-Json"#),
        native!("json-object-mixed-array", "ConvertFrom-Json", r#"'[{"a":1},2,"three",null]' | ConvertFrom-Json"#),
        native!("json-object-display-across-statements", "ConvertFrom-Json", r#"$a = '{"z":7,"a":"first"}' | ConvertFrom-Json; $b = '{"b":8,"z":2}' | ConvertFrom-Json; $a; $b"#),
        native!("json-object-property", "ConvertFrom-Json", r#"$j = '{"outer":{"Name":"value"}}' | ConvertFrom-Json; $j.outer.Name"#),
        native!("json-object-expand", "ConvertFrom-Json", r#"'{"Name":"value"}' | ConvertFrom-Json | Select-Object -ExpandProperty Name"#),
        native!("json-from-depth", "ConvertFrom-Json", r#"'{"outer":{"n":7}}' | ConvertFrom-Json -Depth 2 | ConvertTo-Json -Compress"#),
        native!("json-from-noenumerate", "ConvertFrom-Json", r#"'[1,2]' | ConvertFrom-Json -NoEnumerate | ConvertTo-Json -Compress"#),
        native!("json-from-single-enumerate", "ConvertFrom-Json", r#"'[7]' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-from-single-noenumerate", "ConvertFrom-Json", r#"'[7]' | ConvertFrom-Json -NoEnumerate | ConvertTo-Json -Compress"#),
        native!("json-from-empty-enumerate", "ConvertFrom-Json", r#"'[]' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-from-empty-noenumerate", "ConvertFrom-Json", r#"'[]' | ConvertFrom-Json -NoEnumerate | ConvertTo-Json -Compress"#),
        native!("json-from-null-pipeline", "ConvertFrom-Json", r#"'null' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-from-integer-bounds", "ConvertFrom-Json", r#"'[-9223372036854775808,9223372036854775807]' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-from-variable-source", "ConvertFrom-Json", r#"$source = '{"z":7,"a":"value"}'; $j = ConvertFrom-Json -InputObject $source; $j | ConvertTo-Json -Compress"#),
        native!("json-from-noenumerate-false", "ConvertFrom-Json", r#"'[7]' | ConvertFrom-Json -NoEnumerate:$false | ConvertTo-Json -Compress"#),
        native!("json-from-noenumerate-count", "ConvertFrom-Json", r#"'[1,2]' | ConvertFrom-Json -NoEnumerate | Measure-Object"#),
        native!("json-from-default-enumeration-count", "ConvertFrom-Json", r#"'[1,2]' | ConvertFrom-Json | Measure-Object"#),
        native!("json-roundtrip-order-nesting", "ConvertTo-Json", r#"'{"z":{"b":2,"a":1},"a":[null,true,"snow 雪"]}' | ConvertFrom-Json | ConvertTo-Json -Depth 4 -Compress"#),
        native!("json-pretty-object", "ConvertTo-Json", r#"'{"z":7,"a":"value"}' | ConvertFrom-Json | ConvertTo-Json"#),
        native!("json-pretty-nesting", "ConvertTo-Json", r#"'{"z":{"b":2,"a":1},"a":[null,true,"snow 雪"]}' | ConvertFrom-Json | ConvertTo-Json -Depth 4"#),
        native!("json-pretty-empty-object", "ConvertTo-Json", r#"'{}' | ConvertFrom-Json | ConvertTo-Json"#),
        native!("json-pretty-empty-array", "ConvertTo-Json", r#"ConvertTo-Json -InputObject @()"#),
        native!("json-to-array-pipeline", "ConvertTo-Json", r#"1,2,3 | ConvertTo-Json"#),
        native!("json-to-null-pretty", "ConvertTo-Json", r#"ConvertTo-Json -InputObject $null"#),
        native!("json-to-singleton-hashtable", "ConvertTo-Json", r#"@{outer=@{value=7}} | ConvertTo-Json"#),
        native!("json-to-depth-zero-flat", "ConvertTo-Json", r#"@{value=7} | ConvertTo-Json -Depth 0"#),
        native!("json-to-escaping", "ConvertTo-Json", r#"'{"s":"a\\b\n\t\"<>&\u0085\u2028\u2029"}' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-to-compress-false", "ConvertTo-Json", r#"@{value=7} | ConvertTo-Json -Compress:$false -Depth 2"#),
        native!("json-to-subexpression", "ConvertTo-Json", r#"ConvertTo-Json -InputObject (ConvertFrom-Json '{"z":7,"a":"value"}') -Compress"#),
        native!("json-object-numeric-expand", "ConvertFrom-Json", r#"'{"z":7,"a":"value"}' | ConvertFrom-Json | Select-Object -ExpandProperty z"#),
        native!("json-object-callback", "ConvertFrom-Json", r#"'[{"n":1},{"n":2}]' | ConvertFrom-Json | ForEach-Object { $_.n }"#),
        native!("json-object-projection", "ConvertFrom-Json", r#"'{"z":7,"a":"value"}' | ConvertFrom-Json | Select-Object a,z"#),
        native!("json-object-filter", "ConvertFrom-Json", r#"'[{"Name":"alpha","Enabled":true},{"Name":"beta","Enabled":false}]' | ConvertFrom-Json | Where-Object { $_.Enabled } | Select-Object -ExpandProperty Name"#),
        native!("json-from-empty-pipeline", "ConvertFrom-Json", r#"@() | ConvertFrom-Json"#),
        native!("json-duplicate-key", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"z":1,"a":2,"z":3}' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        fallback!("json-fallback-case-key", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"a":1,"A":2}' | ConvertFrom-Json"#),
        fallback!("json-fallback-empty-key", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"":1}' | ConvertFrom-Json"#),
        native!("json-unicode-key", "ConvertFrom-Json", r#"'{"雪":1,"🦀":"snow","a.b":true,"with space":2}' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-float", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"n":1.5}' | ConvertFrom-Json"#),
        native!("json-bigint", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '9223372036854775808' | ConvertFrom-Json"#),
        native!("json-date", "ConvertFrom-Json", r#"'{"d":"2026-01-01T00:00:00Z"}' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-microsoft-date", "ConvertFrom-Json", r#"'"/Date(0)/"' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-as-hashtable", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"z":1,"a":2}' | ConvertFrom-Json -AsHashtable"#),
        fallback!("json-fallback-depth-parse", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"a":{"b":1}}' | ConvertFrom-Json -Depth 1"#),
        fallback!("json-fallback-malformed", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"a":' | ConvertFrom-Json"#),
        native!("json-depth-warning", "ConvertTo-Json", r#"'once' >> 'trace.txt'; @{outer=@{inner=7}} | ConvertTo-Json -Depth 0"#),
        fallback!("json-fallback-hashtable-order", "ConvertTo-Json", r#"'once' >> 'trace.txt'; @{z=1;a=2} | ConvertTo-Json -Compress > $null"#),
        native!("json-nested-display", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{"outer":{"z":1,"a":2}}' | ConvertFrom-Json"#),
        native!("json-nested-write-output", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; $j = '{"outer":{"z":1,"a":2}}' | ConvertFrom-Json; Write-Output $j"#),
        fallback!("json-fallback-depth-zero", "ConvertFrom-Json", r#"'once' >> 'trace.txt'; '{}' | ConvertFrom-Json -Depth 0"#),
        fallback!("json-fallback-explicit-pipeline", "ConvertTo-Json", r#"'once' >> 'trace.txt'; 1,2 | ConvertTo-Json -InputObject 7"#),
        native!("json-filtered-proof", "ConvertTo-Json", r#"'once' >> 'trace.txt'; '[1,2]' | ConvertFrom-Json | Where-Object { $_ -eq 1 } | ConvertTo-Json | ConvertFrom-Json"#),
        native!("json-hashtable-identity", "ConvertFrom-Json", r#"$h='{"z":1,"a":2}' | ConvertFrom-Json -AsHashtable; $h -is [hashtable]; $h -is [pscustomobject]; $h.Count; $h.Keys; $h.Values"#),
        native!("json-hashtable-case-empty-duplicate", "ConvertFrom-Json", r#"$h='{"a":1,"A":2,"":3,"a":4}' | ConvertFrom-Json -AsHashtable; $h['a']; $h['A']; $h['']; $h['missing']; $h | ConvertTo-Json -Compress"#),
        native!("json-hashtable-nested", "ConvertFrom-Json", r#"$h='{"z":{"":1,"A":2,"a":3},"a":[{"雪":4}]}' | ConvertFrom-Json -AsHashtable; $h.z['']; $h.z -is [hashtable]; $h.z -is [pscustomobject]; $h | ConvertTo-Json -Depth 4 -Compress"#),
        native!("json-hashtable-case-members", "ConvertFrom-Json", r#"$h='{"a":1,"A":2,"雪":3,"ä":4,"Ä":5}' | ConvertFrom-Json -AsHashtable; $h.a; $h.A; $h.'雪'; $h.'ä'; $h.'Ä'"#),
        native!("json-unicode-property", "ConvertFrom-Json", r#"$h='{"雪":1,"ä":2,"ı":3,"I":4,"ſ":5,"S":6,"K":7,"k":8}' | ConvertFrom-Json; $h.'雪'; $h.'Ä'; $h | ConvertTo-Json -Compress"#),
        native!("json-number-domains", "ConvertFrom-Json", r#"'[1.0,1e2,1e-8,1e16,1e17,1e-4,1e-5,1.2345678901234567,5e-324,1.7976931348623157e308,-0.0,9223372036854775808,18446744073709551616,-18446744073709551616,1e309,-1e309]' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-date-kinds-default", "ConvertFrom-Json", r#"'["2026-01-01","2026-01-01T00:00:00","2026-01-01T00:00:00.1234000Z","2026-01-01T00:00:00+05:30","2026-01-01T00:00:00+0530","/Date(0)/","/Date(0+0500)/","2026-01-01T00:00:00.12345678Z"]' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-date-kinds-utc", "ConvertFrom-Json", r#"'["2026-01-01T00:00:00","2026-07-01T00:00:00-03:00","/Date(0+0500)/"]' | ConvertFrom-Json -DateKind Utc | ConvertTo-Json -Compress"#),
        native!("json-date-kinds-local", "ConvertFrom-Json", r#"'["2026-01-01T00:00:00","2026-07-01T00:00:00Z","/Date(0)/"]' | ConvertFrom-Json -DateKind Local | ConvertTo-Json -Compress"#),
        native!("json-date-kinds-offset", "ConvertFrom-Json", r#"'["2026-01-01T00:00:00","2026-07-01T00:00:00.1200Z","2026-01-01T00:00:00+05:30","/Date(0+0500)/"]' | ConvertFrom-Json -DateKind Offset | ConvertTo-Json -Compress"#),
        native!("json-date-kinds-string", "ConvertFrom-Json", r#"'["2026-01-01T00:00:00.1234000Z","/Date(0)/"]' | ConvertFrom-Json -DateKind String | ConvertTo-Json -Compress"#),
        native!("json-runtime-file-roundtrip", "ConvertFrom-Json", r#"'{"z":{"雪":1.5},"a":[9223372036854775808,"2026-01-01T00:00:00Z"]}' | Set-Content 'runtime.json'; Get-Content 'runtime.json' -Raw | ConvertFrom-Json | ConvertTo-Json -Depth 32 -Compress"#),
        native!("json-runtime-variable-roundtrip", "ConvertFrom-Json", r#"'{"z":1,"a":2}' | Set-Content 'runtime.json'; $text=Get-Content 'runtime.json' -Raw; $data=ConvertFrom-Json -InputObject $text -AsHashtable; ConvertTo-Json -InputObject $data -Depth 32 -Compress"#),
        native!("json-filtered-objects-serialization", "ConvertTo-Json", r#"'[{"n":1},{"n":2}]' | ConvertFrom-Json | Where-Object { $_.n -gt 1 } | ConvertTo-Json -Compress"#),
        native!("json-callback-serialization", "ConvertTo-Json", r#"'[{"n":1},{"n":2}]' | ConvertFrom-Json | ForEach-Object { $_.n } | ConvertTo-Json -Compress"#),
        native!("json-projection-serialization", "ConvertTo-Json", r#"'{"z":1,"a":2}' | ConvertFrom-Json | Select-Object a,z | ConvertTo-Json -Compress"#),
        native!("json-expand-serialization", "ConvertTo-Json", r#"'{"z":{"b":1,"a":2}}' | ConvertFrom-Json | Select-Object -ExpandProperty z | ConvertTo-Json -Compress"#),
        native!("json-asarray-single", "ConvertTo-Json", r#"7 | ConvertTo-Json -AsArray -Compress"#),
        native!("json-asarray-pipeline", "ConvertTo-Json", r#"1,2 | ConvertTo-Json -AsArray -Compress"#),
        native!("json-asarray-explicit-array", "ConvertTo-Json", r#"ConvertTo-Json -InputObject @(1,2) -AsArray -Compress"#),
        native!("json-enumsasstrings-data", "ConvertTo-Json", r#"'{"s":"value","n":7}' | ConvertFrom-Json | ConvertTo-Json -EnumsAsStrings -Compress"#),
        native!("json-escape-nonascii", "ConvertTo-Json", r#"'{"雪":"🦀\n<>&\"\u0085"}' | ConvertFrom-Json | ConvertTo-Json -EscapeHandling EscapeNonAscii -Compress"#),
        native!("json-escape-html", "ConvertTo-Json", r#"'{"雪":"🦀\n<>&\"\u0085"}' | ConvertFrom-Json | ConvertTo-Json -EscapeHandling EscapeHtml -Compress"#),
        native!("json-multiline-source", "ConvertFrom-Json", r#"'{"z":1,','"a":2}' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-multiple-documents", "ConvertFrom-Json", r#"'1','[2,3]','{"z":4}' | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-runtime-config-properties", "ConvertFrom-Json", r#"'{"Name":"api","Enabled":true,"Port":8080,"Nested":{"Label":"blue"},"Items":[{"Name":"a"},{"Name":"b"}]}' | Set-Content 'config.json'; $config=Get-Content 'config.json' -Raw | ConvertFrom-Json; $config.Name; $config.Enabled; $config.Port; $config.Nested.Label; $config.Items.Name; $config.Missing"#),
        native!("json-runtime-config-projection", "ConvertFrom-Json", r#"'[{"Name":"api","Port":8080},{"Name":"web","Port":443}]' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json | Select-Object Name,Port"#),
        native!("json-runtime-config-expand", "ConvertFrom-Json", r#"'[{"Name":"api"},{"Name":"web"}]' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json | Select-Object -ExpandProperty Name"#),
        native!("json-runtime-config-filter-roundtrip", "ConvertTo-Json", r#"'[{"Name":"api","Enabled":true},{"Name":"web","Enabled":false}]' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json | Where-Object { $_.Enabled } | ConvertTo-Json -Compress"#),
        native!("json-runtime-default-serialize", "ConvertTo-Json", r#"'{"Name":"api","Port":8080,"Nested":{"Label":"blue"}}' | Set-Content 'config.json'; $config=Get-Content 'config.json' -Raw | ConvertFrom-Json; $config | ConvertTo-Json"#),
        native!("json-runtime-default-serialize-truncation", "ConvertTo-Json", r#"'{"a":{"b":{"c":{"value":7}}}}' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json | ConvertTo-Json -Compress"#),
        native!("json-runtime-default-serialize-inputobject", "ConvertTo-Json", r#"'{"Name":"api","Port":8080}' | Set-Content 'config.json'; $config=Get-Content 'config.json' -Raw | ConvertFrom-Json; ConvertTo-Json -InputObject $config -Compress"#),
        native!("json-runtime-empty-object-display", "ConvertFrom-Json", r#"'{}' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json"#),
        native!("json-runtime-nested-array-display", "ConvertFrom-Json", r#"'{"z":{"b":2,"a":1},"a":[null,true,"x",1,2],"b":[{"z":1,"a":2},[1,2]],"c":{"x":[1,2],"z":{"n":1}}}' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json"#),
        native!("json-runtime-mixed-display", "ConvertFrom-Json", r#"'[7,{"x":1},"text",{"z":2},[1,2],"2026-01-01T00:00:00Z"]' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json"#),
        native!("json-runtime-empty-mixed-display", "ConvertFrom-Json", r#"'[{},7,{},"text"]' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json"#),
        native!("json-runtime-ordered-display", "ConvertFrom-Json", r#"'{"z":{"b":2,"a":1},"list":[1,null,true,"text",5]}' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json -AsHashtable"#),
        native!("json-runtime-date-display", "ConvertFrom-Json", r#"'"2026-01-01T00:00:00Z"' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json"#),
        native!("json-runtime-date-offset-display", "ConvertFrom-Json", r#"'"2026-01-01T00:00:00.1234000+05:30"' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json -DateKind Offset"#),
        native!("json-runtime-date-table", "ConvertFrom-Json", r#"'{"d":"2026-01-01T00:00:00Z","n":7}' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json"#),
        native!("json-runtime-date-properties", "ConvertFrom-Json", r#"'{"Timestamp":"2026-01-01T12:34:56.1234000Z"}' | Set-Content 'config.json'; $config=Get-Content 'config.json' -Raw | ConvertFrom-Json; $config.Timestamp.Year; $config.Timestamp.Month; $config.Timestamp.Hour; $config.Timestamp.Millisecond; $config.Timestamp.DateTime; $config.Timestamp.Date | ConvertTo-Json -Compress"#),
        native!("json-runtime-array-member-nulls", "ConvertTo-Json", r#"'[{"Name":"a"},{"Other":"x"},{"Name":null},{"Name":["b","c"]}]' | Set-Content 'config.json'; $config=Get-Content 'config.json' -Raw | ConvertFrom-Json; $config.LongLength; $config.Rank; $config.IsFixedSize; $config.Name | ConvertTo-Json -Compress"#),
        native!("json-warning-success-only-pipeline", "ConvertTo-Json", r#"'{"z":{"a":1}}' | ConvertFrom-Json | ConvertTo-Json -Depth 0 -Compress | ConvertFrom-Json | Measure-Object"#),
        native!("json-warning-file-redirection", "ConvertTo-Json", r#"'{"z":{"a":1}}' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json | ConvertTo-Json -Depth 0 -Compress > 'result.txt'; Get-Content 'result.txt' -Raw"#),
        native!("json-warning-null-redirection", "ConvertTo-Json", r#"'{"z":{"a":1}}' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json | ConvertTo-Json -Depth 0 -Compress > $null; 'after'"#),
        native!("json-warning-assignment", "ConvertTo-Json", r#"$text='{"z":{"a":1}}' | ConvertFrom-Json | ConvertTo-Json -Depth 0 -Compress; $text; $text.Length"#),
        native!("json-warning-after-table", "ConvertTo-Json", r#"'{"a":1}' | ConvertFrom-Json; '{"z":{"a":1}}' | ConvertFrom-Json | ConvertTo-Json -Depth 0 -Compress"#),
        native!("json-warning-array-truncation", "ConvertTo-Json", r#"'[[1,2],[{"z":1,"a":2}],[null,true,"text",[7,8]]]' | ConvertFrom-Json -NoEnumerate | ConvertTo-Json -Depth 0 -Compress"#),
        native!("json-warning-ordered-truncation", "ConvertTo-Json", r#"'{"z":{"b":2,"a":1}}' | ConvertFrom-Json -AsHashtable | ConvertTo-Json -Depth 0 -Compress"#),
        native!("json-warning-offset-truncation", "ConvertTo-Json", r#"'{"z":{"d":"2026-01-01T00:00:00+05:30"}}' | ConvertFrom-Json -DateKind Offset | ConvertTo-Json -Depth 0 -Compress"#),
        native!("json-runtime-list-mixed-display", "ConvertFrom-Json", r#"'[{"a":1,"b":2,"c":3,"d":4,"e":5},7,"text",{"Name":"api"},"2026-01-01T00:00:00Z"]' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json"#),
        native!("json-runtime-scalar-members", "ConvertFrom-Json", r#"'{"Float":1.5,"Big":9223372036854775808,"When":"2026-01-01T00:00:00Z"}' | Set-Content 'config.json'; $config=Get-Content 'config.json' -Raw | ConvertFrom-Json; $config.Float.Count; $config.Big.IsEven; $config.When.Year"#),
        native!("json-warning-after-list", "ConvertTo-Json", r#"'{"a":1,"b":2,"c":3,"d":4,"e":5}' | ConvertFrom-Json; '{"z":{"a":1}}' | ConvertFrom-Json | ConvertTo-Json -Depth 0 -Compress"#),
        native!("json-runtime-list-dictionary", "ConvertFrom-Json", r#"'{"a":1,"b":2,"c":3,"d":4,"e":5}' | Set-Content 'config.json'; '{"z":7}' | Set-Content 'dictionary.json'; $config=Get-Content 'config.json' -Raw | ConvertFrom-Json; $dictionary=Get-Content 'dictionary.json' -Raw | ConvertFrom-Json -AsHashtable; $config; $dictionary"#),
        native!("json-runtime-config-first", "ConvertFrom-Json", r#"'[{"Name":"api"},{"Name":"web"}]' | Set-Content 'config.json'; Get-Content 'config.json' -Raw | ConvertFrom-Json | Select-Object -First 1 | ConvertTo-Json -Compress"#),
        native!("variables-case-insensitive", "language:variables", "$Word='ready'; $wORD; $count=7; $COUNT + 2"),
        native!("environment-child-only", "language:environment", "$env:NATIVE_PWSH_CASE_STATE; $env:NATIVE_PWSH_CASE_STATE='changed'; $env:NATIVE_PWSH_CASE_STATE; $env:NATIVE_PWSH_CASE_STATE=$null; $null -eq $env:NATIVE_PWSH_CASE_STATE"),
        native!("environment-empty-unicode", "language:environment", "$env:NATIVE_PWSH_CASE_STATE=''; $env:NATIVE_PWSH_CASE_STATE -eq ''; $env:NATIVE_PWSH_CASE_STATE='雪-café'; $env:NATIVE_PWSH_CASE_STATE"),
        native!("arrays-index-count", "language:arrays", "$a=@('first','second'); $a[1]; $a.Count; $a"),
        native!("hashtable-property", "language:hashtables", "$h=@{Name='ready'}; $h.Name; $h.Count"),
        native!("hashtable-default", "language:hashtables", "@{Name='ready'}"),
        native!("null-and-booleans", "language:null", "$null; $null -eq $null; $null -ne 'value'; $true; $false"),
        native!("interpolation", "language:interpolation", "$word='snow'; $n=7; \"$word-$n 雪\"; \"result:$(1 + 2)\""),
        native!("if-elseif-else", "language:if", "if ($false) { 'wrong' } elseif (2 -gt 1) { 'right' } else { 'wrong' }"),
        native!("foreach-statement", "language:foreach", "foreach ($item in @('alpha','beta')) { if ($item -eq 'alpha') { $item } else { 'other' } }"),
        native!("block-child-scope", "language:scope", "$word='outer'; & { $word='inner'; $word }; $word"),
        native!("comparison-and-arithmetic", "language:comparison", "'ALPHA' -eq 'alpha'; 3 -ge 2; 1 -lt 2; (2 -eq 2) -and (1 -ne 3); 9 - 2; -not $false"),
        native!("comparison-scalar-numeric-default", "language:comparison", "2 -eq 2; 2 -eq 3; 2 -ne 3; 2 -ne 2; 3 -gt 2; 2 -gt 3; 3 -ge 3; 2 -ge 3; 1 -lt 2; 2 -lt 1; 2 -le 2; 3 -le 2"),
        native!("comparison-scalar-numeric-insensitive", "language:comparison", "2 -ieq 2; 2 -ieq 3; 2 -ine 3; 2 -ine 2; 3 -igt 2; 2 -igt 3; 3 -ige 3; 2 -ige 3; 1 -ilt 2; 2 -ilt 1; 2 -ile 2; 3 -ile 2"),
        native!("comparison-scalar-numeric-sensitive", "language:comparison", "2 -ceq 2; 2 -ceq 3; 2 -cne 3; 2 -cne 2; 3 -cgt 2; 2 -cgt 3; 3 -cge 3; 2 -cge 3; 1 -clt 2; 2 -clt 1; 2 -cle 2; 3 -cle 2"),
        native!("comparison-scalar-string-default", "language:comparison", "'API' -eq 'api'; 'API' -ne 'api'; 'beta' -gt 'alpha'; 'beta' -ge 'beta'; 'alpha' -lt 'beta'; 'alpha' -le 'alpha'"),
        native!("comparison-scalar-string-insensitive", "language:comparison", "'API' -ieq 'api'; 'API' -ine 'api'; 'B' -igt 'a'; 'beta' -ige 'beta'; 'a' -ilt 'B'; 'alpha' -ile 'alpha'"),
        native!("comparison-scalar-string-sensitive", "language:comparison", "'API' -ceq 'api'; 'API' -cne 'api'; 'A' -cgt 'a'; 'A' -cge 'a'; 'a' -clt 'A'; 'a' -cle 'A'; 'a' -cgt 'a'; 'a' -clt 'a'; 'a' -cge 'a'; 'a' -cle 'a'"),
        native!("comparison-collection-numeric-default", "language:comparison", "@(1,2,3) -eq 2; @(1,2,3) -ne 2; @(1,2,3) -gt 2; @(1,2,3) -ge 2; @(1,2,3) -lt 2; @(1,2,3) -le 2"),
        native!("comparison-collection-numeric-insensitive", "language:comparison", "@(1,2,3) -ieq 2; @(1,2,3) -ine 2; @(1,2,3) -igt 2; @(1,2,3) -ige 2; @(1,2,3) -ilt 2; @(1,2,3) -ile 2"),
        native!("comparison-collection-numeric-sensitive", "language:comparison", "@(1,2,3) -ceq 2; @(1,2,3) -cne 2; @(1,2,3) -cgt 2; @(1,2,3) -cge 2; @(1,2,3) -clt 2; @(1,2,3) -cle 2"),
        native!("comparison-collection-string-default", "language:comparison", "@('A','a','b') -eq 'a'; @('A','a','b') -ne 'a'; @('A','a','b') -gt 'a'; @('A','a','b') -ge 'a'; @('A','a','b') -lt 'b'; @('A','a','b') -le 'a'"),
        native!("comparison-collection-string-insensitive", "language:comparison", "@('A','a','b') -ieq 'a'; @('A','a','b') -ine 'a'; @('A','a','b') -igt 'a'; @('A','a','b') -ige 'a'; @('A','a','b') -ilt 'b'; @('A','a','b') -ile 'a'"),
        native!("comparison-collection-string-sensitive", "language:comparison", "@('A','a','b') -ceq 'a'; @('A','a','b') -cne 'a'; @('A','a','b') -cgt 'a'; @('A','a','b') -cge 'a'; @('A','a','b') -clt 'A'; @('A','a','b') -cle 'A'"),
        native!("comparison-assignment-context", "language:comparison", "$items=@(1,2,3) -gt 1; $items; $items.Count; $same='API' -ceq 'api'; $same; $ordered='a' -clt 'A'; $ordered"),
        native!("comparison-if-context", "language:comparison", "if ((2 -eq 2) -and (3 -gt 2)) { 'numeric' }; if ('API' -ceq 'api') { 'wrong' } else { 'case-sensitive' }; if (('A' -cge 'a') -and ('a' -cle 'A')) { 'culture-order' }; if (@(1,2) -lt 2) { 'collection' }"),
        native!("comparison-foreach-context", "language:comparison", "foreach ($n in @(1,2,3)) { $n -le 2; $n -cge 2 }; foreach ($word in @('A','a')) { $word -ceq 'a' }"),
        native!("comparison-foreach-object-context", "ForEach-Object", "1,2,3 | ForEach-Object { $_ -gt 1; $_ -cle 2 }; 'A','a' | ForEach-Object { $_ -ceq 'a' }"),
        native!("comparison-output-expression-context", "Write-Output", "Write-Output (2 -ieq 2); Write-Output (3 -cgt 2); Write-Output (@(1,2,3) -ine 2); Write-Output ('API' -ceq 'api')"),
        native!("comparison-where-block-default", "Where-Object", "$items=@(1,2,3); $items | Where-Object { $_ -eq 2 }; $items | Where-Object { $_ -ne 2 }; $items | Where-Object { $_ -gt 2 }; $items | Where-Object { $_ -ge 2 }; $items | Where-Object { $_ -lt 2 }; $items | Where-Object { $_ -le 2 }"),
        native!("comparison-where-block-insensitive", "Where-Object", "$items=@(1,2,3); $items | Where-Object { $_ -ieq 2 }; $items | Where-Object { $_ -ine 2 }; $items | Where-Object { $_ -igt 2 }; $items | Where-Object { $_ -ige 2 }; $items | Where-Object { $_ -ilt 2 }; $items | Where-Object { $_ -ile 2 }"),
        native!("comparison-where-block-sensitive", "Where-Object", "$items=@(1,2,3); $items | Where-Object { $_ -ceq 2 }; $items | Where-Object { $_ -cne 2 }; $items | Where-Object { $_ -cgt 2 }; $items | Where-Object { $_ -cge 2 }; $items | Where-Object { $_ -clt 2 }; $items | Where-Object { $_ -cle 2 }"),
        native!("comparison-where-property-default", "Where-Object", "$rows=@(@{N=1},@{N=2},@{N=3}); $rows | Where-Object -Property N -Value 2 -EQ | Select-Object -ExpandProperty N; $rows | Where-Object N -NE 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -GT 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -GE 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -LT 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -LE 2 | Select-Object -ExpandProperty N"),
        native!("comparison-where-property-insensitive", "Where-Object", "$rows=@(@{N=1},@{N=2},@{N=3}); $rows | Where-Object N -IEQ 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -INE 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -IGT 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -IGE 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -ILT 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -ILE 2 | Select-Object -ExpandProperty N"),
        native!("comparison-where-property-sensitive", "Where-Object", "$rows=@(@{N=1;Name='API'},@{N=2;Name='api'},@{N=3;Name='web'}); $rows | Where-Object N -CEQ 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -CNE 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -CGT 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -CGE 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -CLT 2 | Select-Object -ExpandProperty N; $rows | Where-Object N -CLE 2 | Select-Object -ExpandProperty N; $rows | Where-Object Name -CEQ 'api' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -CNE 'api' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -CLT 'API' | Select-Object -ExpandProperty Name"),
        native!("comparison-null-equality", "language:comparison", "$null -eq $null; $null -ne 0; $null -ceq $null; 0 -cne $null; @(@($null,1) -eq $null).Count"),
        native!("fallback-select-calculated-property", "Select-Object", "'once' >> 'trace.txt'; 1,2 | Select-Object -Property @{Name='Adjusted';Expression={ $_ + 1 }}"),
        native!("membership-empty", "language:membership", "@() -contains 1; @() -notcontains 1; 1 -in @(); 1 -notin @()"),
        native!("membership-singleton", "language:membership", "@(7) -contains 7; @(7) -contains 8; 7 -in @(7); 8 -notin @(7)"),
        native!("membership-multiple", "language:membership", "@(1,2,3) -contains 2; @(1,2,3) -notcontains 9; 2 -in @(1,2,3); 9 -notin @(1,2,3)"),
        native!("membership-null", "language:membership", "@($null,'ready') -contains $null; @($null) -notcontains $null; $null -in @($null,'ready'); $null -notin @()"),
        native!("membership-numbers", "language:membership", "@(-3,0,7) -contains -3; @(-3,0,7) -notcontains 1; 0 -in @(-3,0,7); 7 -contains 7"),
        native!("membership-strings-default", "language:membership", "@('alpha','beta') -contains 'ALPHA'; 'BETA' -in @('alpha','beta'); @('alpha','beta') -notcontains 'gamma'; 'gamma' -notin @('alpha','beta')"),
        native!("membership-strings-insensitive", "language:membership", "@('alpha') -icontains 'ALPHA'; @('alpha') -inotcontains 'ALPHA'; 'ALPHA' -iin @('alpha'); 'ALPHA' -inotin @('alpha')"),
        native!("membership-strings-sensitive", "language:membership", "@('alpha') -ccontains 'ALPHA'; @('alpha') -cnotcontains 'ALPHA'; 'ALPHA' -cin @('alpha'); 'ALPHA' -cnotin @('alpha'); @('alpha') -ccontains 'alpha'; 'alpha' -cin @('alpha')"),
        native!("membership-scalar-not-substring", "language:membership", "'abc' -contains 'a'; 'abc' -contains 'abc'; 'alphabet' -contains 'alpha'; 'alpha' -in 'alphabet'; 'alphabet' -notcontains 'alpha'; 'alpha' -notin 'alphabet'"),
        native!("membership-variables", "language:membership", "$tags=@('api','web'); $needle='API'; $tags -contains $needle; $needle -in $tags"),
        native!("membership-null-scalar", "language:membership", "$null -contains $null; $null -contains 'ready'; 'ready' -in $null; $null -notin $null"),
        native!("membership-booleans", "language:membership", "@($true,$false) -contains $true; $false -in @($true); @($false) -notcontains $true"),
        native!("membership-numeric-string-coercion", "language:membership", "@(7) -contains '+007'; @(7) -contains ' 7 '; @(0) -contains ''; @(7) -contains 'missing'; 7 -in @('7')"),
        native!("membership-boolean-string-coercion", "language:membership", "@($true) -contains 'false'; @($false) -contains ''; @($true) -contains 2; @('True') -contains $true"),
        native!("membership-where-block-tags", "Where-Object", "@(@{Name='api-row';Tags=@('api','web')},@{Name='other-row';Tags=@('data')}) | Where-Object { $_.Tags -contains 'API' } | Select-Object -ExpandProperty Name"),
        native!("membership-where-simplified-tags", "Where-Object", "@(@{Name='api-row';Tags=@('api','web')},@{Name='other-row';Tags=@('data')}) | Where-Object Tags -Contains 'API' | Select-Object -ExpandProperty Name"),
        native!("membership-where-block-inverse", "Where-Object", "@(@{Name='api-row';Tags=@('api','web')},@{Name='other-row';Tags=@('data')}) | Where-Object { 'API' -in $_.Tags } | Select-Object -ExpandProperty Name"),
        native!("membership-where-simplified-negated", "Where-Object", "@(@{Name='api-row';Tags=@('api','web')},@{Name='other-row';Tags=@('data')}) | Where-Object Tags -NotContains 'API' | Select-Object -ExpandProperty Name"),
        native!("membership-where-block-conjunction", "Where-Object", "@(@{Name='api-row';Tags=@('api','web')},@{Name='other-row';Tags=@('data')}) | Where-Object { ($_.Tags -contains 'api') -and ($_.Name -eq 'api-row') } | Select-Object -ExpandProperty Name"),
        native!("membership-where-simplified-sensitive", "Where-Object", "@(@{Name='upper-row';Tags=@('API')},@{Name='lower-row';Tags=@('api')}) | Where-Object Tags -CContains 'API' | Select-Object -ExpandProperty Name"),
        native!("membership-where-named-tags", "Where-Object", "@(@{Name='api-row';Tags=@('api','web')},@{Name='other-row';Tags=@('data')}) | Where-Object -Property Tags -Value 'API' -Contains | Select-Object -ExpandProperty Name"),
        native!("membership-where-missing-null", "Where-Object", "@(@{Name='missing'},@{Name='tagged';Tags=@('api')}) | Where-Object Tags -Contains $null | Select-Object -ExpandProperty Name"),
        native!("membership-where-length-data", "Where-Object", "@(@{Name='missing'},@{Name='data';Length=@(1,2)}) | Where-Object Length -Contains 1 | Select-Object -ExpandProperty Name"),
        native!("membership-where-property-operator-family", "Where-Object", "$rows=@(@{Name='API';Tags=@('API')},@{Name='api';Tags=@('api')}); $rows | Where-Object Tags -CNotContains 'API' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -In @('API') | Select-Object -ExpandProperty Name; $rows | Where-Object Name -NotIn @('missing') | Select-Object -ExpandProperty Name; $rows | Where-Object Name -CIn @('API') | Select-Object -ExpandProperty Name; $rows | Where-Object Name -CNotIn @('API') | Select-Object -ExpandProperty Name; $rows | Where-Object Tags -IContains:$true 'API' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -IIn @('API') | Select-Object -ExpandProperty Name; $rows | Where-Object Name -INotIn @('missing') | Select-Object -ExpandProperty Name; $rows | Where-Object Tags -INotContains 'missing' | Select-Object -ExpandProperty Name"),
        fallback!("fallback-membership-unicode", "language:membership", "'once' >> 'trace.txt'; @('café') -contains 'CAFÉ'"),
        fallback!("fallback-membership-numeric-format", "language:membership", "'once' >> 'trace.txt'; @(7) -contains '7.0'"),
        native!("like-star", "language:wildcards", "'abc' -like '*a*'; 'source' -like 's*e'; 'source' -notlike 'x*'; 'alphabet' -like '*alpha*'"),
        native!("like-question", "language:wildcards", "'src' -like 's?c'; 'src' -like 's??c'"),
        native!("like-range-and-set", "language:wildcards", "'b' -like '[a-c]'; 'd' -like '[a-c]'; 'cat' -like '[bc]at'; 'B' -like '[a-c]'; 'B' -clike '[a-c]'"),
        native!("like-backtick-escapes", "language:wildcards", "'a*b' -like 'a`*b'; 'a?b' -like 'a`?b'; 'a[b' -like 'a`[b'; 'a`b' -like 'a``b'"),
        native!("like-case-default", "language:wildcards", "'API' -like 'a*'; 'API' -notlike 'a*'"),
        native!("like-case-insensitive", "language:wildcards", "'API' -ilike 'a*'; 'API' -inotlike 'a*'"),
        native!("like-case-sensitive", "language:wildcards", "'API' -clike 'a*'; 'API' -cnotlike 'a*'; 'API' -clike 'A*'"),
        native!("like-null-and-empty", "language:wildcards", "$null -like '*'; $null -like ''; $null -notlike '*'; '' -like '?'"),
        native!("like-string-collection", "language:wildcards", "@('api','web','API') -like 'a*'; @('api','web','API') -notlike 'a*'"),
        native!("like-collection-case-sensitive", "language:wildcards", "@('api','API') -clike 'a*'; @('api','API') -cnotlike 'a*'"),
        native!("like-empty-collection", "language:wildcards", "@() -like '*'; @() -notlike '*'; @('api') -like 'a*'"),
        native!("like-where-scalar-block", "Where-Object", "'api','web' | Where-Object { $_ -like 'a*' }"),
        native!("like-selected-object-block", "Where-Object", "Get-ChildItem | Select-Object -Property FullName | Where-Object { $_ -like '*src*' }"),
        native!("like-selected-property-named", "Where-Object", "Get-ChildItem | Select-Object -Property FullName | Where-Object -Property FullName -Like '*src*'"),
        native!("like-selected-property-positional", "Where-Object", "Get-ChildItem | Select-Object -Property FullName | Where-Object FullName -Like '*src*'"),
        native!("like-where-property-operator-family", "Where-Object", "$rows=@(@{Name='API'},@{Name='api'},@{Name='web'}); $rows | Where-Object Name -NotLike 'a*' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -CLike 'a*' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -CNotLike 'a*' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -ILike 'a*' | Select-Object -ExpandProperty Name; $rows | Where-Object Name -INotLike 'a*' | Select-Object -ExpandProperty Name"),
        fallback!("fallback-like-invalid-bracket", "language:wildcards", "'once' >> 'trace.txt'; 'text' -like '['"),
        fallback!("fallback-like-invalid-range", "language:wildcards", "'once' >> 'trace.txt'; 'b' -like '[z-a]'"),
        native!("fallback-where-comparison-set", "Where-Object", "'once' >> 'trace.txt'; 'api','web' | Where-Object Length -GT 2"),
        native!("fallback-where-regex-set", "Where-Object", "'once' >> 'trace.txt'; @(@{Name='api'},@{Name='web'}) | Where-Object -Property Name -Match '^a' | Select-Object -ExpandProperty Name"),
        native!("fallback-where-type-set", "Where-Object", "'once' >> 'trace.txt'; @{Name='api'} | Where-Object Name -Is [string] | Select-Object -ExpandProperty Name"),
        native!("regex-aliases", "language:regex", "'Ab' -match '^a'; 'Ab' -imatch '^a'; 'Ab' -cmatch '^a'; 'Ab' -notmatch '^a'; 'Ab' -inotmatch '^a'; 'Ab' -cnotmatch '^a'"),
        native!("regex-grammar", "language:regex", "'abc123' -cmatch '^(?:[a-z]+)(\\d{2,3})$'; $Matches[1]; 'a b' -cmatch '^a\\s\\w$'; 'abc' -cmatch 'a.c|xyz'; 'a.b' -cmatch 'a\\.b'"),
        native!("regex-captures", "language:regex", "'ab' -cmatch '(?<Name>a)(b)(c)?'; $Matches[0]; $Matches['0']; $Matches[1]; $Matches[2]; $Matches['name']; $Matches['NAME']; $Matches.Count; $Matches.Length"),
        native!("regex-empty-null", "language:regex", "'' -match ''; $Matches[0]; $Matches.Count; $null -cmatch '^$'; $Matches[0]; 'b' -cmatch '(a)?b'; $Matches[1]; $Matches.Count"),
        native!("regex-state-preservation", "language:regex", "'seed' -match '(seed)'; 'no' -match '^yes$'; $Matches[0]; 'no' -notmatch '^yes$'; $Matches[1]; 'new' -notmatch '(new)'; $Matches[1]; @('array','items') -match 'a'; $Matches[0]; @() -notmatch ''; $Matches[0]"),
        native!("regex-original-collection-values", "language:regex", "$a=@(1,22,$true,'False') -match '2|true'; $a; $a[0] -isnot [string]; $a[1] -is [bool]; @(0,'',$null) -notmatch '^$'"),
        native!("regex-assignment-if-foreach", "language:regex", "$r='abc' -match 'b'; $r; if ('abc' -cmatch '(a)') { $Matches[1] }; foreach ($x in 'ab','cd') { $x -match '[ac]'; $Matches[0] }; foreach ($x in @('ab','cd','aa') -match '^a') { $x }; Write-Output ('xyz' -cmatch 'y')"),
        native!("regex-child-scope", "language:regex", "'outer' -match '(outer)'; & { 'inner' -match '(inner)'; $Matches[1] }; $Matches[1]"),
        native!("regex-short-circuit-state", "language:regex", "'seed' -match '(seed)'; $false -and ('new' -match '(new)'); $Matches[1]; $true -or ('new' -match '(new)'); $Matches[1]; $true -and ('new' -match '(new)'); $Matches[1]"),
        native!("operator-where-regex-family", "Where-Object", "$r=@(@{Name='API'},@{Name='api'},@{Name='web'}); $r | Where-Object Name -Match '^api$' | Select-Object -ExpandProperty Name; $r | Where-Object Name -NotMatch '^api$' | Select-Object -ExpandProperty Name; $r | Where-Object Name -CMatch '^API$' | Select-Object -ExpandProperty Name; $r | Where-Object Name -CNotMatch '^API$' | Select-Object -ExpandProperty Name; $r | Where-Object -Property Name -IMatch:$true -Value '^api$' | Select-Object -ExpandProperty Name; $r | Where-Object Name -INotMatch '^api$' | Select-Object -ExpandProperty Name"),
        native!("operator-where-regex-block-state", "Where-Object", "'seed' -match 'seed'; @(@{Name='api'},@{Name='web'}) | Where-Object { $_.Name -match '^a' } | Select-Object -ExpandProperty Name; $Matches[0]; @(@{Name='new'},@{Name='other'}) | Where-Object Name -CMatch '^n' | Select-Object -ExpandProperty Name; $Matches[0]"),
        native!("operator-where-regex-collection", "Where-Object", "@(@{Name='yes';Tags=@(1,'api')},@{Name='no';Tags=@('web')},@{Name='empty';Tags=@()}) | Where-Object Tags -Match '^a' | Select-Object -ExpandProperty Name"),
        native!("type-primitive-aliases", "language:types", "'x' -is [string]; 'x' -is [System.String]; $true -is [bool]; $false -is [System.Boolean]; $null -is [object]; $null -isnot [string]; 1 -isnot [string]; 'x' -is 'string'"),
        native!("type-container-identity", "language:types", "@() -is [array]; @(1,2) -is [object[]]; @{Name='a'} -is [hashtable]; @{Name='a'} -is [System.Collections.Hashtable]; @{Name='a'} -is [pscustomobject]; @() -isnot [hashtable]; @(1,2) -is [object]"),
        native!("type-wide-integers", "language:types", "2147483648 -is [long]; 2147483648 -is [System.Int64]; 2147483648 -is [int]; -2147483649 -is [int32]; '1' -isnot [long]; $false -is [int]"),
        native!("type-assignment-if-foreach", "language:types", "$r='x' -is [string]; $r; if (@{} -is [hashtable]) { 'hash' }; foreach ($x in 'a',$true,@{},@(1,2)) { $x -is [string] }; Write-Output ('a' -isnot [bool])"),
        native!("operator-where-type-family", "Where-Object", "$r=@(@{Name='text';Data='x'},@{Name='bool';Data=$true},@{Name='array';Data=@(1,2)},@{Name='missing'}); $r | Where-Object Data -Is [string] | Select-Object -ExpandProperty Name; $r | Where-Object -Property Data -IsNot -Value 'string' | Select-Object -ExpandProperty Name; @(@{Name='array';Data=@(1,2)},@{Name='text';Data='x'}) | Where-Object { $_.Data -is [array] } | Select-Object -ExpandProperty Name"),
        native!("regex-native-error-no-replay", "language:regex", "'once' >> 'trace.txt'; 'seed' -match '(seed)'; Write-Error 'catalog boom' -ErrorAction Stop; 'unreachable' >> 'trace.txt'"),
        fallback!("fallback-regex-backreference", "language:regex", "'once' >> 'trace.txt'; 'aa' -match '(a)\\1'"),
        fallback!("fallback-regex-lookahead-dead", "language:regex", "'once' >> 'trace.txt'; if ($false) { 'aa' -match 'a(?=a)' }; 'done'"),
        fallback!("fallback-regex-options-nested", "language:regex", "'once' >> 'trace.txt'; @('a') | Where-Object { $_ -match '(?i)a' }"),
        fallback!("fallback-regex-repeated-captures", "language:regex", "'once' >> 'trace.txt'; 'aba' -match '(a(b)?)+'; $Matches[2]"),
        fallback!("fallback-regex-unicode-fold", "language:regex", "'once' >> 'trace.txt'; 'ſ' -match 's'"),
        fallback!("fallback-regex-unicode-pattern", "language:regex", "'once' >> 'trace.txt'; 'café' -cmatch 'é'"),
        fallback!("fallback-regex-utf16-dot", "language:regex", "'once' >> 'trace.txt'; '😀' -cmatch '^.$'"),
        fallback!("fallback-regex-final-newline", "language:regex", "'once' >> 'trace.txt'; \"a`n\" -cmatch 'a$'"),
        fallback!("fallback-regex-invalid", "language:regex", "'once' >> 'trace.txt'; 'a' -match '['"),
        fallback!("fallback-regex-uninitialized-captures", "language:regex", "'once' >> 'trace.txt'; 'a' -match 'b'; $Matches[0]"),
        fallback!("fallback-regex-skipped-initialization", "language:regex", "'once' >> 'trace.txt'; $false -and ('a' -match 'a'); $Matches[0]"),
        fallback!("fallback-regex-capture-proof", "language:regex", "'once' >> 'trace.txt'; '[' -match '.'; 'a' -match $Matches[0]"),
        fallback!("fallback-regex-operand-mutation", "language:regex", "'once' >> 'trace.txt'; $x='é'; $x -cmatch $($x='a'; '.')"),
        native!("fallback-type-int-provenance", "language:types", "'once' >> 'trace.txt'; 1 -is [long]"),
        native!("fallback-type-unknown-clr", "language:types", "'once' >> 'trace.txt'; 'x' -is [datetime]"),
        native!("fallback-type-unimplemented-clr", "language:types", "'once' >> 'trace.txt'; 'x' -is [version]"),
        native!("fallback-where-presence-set", "Where-Object", "'once' >> 'trace.txt'; @(@{Name='missing'},@{Name='present';Enabled=$true}) | Where-Object -Not -Property Enabled | Select-Object -ExpandProperty Name"),
        native!("redirection-append", "language:redirection", "'first' > 'redirect.txt'; 'second' >> 'redirect.txt'; Get-Content 'redirect.txt' -Raw"),
        native!("redirection-object", "language:redirection", "Get-Item 'alpha.txt' > 'table.txt'; Get-Content 'table.txt' -Raw"),
        native!("redirection-error-file", "language:errors", "Write-Error 'catalog boom' 2> 'error.txt'; Get-Content 'error.txt' -Raw"),
        native!("success-status", "language:status", "Write-Output 'ready'; $?; Test-Path 'missing.txt'; $?"),
        native!("explicit-exit", "language:exit", "'before' > 'before.txt'; 'ready'; exit 23; 'after' > 'after.txt'"),
        fallback!("fallback-throw-once", "fallback:throw", "'once' >> 'trace.txt'; throw 'catalog boom'; 'unreachable' >> 'trace.txt'"),
        fallback!("fallback-dotnet-once", "fallback:dotnet", "'once' >> 'trace.txt'; [Console]::WriteLine('{0}', 'dotnet'); exit 17"),
        fallback!("fallback-unknown-select-property", "fallback:unknown-command", "'once' >> 'trace.txt'; Get-ChildItem | Select-Property -Property FullName"),
        Case {
            id: "fallback-stdin",
            feature: "fallback:stdin",
            source: "[Console]::In.ReadToEnd()",
            route: ExpectedRoute::Fallback,
            stdin: Some(b"alpha\nbeta\n"),
            invocation: None,
        },
        filesystem_case!(Fallback, "fallback-filesystem-depth", "Get-ChildItem", "'once' >> 'trace.txt'; if ($false) { Get-ChildItem 'subdir' -Depth -1 }; 'done'"),
        filesystem_case!(Native, "gci-recursive-intermediate", "Get-ChildItem", r"Get-ChildItem '*\*.txt' -Recurse -Name"),
        filesystem_case!(Native, "gci-recursive-wildcard-objects", "Get-ChildItem", r"Get-ChildItem 'subdir\*.txt' -Recurse"),
        filesystem_case!(Native, "gci-filter-dot", "Get-ChildItem", "Get-ChildItem 'subdir' -Filter 'nested.*' -Name"),
        filesystem_case!(Native, "gci-unicode-provider-prefix", "Get-ChildItem", r"Get-ChildItem 'data\雪*' -Name"),
        filesystem_case!(Native, "gci-include-file", "Get-ChildItem", "Get-ChildItem 'subdir' -Include '*.txt' -File -Name"),
        filesystem_case!(Native, "gci-include-wildcard-object", "Get-ChildItem", r"Get-ChildItem 'subdir\*' -Include '*.txt'"),
        fallback!("fallback-filesystem-follow-symlink", "Get-ChildItem", "'once' >> 'trace.txt'; if ($false) { Get-ChildItem 'subdir' -Recurse -FollowSymlink }; 'done'"),
    ];
    CASES
}

#[derive(Clone, Copy, Debug)]
pub enum Backend {
    Native,
    Pwsh,
}

#[derive(Debug)]
pub struct Observation {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
    pub elapsed: Duration,
    pub spawn: Duration,
    pub containment: Duration,
    pub run_after_resume: Duration,
    pub filesystem: Value,
}

const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OUTPUT: usize = 1024 * 1024;
const FIXED_SECONDS: u64 = 1_704_164_640;
static NEXT: AtomicU64 = AtomicU64::new(0);

pub struct Sandbox {
    root: PathBuf,
    owner: Vec<u8>,
    environment: BTreeMap<OsString, OsString>,
    oracle: PathBuf,
    checked_fallbacks: BTreeSet<(PathBuf, &'static str)>,
    module_cache: Option<PathBuf>,
    oracle_free: bool,
}

impl Sandbox {
    #[allow(dead_code)]
    pub fn use_captured_profile(&mut self) {
        for (name, value) in [
            ("TERM", "dumb"),
            ("NO_COLOR", "1"),
            ("DOTNET_SYSTEM_GLOBALIZATION_USENLS", "0"),
            ("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT", "0"),
        ] {
            self.environment.insert(name.into(), value.into());
        }
    }

    fn reject_native_before_effects(&mut self, executable: &Path, case: &Case) -> io::Result<()> {
        if case.route != ExpectedRoute::Fallback
            || !cases()
                .iter()
                .any(|known| known.id == case.id && known.source == case.source)
        {
            return Err(io::Error::other(
                "expected a declared fallback catalog case",
            ));
        }
        self.reset()?;
        let before = snapshot(&self.root.join("slot"))?;
        let mut command = self.command(executable);
        command
            .args(["--mode", "native-only"])
            .args(
                case.invocation
                    .unwrap_or(&["-nop", "-noni", "-Command", case.source]),
            );
        let output = bounded_output(command, None)?;
        if output.exit_code != Some(65)
            || !output.stdout.is_empty()
            || snapshot(&self.root.join("slot"))? != before
        {
            return Err(io::Error::other(format!(
                "{}: native-only must reject before effects",
                case.id
            )));
        }
        Ok(())
    }

    pub fn new() -> io::Result<Self> {
        Self::with_module_cache(false)
    }

    pub fn with_module_cache(reuse: bool) -> io::Result<Self> {
        let mut environment: BTreeMap<_, _> = std::env::vars_os().collect();
        environment.insert("NATIVE_PWSH_CASE_STATE".into(), "inherited".into());
        let oracle = resolve_oracle(&environment)?;
        Self::with_configuration(environment, oracle, reuse, false)
    }

    /// Captured-reference tests must not resolve, probe, or launch a real oracle.
    #[allow(dead_code)]
    pub fn without_oracle() -> io::Result<Self> {
        let mut environment: BTreeMap<_, _> = std::env::vars_os().collect();
        environment.insert("NATIVE_PWSH_CASE_STATE".into(), "inherited".into());
        Self::with_configuration(
            environment,
            PathBuf::from(r"C:\native-pwsh-deliberately-absent\pwsh.exe"),
            false,
            true,
        )
    }

    fn with_configuration(
        environment: BTreeMap<OsString, OsString>,
        oracle: PathBuf,
        reuse: bool,
        oracle_free: bool,
    ) -> io::Result<Self> {
        // Respect the caller's configured temporary volume. Never reuse a
        // pre-existing directory, including another run's abandoned fixture.
        let parent = std::env::temp_dir();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let owner = format!(
            "{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
        .into_bytes();
        let root = parent.join(format!("case-fixture-{}", String::from_utf8_lossy(&owner)));
        fs::create_dir(&root)?;
        let root = root.canonicalize()?;
        fs::write(root.join(".owner"), &owner)?;
        let mut sandbox = Self {
            root,
            owner,
            environment,
            oracle,
            checked_fallbacks: BTreeSet::new(),
            module_cache: None,
            oracle_free,
        };
        if reuse {
            let directory = sandbox.root.join("module-cache");
            fs::create_dir(&directory)?;
            sandbox.module_cache = Some(directory.join("analysis.cache"));
        }
        sandbox.reset()?;
        Ok(sandbox)
    }

    pub fn with_cache_seed(seed: Option<&[u8]>) -> io::Result<Self> {
        let sandbox = Self::with_module_cache(seed.is_some())?;
        if let Some(seed) = seed {
            if seed.is_empty() || seed.len() > 16 * 1024 * 1024 {
                return Err(io::Error::other("invalid module-cache seed size"));
            }
            fs::write(sandbox.module_cache.as_ref().unwrap(), seed)?;
        }
        Ok(sandbox)
    }

    fn verify_owner(&self) -> io::Result<()> {
        if self.root.canonicalize()? != self.root
            || is_link(&fs::symlink_metadata(&self.root)?)
            || fs::read(self.root.join(".owner"))? != self.owner
        {
            return Err(io::Error::other(
                "refusing to alter an unowned fixture root",
            ));
        }
        Ok(())
    }

    fn command(&self, executable: &Path) -> Command {
        let slot = self.root.join("slot");
        let runtime = self.root.join("runtime-temp");
        let mut command = Command::new(executable);
        command
            .current_dir(slot.join("work"))
            .env_clear()
            .envs(&self.environment)
            .env("TEMP", &runtime)
            .env("TMP", &runtime)
            .env("TMPDIR", &runtime)
            .env(
                "PSModuleAnalysisCachePath",
                self.module_cache
                    .as_ref()
                    .cloned()
                    .unwrap_or_else(|| runtime.join("NUL")),
            )
            .env("POWERSHELL_UPDATECHECK", "Off")
            .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn reset(&mut self) -> io::Result<()> {
        self.verify_owner()?;
        let runtime = self.root.join("runtime-temp");
        if runtime.try_exists()? {
            remove_owned_tree(&runtime)?;
        }
        fs::create_dir(&runtime)?;
        let slot = self.root.join("slot");
        if slot.try_exists()? {
            remove_owned_tree(&slot)?;
        }
        fs::create_dir(&slot)?;
        let work = slot.join("work");
        fs::create_dir(&work)?;
        for directory in [
            "subdir",
            "subdir\\deep",
            "data",
            "data\\literal[1]",
            "remove-tree",
            "src",
        ] {
            fs::create_dir(work.join(directory))?;
        }
        fs::write(slot.join("parent.txt"), b"owned parent\r\n")?;
        for (name, bytes) in [
            ("alpha.txt", b"alpha\r\n".as_slice()),
            ("beta.txt", b"beta\r\n".as_slice()),
            ("empty.txt", b"".as_slice()),
            ("copy-source.txt", b"copy payload\r\n".as_slice()),
            ("move-source.txt", b"move payload\r\n".as_slice()),
            ("rename-source.txt", b"rename payload\r\n".as_slice()),
            ("remove-source.txt", b"remove payload\r\n".as_slice()),
            ("subdir\\nested.txt", b"nested\r\n".as_slice()),
            ("subdir\\deep\\last.txt", b"last\r\n".as_slice()),
            ("data\\literal[1].txt", b"literal brackets\r\n".as_slice()),
            (
                "data\\literal[1]\\inside.txt",
                b"escaped parent\r\n".as_slice(),
            ),
            ("data\\雪.txt", b"unicode filename\r\n".as_slice()),
            (
                "data\\lines.txt",
                b"alpha\r\nbeta\r\nalphabet\r\n".as_slice(),
            ),
            ("remove-tree\\leaf.txt", b"disposable\r\n".as_slice()),
            ("src\\module.txt", b"synthetic source\r\n".as_slice()),
            ("cli-script.ps1", b"'file'; $args; exit 23\r\n".as_slice()),
        ] {
            fs::write(work.join(name), bytes)?;
        }
        let mut hidden = File::options();
        hidden.create_new(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            hidden.attributes(0x2);
        }
        hidden
            .open(work.join("hidden.txt"))?
            .write_all(b"hidden\r\n")?;
        fix_times(&slot)?;
        if fs::read(slot.join("parent.txt"))? != b"owned parent\r\n" {
            return Err(io::Error::other(
                "fixture parent sentinel was not seeded correctly",
            ));
        }
        Ok(())
    }

    pub fn run(
        &mut self,
        executable: &Path,
        case: &Case,
        backend: Backend,
    ) -> io::Result<Observation> {
        if self.oracle_free
            && (!matches!(backend, Backend::Native) || case.route != ExpectedRoute::Native)
        {
            return Err(io::Error::other(
                "oracle-free fixtures require a native-only catalog case",
            ));
        }
        // Do not turn this fixture runner into an arbitrary-script execution API.
        if !cases().iter().any(|known| {
            known.id == case.id
                && known.feature == case.feature
                && known.source == case.source
                && known.route == case.route
                && known.stdin == case.stdin
                && known.invocation == case.invocation
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown catalog case",
            ));
        }
        self.reset()?;
        if matches!(backend, Backend::Native) && case.route == ExpectedRoute::Fallback {
            let key = (executable.to_path_buf(), case.id);
            if !self.checked_fallbacks.contains(&key) {
                if case.id.starts_with("json-")
                    || matches!(case.feature, "language:v1" | "language:grammar-boundaries")
                {
                    self.reject_native_before_effects(executable, case)?;
                }
                let mut explain = self.command(executable);
                explain
                    .args(["--mode", "auto", "--explain", "--fallback-pwsh"])
                    .arg(&self.oracle)
                    .args(
                        case.invocation
                            .unwrap_or(&["-nop", "-noni", "-Command", case.source]),
                    );
                let before = snapshot(&self.root.join("slot"))?;
                let output = bounded_output(explain, None)?;
                let route: Value =
                    serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;
                if output.exit_code != Some(0)
                    || !output.stderr.is_empty()
                    || route["mode"] != "fallback"
                    || route["execution"] != false
                    || snapshot(&self.root.join("slot"))? != before
                {
                    return Err(io::Error::other(format!(
                        "{}: expected effect-free fallback preflight, got {route}; stderr={:?}",
                        case.id,
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
                self.checked_fallbacks.insert(key);
                // Even effect-free explain must not share a directory instance
                // with the launch whose behavior/timing is being recorded.
                self.reset()?;
            }
        }
        let mut command = self.command(executable);
        match backend {
            Backend::Native => {
                command
                    .args([
                        "--mode",
                        match case.route {
                            ExpectedRoute::Native => "native-only",
                            ExpectedRoute::Fallback => "auto",
                        },
                        "--fallback-pwsh",
                    ])
                    .arg(&self.oracle)
                    .args(
                        case.invocation
                            .unwrap_or(&["-nop", "-noni", "-Command", case.source]),
                    );
            }
            Backend::Pwsh => {
                command.args(case.invocation.unwrap_or(&[
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    case.source,
                ]));
            }
        }
        let output = bounded_output(command, case.stdin)?;
        if fs::read(self.root.join("slot").join("parent.txt")).map_err(|error| {
            io::Error::other(format!(
                "semantic fixture parent sentinel disappeared: {error}"
            ))
        })? != b"owned parent\r\n"
        {
            return Err(io::Error::other("semantic fixture parent sentinel changed"));
        }
        let filesystem = snapshot(&self.root.join("slot"))?;
        Ok(Observation {
            stdout: output.stdout,
            stderr: output.stderr,
            exit_code: output.exit_code,
            elapsed: output.elapsed,
            spawn: output.spawn,
            containment: output.containment,
            run_after_resume: output.run_after_resume,
            filesystem,
        })
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let result = self
            .verify_owner()
            .and_then(|_| remove_owned_tree(&self.root));
        if let Err(error) = result {
            let message = format!(
                "Failed to clean owned fixture {}: {error}",
                self.root.display()
            );
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

#[cfg(test)]
mod module_cache_tests {
    #[test]
    fn reusable_cache_is_owned_survives_workspace_reset_and_is_removed_with_fixture() {
        use super::*;

        let mut fixture = Sandbox::with_cache_seed(Some(b"owned cache fixture")).unwrap();
        let root = fixture.root.clone();
        let cache = fixture.module_cache.clone().unwrap();
        assert!(cache.starts_with(&root));
        assert!(!cache.starts_with(root.join("slot")));
        let before = snapshot(&root.join("slot")).unwrap();
        fixture.reset().unwrap();
        assert_eq!(fs::read(&cache).unwrap(), b"owned cache fixture");
        assert_eq!(snapshot(&root.join("slot")).unwrap(), before);
        let command = fixture.command(Path::new("not-executed.exe"));
        let configured = command.get_envs().find_map(|(name, value)| {
            name.to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("PSModuleAnalysisCachePath"))
                .then_some(value)
                .flatten()
        });
        assert_eq!(configured, Some(cache.as_os_str()));
        drop(fixture);
        assert!(!root.exists());
        assert!(Sandbox::new().unwrap().module_cache.is_none());
    }

    #[test]
    fn child_temporary_cleanup_cannot_remove_the_semantic_parent_fixture() {
        use super::*;

        let fixture = Sandbox::new().unwrap();
        let slot = fixture.root.join("slot");
        let runtime = fixture.root.join("runtime-temp");
        fs::write(runtime.join("owned-runtime-scratch.tmp"), b"disposable").unwrap();
        let before = snapshot(&slot).unwrap();
        let mut command = fixture.command(&fixture.oracle);
        command.env("NATIVE_PWSH_TEST_OWNED_TEMP", &runtime);
        command.args([
            "-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "if($env:TEMP -cne $env:NATIVE_PWSH_TEST_OWNED_TEMP){throw 'TEMP ownership mismatch'}; Remove-Item -LiteralPath (Join-Path $env:TEMP 'owned-runtime-scratch.tmp') -Force",
        ]);
        let output = bounded_output(command, None).unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert!(!runtime.join("owned-runtime-scratch.tmp").exists());
        assert_eq!(snapshot(&slot).unwrap(), before);
        assert_eq!(
            fs::read(slot.join("parent.txt")).unwrap(),
            b"owned parent\r\n"
        );
    }
}

#[allow(dead_code)]
pub fn module_cache_seed(executable: &Path) -> io::Result<Vec<u8>> {
    // PowerShell queues cache serialization after ten seconds plus a three-
    // second quiet period. Ordinary short command warmups need not persist it.
    const SOURCE: &str = "Get-Command -Name Get-ChildItem,Get-Content,Select-String,Sort-Object,Measure-Object,ConvertFrom-Json,ConvertTo-Json | Out-Null; Start-Sleep -Seconds 15";
    let sandbox = Sandbox::with_module_cache(true)?;
    let mut command = sandbox.command(executable);
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        SOURCE,
    ]);
    let output = bounded_output(command, None)?;
    if output.exit_code != Some(0) || !output.stdout.is_empty() || !output.stderr.is_empty() {
        return Err(io::Error::other("module-cache preparation failed"));
    }
    let seed = fs::read(sandbox.module_cache.as_ref().unwrap()).map_err(|error| {
        io::Error::other(format!(
            "module-cache preparation did not persist a cache: {error}"
        ))
    })?;
    if seed.is_empty() || seed.len() > 16 * 1024 * 1024 {
        return Err(io::Error::other("invalid prepared module-cache size"));
    }
    Ok(seed)
}

pub fn oracle_identity(executable: &Path) -> io::Result<Value> {
    const SOURCE: &str = "[pscustomobject]@{Version=$PSVersionTable.PSVersion.ToString();Home=$PSHOME;Framework=[Runtime.InteropServices.RuntimeInformation]::FrameworkDescription;Culture=[cultureinfo]::CurrentCulture.Name}|ConvertTo-Json -Compress";
    let mut sandbox = Sandbox::new()?;
    sandbox.reset()?;
    let before = snapshot(&sandbox.root.join("slot"))?;
    let mut command = sandbox.command(executable);
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        SOURCE,
    ]);
    let output = bounded_output(command, None)?;
    if output.exit_code != Some(0) || !output.stderr.is_empty() {
        return Err(io::Error::other(format!(
            "isolated pwsh identity probe failed: exit={:?}, stderr={:?}",
            output.exit_code,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let identity: Value = serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;
    for key in ["Version", "Home", "Framework", "Culture"] {
        let value = identity[key]
            .as_str()
            .ok_or_else(|| io::Error::other(format!("pwsh identity omitted string {key}")))?;
        if key != "Culture" && value.is_empty() {
            return Err(io::Error::other(format!(
                "pwsh identity returned empty {key}"
            )));
        }
    }
    if snapshot(&sandbox.root.join("slot"))? != before {
        return Err(io::Error::other(
            "readonly pwsh identity probe changed its fixture",
        ));
    }
    Ok(identity)
}

fn resolve_oracle(environment: &BTreeMap<OsString, OsString>) -> io::Result<PathBuf> {
    let requested = environment
        .get(&OsString::from("PWSH_TEST_ORACLE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("pwsh"));
    let context =
        native_pwsh::Context::from_snapshot(std::env::current_dir()?, environment.clone());
    // The existing resolver also dereferences Windows application-execution aliases,
    // which cannot be opened/canonicalized as ordinary executable files.
    let resolved = if requested.is_absolute() || requested.components().count() > 1 {
        native_pwsh::process::resolve_fallback(&context, Some(&requested))
            .map_err(|error| error.to_string())
    } else {
        native_pwsh::process::resolve_executable(&requested.to_string_lossy(), &context)
            .map_err(|error| error.to_string())
    };
    resolved.map_err(|reason| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("real pwsh required; set PWSH_TEST_ORACLE: {reason}"),
        )
    })
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn remove_owned_tree(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        if !is_link(&metadata) {
            for entry in fs::read_dir(path)? {
                remove_owned_tree(&entry?.path())?;
            }
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

fn fix_times(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) {
        return Err(io::Error::other("fixture links are forbidden"));
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            fix_times(&entry?.path())?;
        }
    }
    let fixed = UNIX_EPOCH + Duration::from_secs(FIXED_SECONDS);
    let mut options = File::options();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.access_mode(0x100).custom_flags(0x0200_0000);
    }
    #[cfg(not(windows))]
    options.read(true);
    options
        .open(path)?
        .set_times(FileTimes::new().set_modified(fixed).set_accessed(fixed))
}

fn snapshot(root: &Path) -> io::Result<Value> {
    fn visit(root: &Path, path: &Path, entries: &mut Map<String, Value>) -> io::Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        if is_link(&metadata) {
            return Err(io::Error::other("snapshot refuses to follow fixture links"));
        }
        let relative = path.strip_prefix(root).map_err(io::Error::other)?;
        let name = relative
            .to_str()
            .ok_or_else(|| io::Error::other("non-Unicode fixture filename"))?;
        #[cfg(windows)]
        let attributes = {
            use std::os::windows::fs::MetadataExt;
            metadata.file_attributes()
        };
        #[cfg(not(windows))]
        let attributes = metadata.permissions().readonly() as u32;
        if metadata.is_dir() {
            entries.insert(
                name.into(),
                json!({"kind":"directory","attributes":attributes}),
            );
            for entry in fs::read_dir(path)? {
                visit(root, &entry?.path(), entries)?;
            }
        } else if metadata.is_file() {
            if metadata.len() > MAX_OUTPUT as u64 {
                return Err(io::Error::other("fixture file exceeds snapshot limit"));
            }
            entries.insert(
                name.into(),
                json!({"kind":"file","attributes":attributes,"bytes":fs::read(path)?}),
            );
        } else {
            return Err(io::Error::other("unexpected fixture file kind"));
        }
        Ok(())
    }
    let mut entries = Map::new();
    // Modification times of newly created/changed targets intentionally are not
    // compared. Seed times are fixed solely for deterministic default formatting.
    visit(root, root, &mut entries)?;
    Ok(Value::Object(entries))
}

enum ReadEvent {
    Bytes(bool, Vec<u8>),
    Done,
    Error(io::Error),
}

struct RunningChild {
    child: Child,
    job: Job,
    reaped: bool,
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        if !self.reaped {
            self.job.terminate();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct TimedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
    elapsed: Duration,
    spawn: Duration,
    containment: Duration,
    run_after_resume: Duration,
}

fn bounded_output(mut command: Command, input: Option<&[u8]>) -> io::Result<TimedOutput> {
    let job = Job::new()?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0004); // CREATE_SUSPENDED
    }
    let start = Instant::now();
    let child = command.spawn()?;
    let spawned = Instant::now();
    let mut running = RunningChild {
        child,
        job,
        reaped: false,
    };
    let resumed = running.job.assign_and_resume(&running.child)?;
    let stdout = running
        .child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout"))?;
    let stderr = running
        .child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr"))?;
    let stdin = running
        .child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing stdin"))?;
    let (sender, receiver) = mpsc::sync_channel(16);
    std::thread::scope(|scope| {
        for (is_stderr, mut pipe) in [
            (false, Box::new(stdout) as Box<dyn Read + Send>),
            (true, Box::new(stderr) as Box<dyn Read + Send>),
        ] {
            let sender = sender.clone();
            scope.spawn(move || {
                let result = (|| {
                    let mut buffer = [0; 8192];
                    loop {
                        let count = pipe.read(&mut buffer)?;
                        if count == 0 {
                            break;
                        }
                        if sender
                            .send(ReadEvent::Bytes(is_stderr, buffer[..count].to_vec()))
                            .is_err()
                        {
                            return Ok::<(), io::Error>(());
                        }
                    }
                    Ok(())
                })();
                let _ = sender.send(match result {
                    Ok(()) => ReadEvent::Done,
                    Err(error) => ReadEvent::Error(error),
                });
            });
        }
        drop(sender);
        let result = (|| {
            let mut stdin = stdin;
            if let Some(input) = input {
                if input.len() > 4096 {
                    return Err(io::Error::other("catalog stdin exceeds limit"));
                }
                stdin.write_all(input)?;
            }
            drop(stdin);
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut done = 0;
            let mut status = None;
            while done < 2 || status.is_none() {
                if start.elapsed() >= TIMEOUT {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "catalog process timed out",
                    ));
                }
                match receiver.recv_timeout(Duration::from_millis(5)) {
                    Ok(ReadEvent::Bytes(is_stderr, bytes)) => {
                        if stdout.len() + stderr.len() + bytes.len() > MAX_OUTPUT {
                            return Err(io::Error::other("catalog process output exceeds limit"));
                        }
                        if is_stderr {
                            stderr.extend(bytes);
                        } else {
                            stdout.extend(bytes);
                        }
                    }
                    Ok(ReadEvent::Done) => done += 1,
                    Ok(ReadEvent::Error(error)) => return Err(error),
                    Err(mpsc::RecvTimeoutError::Disconnected) if done < 2 => {
                        return Err(io::Error::other("catalog output reader disconnected"));
                    }
                    Err(_) => {}
                }
                if status.is_none() {
                    status = running.child.try_wait()?;
                }
                if done == 2 && status.is_none() {
                    // Output EOF can precede process teardown. This conditional
                    // sleep can quantize exit observation on Windows; it is not
                    // an unconditional per-invocation delay.
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let completed = Instant::now();
            running.reaped = true;
            Ok(TimedOutput {
                stdout,
                stderr,
                exit_code: status.and_then(|status| status.code()),
                elapsed: completed.duration_since(start),
                spawn: spawned.duration_since(start),
                containment: resumed.duration_since(spawned),
                run_after_resume: completed.duration_since(resumed),
            })
        })();
        if result.is_err() {
            // Kill before joining pipe readers; otherwise a descendant holding a
            // pipe could make timeout handling itself block indefinitely.
            running.job.terminate();
            let _ = running.child.kill();
            let _ = running.child.wait();
            running.reaped = true;
        }
        drop(receiver);
        result
    })
}

#[cfg(windows)]
struct Job(*mut std::ffi::c_void);

#[cfg(windows)]
mod winjob {
    use std::ffi::c_void;
    #[repr(C)]
    pub struct Limits {
        pub process_time: i64,
        pub job_time: i64,
        pub flags: u32,
        pub minimum_working_set: usize,
        pub maximum_working_set: usize,
        pub active_processes: u32,
        pub affinity: usize,
        pub priority: u32,
        pub scheduling: u32,
        pub io: [u64; 6],
        pub process_memory: usize,
        pub job_memory: usize,
        pub peak_process_memory: usize,
        pub peak_job_memory: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        pub fn SetInformationJobObject(
            job: *mut c_void,
            class: i32,
            data: *const c_void,
            size: u32,
        ) -> i32;
        pub fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        pub fn TerminateJobObject(job: *mut c_void, code: u32) -> i32;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        pub fn ResumeThread(thread: *mut c_void) -> u32;
    }
}

#[cfg(windows)]
impl Job {
    fn new() -> io::Result<Self> {
        // SAFETY: Create an unnamed, private job and configure its correctly sized
        // C-layout limit structure. The owning wrapper closes the handle.
        unsafe {
            let handle = winjob::CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            let mut limits: winjob::Limits = std::mem::zeroed();
            limits.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            if winjob::SetInformationJobObject(
                handle,
                9,
                (&limits as *const winjob::Limits).cast(),
                std::mem::size_of::<winjob::Limits>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }
    fn assign_and_resume(&self, child: &Child) -> io::Result<Instant> {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::ChildExt;
        // SAFETY: Both handles are live and owned by this invocation.
        if unsafe { winjob::AssignProcessToJobObject(self.0, child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the child owns the borrowed initial thread handle and is
        // already contained by this private job before being resumed.
        if unsafe { winjob::ResumeThread(child.main_thread_handle().as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(Instant::now())
    }
    fn terminate(&self) {
        // SAFETY: This private job contains only processes launched by this run.
        unsafe {
            winjob::TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: Release this wrapper's unique live handle.
        unsafe {
            winjob::CloseHandle(self.0);
        }
    }
}

#[cfg(not(windows))]
struct Job;
#[cfg(not(windows))]
impl Job {
    fn new() -> io::Result<Self> {
        Ok(Self)
    }
    fn assign_and_resume(&self, _: &Child) -> io::Result<Instant> {
        Ok(Instant::now())
    }
    fn terminate(&self) {}
}

pub fn compare(case: &Case, native: &Observation, pwsh: &Observation) -> Result<(), String> {
    let mut differences = Vec::new();
    if case.route == ExpectedRoute::Native && native.exit_code == Some(65) {
        differences.push("native-only refused an advertised native case (exit 65)".into());
    }
    if native.exit_code != pwsh.exit_code {
        differences.push(format!(
            "exit: native {:?}, pwsh {:?}",
            native.exit_code, pwsh.exit_code
        ));
    }
    for (name, actual, expected) in [
        ("stdout", &native.stdout, &pwsh.stdout),
        ("stderr", &native.stderr, &pwsh.stderr),
    ] {
        if actual != expected {
            differences.push(format!(
                "{name}: native ({} bytes) {:?}, pwsh ({} bytes) {:?}",
                actual.len(),
                String::from_utf8_lossy(actual),
                expected.len(),
                String::from_utf8_lossy(expected),
            ));
        }
    }
    if native.filesystem != pwsh.filesystem {
        differences.push(format!(
            "filesystem: native {}, pwsh {}",
            native.filesystem, pwsh.filesystem
        ));
    }
    if differences.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} [{}]: {}\n{}",
            case.id,
            case.feature,
            case.source,
            differences.join("\n")
        ))
    }
}
