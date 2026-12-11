# Experimental native PowerShell subset

This Rust prototype explores a native scripting evaluator and native cmdlets,
with whole-invocation delegation to real PowerShell for unsupported source.
It is not a replacement for `pwsh`, a security sandbox, or a claim of measured
workload coverage. Development is Windows-first.

## Why use it? Startup cost

The native path avoids loading .NET for supported invocations. Unsupported
invocations still start real pwsh, so both native benefit and fallback cost
matter. The goal is faster agent commands without changing their supported
PowerShell behavior.

### Latest completed full benchmark

| Execution route | Cases | Samples per case/backend | native-pwsh | Direct pwsh |
|---|---:|---:|---:|---:|
| Native execution | 160 | 20 | 173.7 ms | 1,256.6 ms |
| Fallback to pwsh | 24 | 20 | 1,890.9 ms | 1,681.4 ms |

Native cases were **7.23 times faster** by this aggregate. Values are equally
weighted means of per-case median launch-through-completion times, including
harness overhead. All 184 cases passed; 3,680 timed samples per backend.

Measured revision: [`5ac4c51`](https://github.com/asklar/native-pwsh/commit/5ac4c51998f3dcda8af718fba019eb6694d56f88).
Oracle: pwsh 7.7.1, Windows x64, en-US; freshly seeded TEMP fixtures, warm OS
caches and persistent module-analysis-cache reuse disabled. Parallel
development shared the host during part of this run. These are synthetic
command measurements, not real-agent workload weights or pure startup times.

The current implementation is newer than this measured revision. Its
302-case one-sample run qualifies correctness, not latency distributions.
The next full benchmark will replace this table after the integrated v1
implementation passes qualification and builds/tests finish.

Generate an evidence-linked Markdown summary from a completed report with
`node tools\benchmark-summary.cjs report.json identity.json`. The command
refuses failed, partial or missing-pair evidence and does not invent an engine
revision if one was not recorded. Keep the summary, full raw report and
build/host identity together when updating this section.
Use `node tools\export-benchmark.cjs report.json identity.json new-output.json`
to prepare portable per-case evidence with raw measurements and input hashes,
but without local executable paths, PSHOME or device/account identifiers.
It refuses changed/missing input identities and never overwrites an existing
report. Only the fixed synthetic catalog belongs in published evidence.
Use a `.html` output name with the same export command for a self-contained
viewer with the report already loaded; `.json` keeps the machine-readable form.

## Project contract and implementation plan

The goal is useful PowerShell-compatible agent scripting without starting .NET
on the native path, not a complete PowerShell or CLR reimplementation.
Compatibility is decided for the **whole invocation before any source effects**.
Unsupported syntax, host options and unproven value domains delegate to real
pwsh; runtime failures after native execution starts never cause a replay.
Compatibility eligibility does not grant filesystem or process permissions.

The architecture is a native parser and admission pass, a closed typed value
model and evaluator, native cmdlets, shared output formatting/redirection, and
a Windows process/fallback backend. Values remain typed between commands.
The common evaluator owns operators, scope, cardinality, error/status and
current-pipeline-object behavior: cmdlets must not invent separate semantics
for an operator merely because it appears inside `Where-Object`.

The current integrated checkpoint passed **199 tests** and **302 paired
synthetic workloads** (243 required native-only, 59 explicit fallback), including
composed JSON/regex/type cases and Windows cancellation/descendant cleanup.
The private-console test explicitly launches its intentionally ignored helper.
These counts do not establish complete cmdlet parameter coverage or an observed
percentage of agent work.
The [case-linked support matrix](test-support/coverage.json) gives exact forms,
restrictions and reference case IDs. A native row declares a required route;
only an actual successful test run is evidence it passes.

### Remaining work and order

| Track | Current gap / next deliverable | State |
|---|---|---|
| Filesystem | Bounded GCI recursion, extension globs/Filter, hidden handling, literal brackets and Get-Item/Test-Path wildcard queries implemented; general globs and more link/order/parameter domains remain. | Qualified bounded increment; expansion pending |
| JSON | Bounded ordered-object conversion/display, nesting/property roundtrips, proven pipelines, pretty output and depth/enumeration behavior implemented; broader key/date/number and AsHashtable semantics remain. | Qualified bounded increment; expansion pending |
| Operators and binding | Shared printable-ASCII regex/captures and closed-model type tests implemented across evaluator/Where forms; broader regex/culture/CLR domains and binding combinations remain. | Qualified bounded increment; expansion pending |
| Other cmdlet parameters | `Sort-Object`, `Measure-Object -Sum`, calculated Select properties, Select-String modes, common parameters and binding combinations. | Pending |
| Language | Statically bound functions, additional loops/control flow, scopes, indexing/mutation and wider proven coercion domains. | Pending |
| Streams and lifecycle | Streaming/backpressure, more stream/redirection forms and wider native process composition, without late fallback or lost cancellation. | Pending |
| Evidence and benchmark UX | Offline aggregate viewer and flushed incremental JSONL results implemented; wider fault/property tests, controlled host/cache experiments and allocation measurements remain. | Partial |
| Real workload coverage | Separately authorized, privacy-scoped command corpus and held-out task evaluation. Synthetic cases do not establish this coverage. | Authorization required |
| Production host integration | Separate approval/policy identity, sandbox/lifecycle integration, telemetry and rollback in the actual agent host. | Separately scoped |
| Distribution and platforms | Versioned local artifact packaging records revision/compiler/hash and dependency notices; signed distribution, broader Windows cultures/architectures and portable backends remain. | Local packaging; production distribution gated |

These are work states, **not test-failure icons**. A documented unsupported form
is expected to delegate in auto mode and be refused before effects in native-only
mode. An actual regression is a supported native case that fails its required
output/status/side-effect comparison; it must not be relabelled as a passing
fallback case just to make the suite green.

Each increment must define supported syntax, parameters and value domains,
add native-only positive and upfront-delegation negative cases, qualify both
debug/release executables, and update this plan and the support matrix.
Tests and benchmarks share the same fixed behavioral catalog. Both engines'
mutations stay inside fresh owned TEMP fixtures; no user-profile execution,
private history mining, captured-command replay or shared-console changes.

## Build and run

Requires Rust **1.100** or later. The pinned project toolchain is 1.100.0.
Its stable Windows `ChildExt::main_thread_handle()` API lets both the engine
and test/benchmark harness resume a contained suspended child directly,
without scanning the machine's threads. Kill-on-cancel process-tree handling
is retained; it is not a security sandbox.
Windows child completion and console cancellation use signalled waits; no
sleeping console-monitor thread is started for each invocation.

From the standalone repository root (`F:\native-pwsh` on this machine):

```powershell
cargo test
cargo build --release
.\target\release\native-pwsh.exe -nop -noni -c '$x = ''ready''; $x'
```

The CLI uses a complete source string. It must finish parsing and eligibility
checking before executing any statement. Auto mode delegates unsupported source
to a real `pwsh` process, preserving the original source, environment, cwd and
standard handles. It does not interpret an initial supported prefix first.
Native execution errors must never trigger replay through PowerShell.

For local overhead attribution, set `NATIVE_PWSH_PHASE_TIMINGS=1`. The engine
then writes phase-duration JSON lines to stderr (context, planning, resolution,
process creation/containment/wait and invocation). The default is off; source,
argument and environment contents are never included. Instrumented stderr is
diagnostic output, not byte-compatible command stderr; leave it off for normal
commands and differential benchmarks.

PowerShell-compatible invocations use `-Command`/`-c`, `-NoProfile`/`-nop`,
`-NonInteractive`/`-noni` and `-NoLogo`/`-nol`. Names are case-insensitive and
accept PowerShell's unambiguous prefixes for these options. For example:

```powershell
.\target\release\native-pwsh.exe -nop -noni -c "Get-ChildItem ."
.\target\release\native-pwsh.exe -mode native-only -explain -nop -c "Get-ChildItem ."
```

Like pwsh, `-Command` consumes **all remaining arguments**, joined with spaces
as source. Put native-specific `-mode`/`-explain`/`--fallback-pwsh` options before
the command; after it they are source, not engine options.

The native path requires explicit `-NoProfile` with the compatible interface.
Without it, auto mode delegates to pwsh unchanged rather than silently skipping
profiles. File, stdin-source (`-Command -`), encoded-command, interactive and
other host-option modes also delegate, retaining their original argv, cwd,
environment and standard handles. No flags are silently injected into these
delegated invocations. Native-only mode refuses them before source execution.
Extensions must precede the first unsupported host option or file operand;
the remaining argument tail belongs unchanged to pwsh or the script.

There is one command-line contract: PowerShell's `-Command` / `-c` behavior.
No prototype-specific literal-source or legacy grammar is maintained.

`--mode native-only` refuses unsupported source without starting PowerShell.
`--explain` reports the routing decision without running the source. These modes
help distinguish actual native support from successful fallback.

Ordinary output does not require a projection:

```powershell
.\target\release\native-pwsh.exe -explain -nop -noni -c gci
.\target\release\native-pwsh.exe -mode native-only -nop -noni -c gci
```

PowerShell profiles, arbitrary .NET members, custom providers, dynamically
constructed commands and persistent runspaces are outside the native contract.
The native value model is closed rather than an implementation of the CLR or
PowerShell's extended type system. Supported objects nevertheless get their
normal default stdout formatting; callers do not need a scalar projection or
JSON conversion. A shared per-invocation output session renders filesystem,
path, selected, measurement, match and hashtable results, including collections
returned by scripts. Objects remain typed within pipelines and variables.

Implemented cmdlet families are:

- Filesystem and location: `Get-ChildItem`, `Get-Item`, `Test-Path`,
  `Resolve-Path`, `Join-Path`, `Split-Path`, `Get-Location`, `Set-Location`,
  `New-Item`, `Copy-Item`, `Move-Item`, `Rename-Item`, `Remove-Item`.
- Content and search: `Get-Content`, `Set-Content`, `Add-Content`,
  `Select-String`, `Out-File`.
- Pipeline and output: `Where-Object`, `ForEach-Object`, `Select-Object`,
  `Write-Output`, `Write-Error`, `Sort-Object`, `Measure-Object`.
- JSON: `ConvertFrom-Json`, `ConvertTo-Json`.

These are bounded implementations, not all-parameter compatibility. The
classifier may delegate a command even when its family is implemented.
The case-linked [support matrix](test-support/coverage.json) distinguishes
tested native forms, explicitly tested fallback forms and remaining parameter
or operator gaps. The pinned offline PowerShell parameter reference lives
beside it; production classification does not invoke PowerShell to inspect it.

Comparison, membership and wildcard operators share the evaluator across
assignments, conditions, blocks and command expressions. The qualified forms
include default/`i`/`c` comparisons, `-contains`/`-notcontains`/`-in`/`-notin`,
and `-like`/`-notlike`, plus script-block and simplified property Where forms.
Shared `-match`/`-notmatch` with `i`/`c` spellings retain matching original
collection values and preserve scalar `$Matches` state and typed dictionary
keys for qualified patterns. Matching currently admits proven printable-ASCII
input and a bounded pattern subset, not arbitrary .NET regex behavior.
Named captures use dictionary indexing, such as `$Matches['Name']`.
Lookarounds, backreferences, Unicode and unqualified culture/capture domains
delegate before effects. The tests include real .NET/Rust differences rather
than assuming the regex engines are interchangeable.

`-is`/`-isnot` support statically recognized types in the closed native model,
including strings, booleans, arrays, hashtables and qualified wide integers.
Plain JSON objects retain their verified PSCustomObject identity; a selected
object's display shape alone cannot prove CLR identity. Ambiguous small-integer
provenance and arbitrary CLR identities still delegate. These are shared
operators, not complete CLR type or cmdlet parameter-set parity.

Filesystem enumeration currently requires the admitted Windows en-US ICU
profile. Sorting uses native ICU with the corresponding .NET comparison rules,
not an ASCII-only filename guard or ordinal approximation. Unicode filenames
are covered by paired sorting/display cases. GCI supports bounded recursive
enumeration, qualified extension globs and `-Filter`, including hidden entries
and literal bracket paths. Get-Item/Test-Path admit qualified wildcard queries.
General globs, recursive wildcard object-ordering domains, wildcard PathType,
`-FollowSymlink`, recursive `-Name` with directory links, and directory copying
remain upfront-delegation domains. JSON conversion supports proven primitive,
array and ordered-object inputs, bounded nesting/property roundtrips, qualified
pipeline forms, pretty/compact serialization and depth/enumeration behavior.
Hashtable serialization currently admits empty/single-key cases, not arbitrary
unordered multi-key serialization. AsHashtable/DateKind, date-shaped values,
floats/bigints, duplicate/case-colliding/empty/non-ASCII keys, unsupported default
nested-object display and depth-truncation warnings delegate before effects.
Pipelines use bounded intermediate buffers rather than full streaming, so
early-stop operations with effectful upstream work must delegate.
Structured native errors preserve message identity through capture/redirection.
Oracle cases cover `Write-Error`, nonterminating continuation, `-ErrorAction Stop`,
`$?`, explicit exit codes and a single native executable's pure status/exit tail.
Unsupported exception language such as `throw`/`try` delegates before execution.
This is not a claim of complete exception taxonomy, source-position, localization
or arbitrary CLR error-record parity. Runtime failures never cause replay.

Output qualification is Windows/en-US and the admitted captured-output profile;
ANSI/plain styling, default table/list layout and file redirection are compared
against PowerShell 7.7.1 without stripping formatting differences. Unsupported
profiles and mixed-stream forms remain pre-execution fallback cases.

The initial source interface uses valid Unicode text; it does not claim support
for every Windows UTF-16 code-unit sequence. Do not use the prototype for scripts
whose correctness depends on arbitrary object conversion, culture-sensitive
formatting or unimplemented encodings.

## Development boundaries

- `model.rs`: shared AST, values, invocation snapshot, errors and output contracts.
- `frontend.rs`: complete-source parsing and conservative eligibility.
- `eval.rs`: scope, variables, blocks, pipeline and status evaluation.
- `intrinsics`: native filesystem, content and JSON implementations.
- `formatter.rs`: shared default views, output sessions and diagnostic rendering.
- `sinks.rs`: text output and redirection.
- `process.rs`: Windows executable launch and real-pwsh fallback.

Native filesystem, path, selected, measure and match objects have explicit kinds;
they are not represented as literal PowerShell hashtables. This distinction
preserves property precedence and scalar `Count`/`Length` semantics.

Native filesystem operations run in the current process. The prototype does not
inherit a child-only sandbox or grant additional filesystem/process permissions.
Host policy integration and production deployment require separate qualification.

For an explicitly unsigned local artifact, run
`node tools\package-release.cjs <new-directory-outside-checkout>` from a clean
committed revision. It uses `cargo build --release --locked` and includes the
executable, source revision/compiler/hash identity, compatibility inventory,
viewer, lockfile and dependency license notices. It never overwrites an
existing destination or publishes a release. This is a traceable local package,
not proof of bit-for-bit reproducible builds or signed production readiness.
The Windows qualification workflow pins Rust and verifies the PowerShell
oracle archive checksum, runs native/differential and tooling tests, then
retains an unsigned commit-labelled artifact. A workflow file is not proof
that a particular run passed; inspect its actual result before using an
artifact as qualified evidence. No signed release is created automatically.

Tests use synthetic disposable fixtures, not private agent histories. Differential
tests must assert native-only routing when testing native semantics; an auto-mode
test passing through pwsh is not evidence that a cmdlet is implemented natively.

## Shared correctness cases and performance

`test-support\catalog.rs` supplies behavioral workloads to both
`tests\case_matrix.rs` and the `compatibility` benchmark. It includes the
advertised cmdlet families, language basics, object output, streams, status,
redirection, mutations and explicitly labelled fallback cases.

Every backend invocation recreates a fresh owned TEMP fixture. Only synthetic
relative paths are mutated. Native and pwsh runs never share mutated contents;
setup/reset, cleanup, output comparison and filesystem snapshots are excluded
from the timed interval. Fixtures retain the same absolute slot path so directory
headers remain comparable.

From this crate's directory:

```powershell
cargo build --release
cargo bench --bench compatibility -- --iterations 10
```

Use `--native <path>` and `--pwsh <path>` to pin executables, or
`PWSH_TEST_ORACLE` for the pwsh path. `--filter <case-id-substring>` selects
cases. The driver accepts only the fixed synthetic catalog, not arbitrary
scripts.

For the primary warm-process-launch comparison, add `--module-cache warm`.
PowerShell then reuses only a benchmark-owned module-analysis cache between
fresh launches after untimed validation/warmup; both backends share that cache.
The mutable command workspace is still recreated for every launch, and the
cache is removed with its exclusively owned TEMP fixture. No user cache is
read or written. `--module-cache disabled` (the default) retains the isolated
NUL-cache regime for a separate experiment. Always label these regimes rather
than pooling their samples; disabled-cache timings are not ordinary warm-cache
pwsh performance.

For live preliminary measurements, pass `--progress-jsonl <new-file>`.
The driver exclusively creates that file (never overwrites an existing file),
then writes and flushes one JSON line at startup, after each completed case,
and at completion. This bypasses shell stderr buffering; readers can consume
completed lines while the benchmark is still running. Incomplete runs contain
only the cases reached so far, not a representative full-catalog aggregate.
The final record includes the complete report. Without this option, stdout
still receives the final JSON report only.

Open `tools\benchmark-viewer.html` directly in a browser to inspect full JSON
or incremental JSONL files offline. Import multiple runs without pooling them,
filter case/feature/route, inspect timing components and compare paired
per-case medians, p95 and sample counts. No server, upload or dependencies are
required. The viewer keeps native and fallback summaries separate and marks
incomplete progress as a partial run. Its aggregation/parser tests run with
`node --test tools\benchmark-viewer.test.cjs`.
`node --test tools\benchmark-viewer.browser.test.cjs` exercises offline import,
route filtering and untrusted-text rendering in headless Edge when installed;
set `BENCHMARK_VIEWER_BROWSER` to another Chromium executable if needed.

The JSON report goes to stdout; progress goes to stderr. It records per-case
fresh-process launch-through-completion samples for both backends, alternates
their order, and reports medians and exact sample counts. P95 is omitted below
20 samples. Failed correctness cases do not receive comparison metrics, and
fallback timings are not labelled as native execution. This is a warmed-fixture
filesystem-cache experiment, not cold-cache or first-byte timing.

The report separates process creation, explicit suspended job-containment
bookkeeping and post-resume execution/completion. The containment interval can
be substantial; the total is harnessed latency, not pure engine startup.
Create-plus-run excluding the measured suspension interval is reported
separately. Child TEMP/cache paths are isolated and persistent PowerShell
module-analysis-cache reuse is disabled; these settings are recorded with the
oracle identity rather than described as normal warm user-cache behavior.
