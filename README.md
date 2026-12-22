# Experimental native PowerShell subset

This Rust prototype explores a native scripting evaluator and native cmdlets,
with whole-invocation delegation to real PowerShell for unsupported source.
It is not a replacement for `pwsh`, a security sandbox, or a claim of measured
workload coverage. Development is Windows-first.

![Selected native-pwsh versus PowerShell command completion times](benchmarks/launch-comparison.svg)

Each bar includes launching a fresh process, output and exit. These are selected
Windows x64 examples from separate fixed runs, not an overall workload score;
the number of runs per program is shown on each row. The unsupported-command
example includes fallback to real PowerShell. Source data and conditions are
linked in the benchmark sections below.

## Why use it? Startup cost

The native path avoids loading .NET for supported invocations. Unsupported
invocations still start real pwsh, so both native benefit and fallback cost
matter. The goal is faster agent commands without changing their supported
PowerShell behavior.

### 0.1.4 script-file performance

The script-file implementation was measured at `bf6853b` against the published
0.1.3 x64 executable and direct PowerShell 7.7.1. Times include launching a new
process, validating/loading scripts, command work, captured output and exit.

| Fixed workload | 0.1.4 median / p95 | 0.1.3 median / p95 | Direct pwsh median / p95 |
|---|---:|---:|---:|
| Inline `'ready'` | 28.4 / 36.6 ms | 28.4 / 33.5 ms | 565.7 / 625.9 ms |
| `-File` with a simple parameter | 54.6 / 91.5 ms | 596.1 / 685.0 ms (fallback) | 574.2 / 620.0 ms |
| Nested script call inside a larger command/pipeline | 57.4 / 102.8 ms | 668.3 / 803.6 ms (fallback) | 629.5 / 772.2 ms |
| Script JSON property extraction | 58.0 / 62.1 ms | 1,982.7 / 2,118.2 ms (fallback) | 1,921.8 / 2,076.9 ms |
| Inline recursive Length filter, 512 files | 141.3 / 153.4 ms | 140.4 / 165.8 ms | 1,946.0 / 2,108.7 ms |
| Same recursive filter invoked through a script | 175.5 / 192.1 ms | 1,975.3 / 2,119.8 ms (fallback) | 1,966.0 / 3,104.3 ms |

Each cell has **20 retained samples**, after three discarded warmups, in seeded
interleaved workload/backend order: 360 timed observations total. Every output,
exit status and required native/fallback route was checked. The filter is
`gci -recurse | where-object -property Length -lt 3000`, with ordinary object
formatting over 512 one-KiB files in 16 directories; scripts live outside the
enumerated tree. 0.1.4 was forced native-only; 0.1.3's script rows deliberately
measure its real pwsh fallback, not an older native script implementation.

In this run, the two inline controls were close to 0.1.3, while supported scripts
avoided its fallback cost. The script filter still cost more than its inline
equivalent (175.5 versus 141.3 ms), including script loading/authorization,
binding and the current bounded script-output capture. These six synthetic
workloads do not establish universal performance or workload coverage.

Conditions: Windows x64, optimized ThinLTO builds, Rust 1.100.0, an exclusively
owned UTF-8 console, null stdin and captured streams, `-NoProfile
-NonInteractive`, warm executable/filesystem caches and no cache flush.
Module-analysis-cache reuse was disabled in owned TEMP. The same pinned
PowerShell executable was used for fallback and script-policy inspection.
`PSExecutionPolicyPreference=Bypass` applied only to these owned unsigned
fixtures; default-policy differences are not measured. Other shared-host
activity and thermals were uncontrolled; input/fixture hashes and the power
policy were unchanged. p95 is a per-workload percentile, not a confidence
interval. Raw memory/CPU counters describe the measured shell process only;
they exclude fallback descendants and must not be used as process-tree totals.

[Report and exact sources/identities](benchmarks/windows-x64-bf6853b-script-files.json),
[all timed observations](benchmarks/windows-x64-bf6853b-script-files-samples.jsonl),
[warmups](benchmarks/windows-x64-bf6853b-script-files-warmups.jsonl) and
[qualification counters](benchmarks/windows-x64-bf6853b-script-files-qualification.jsonl)
are retained separately from the historical full suite. Reproduce after a
release build using explicit absolute executable paths and a new output folder:

```powershell
node tools\benchmark-script-files.cjs --candidate $native --released013 $release013 --pwsh $pwsh --output $output
```

`$release013` must be the extracted public 0.1.3 executable beside its build
identity. The runner freezes copies, uses the existing native process-counter
helper and retains private setup separately; do not publish its whole output
directory or overwrite previous measurements.

### Latest full-suite benchmark: historical revision `7538d0a`

| Execution route | Cases | Samples per case/backend | native-pwsh | Direct pwsh |
|---|---:|---:|---:|---:|
| Native execution | 539 | 20 | 36.4 ms | 541.5 ms |
| Fallback to pwsh | 95 | 20 | 731.2 ms | 669.8 ms |

Supported commands were **14.88 times faster** by this aggregate. Commands
requiring fallback added **61.4 ms (9.17%)** compared with running pwsh directly.
Values are equally weighted arithmetic means of per-command median
launch-through-completion times, including harness overhead. All 634 commands
passed exact output, exit-status, filesystem and required-route comparisons.
There are **12,680 timed samples per backend**: 10,780 on the native route and
1,900 on the fallback route, with 20 samples per command for each backend.
Every sample launches a fresh shell process. For example, `arrays-index-count`
includes process startup, the array operations, captured output and exit—not
just time spent evaluating the array operations. Fixture setup and correctness
comparisons are outside the timer.

Measured engine/harness revision:
[`7538d0a`](https://github.com/asklar/native-pwsh/commit/7538d0a20e72791ba99fdad5ef11b82d860f12b6),
including the interactive-only editor component and ThinLTO release profile.
Reference: real pwsh 7.7.1 / .NET 11.0.1, Windows x64, en-US. Every invocation
used a fresh owned TEMP fixture. Filesystem caches were not flushed. Both
backends shared a per-command, benchmark-owned module-analysis cache, seeded
by untimed command discovery and confirmed persisted (541,774 bytes).
No user cache or profiles were read.

The run used an uncontrolled shared host. Local build/test/timing workloads
were stopped before it began; only lightweight documentation and coordination
activity continued. All source and executable input hashes and the power
policy were unchanged. These are synthetic command measurements, not
real-agent workload weights, pure startup times, or an overall 95th-percentile
latency result. Native benefits and fallback costs are reported separately.

The [complete per-command report](benchmarks/windows-x64-7538d0a-warm-20.json)
contains raw samples, per-command 95th-percentile times, timing components and
build identity. A 95th-percentile time is the time within which 95% of that
command's measured runs finished.
To explore the results, open the small reusable
[benchmark viewer](tools/benchmark-viewer.html) locally and select the JSON
report. It also accepts incremental JSONL files. Reports are stored as data,
not duplicated inside generated HTML pages.

### Native executable launch: `whoami.exe`

Simple executable calls do not start .NET when admitted with `-NoProfile`.
They still receive whole-command parsing/validation, executable resolution,
process-tree containment and cancellation handling. Stdin is inherited;
noninteractive stdout/stderr are forwarded through bounded byte readers.
This is not yet a bare `CreateProcess` launcher. Omitting `-NoProfile` currently
delegates to real pwsh so profiles are not silently skipped.

| Invocation | Timed samples | Median | 95% of runs finished within |
|---|---:|---:|---:|
| `whoami.exe` directly | 72 | 45.6 ms | 79.1 ms |
| `native-pwsh.exe -NoProfile -c whoami.exe` | 72 | 83.8 ms | 128.0 ms |
| `pwsh.exe -NoProfile -c whoami.exe` | 72 | 672.8 ms | 787.1 ms |

For this short external command, native-pwsh was **8.03 times faster** than
pwsh. It still added **36.5 ms** compared with launching the executable
directly. That added time is the median of differences within matching
measurement rounds, not subtraction of the two independently rounded medians
above. It includes the extra shell process and its work, not just parsing.

Measured runtime: `7538d0a`; real pwsh 7.7.1, Windows x64, release builds.
Both shell commands also used `-NoLogo -NonInteractive`; native-pwsh was forced
native-only. The same native counter wrapper measured each process from spawn
through captured streams and exit completion. These are command completion
times, not first-byte or pure startup times. Three balanced batches of 24
runs/backend followed five untimed warmups/backend/batch. Executable/filesystem
caches were not cleared; module-analysis-cache reuse was disabled in owned
TEMP. All backends used null stdin, captured stdout/stderr, UTF-8 console
encoding and a System32-only executable search path to prevent command
shadowing. Other activity on the shared machine was uncontrolled.

[Raw timing distributions and input hashes](benchmarks/windows-x64-7538d0a-whoami.json)
and [individual counter samples](benchmarks/windows-x64-7538d0a-whoami-samples.jsonl)
are separate from the full command catalog above. Actual account output was
compared exactly in memory and was never recorded, hashed or printed.
Reproduce the fixed measurement with:

```powershell
$native = (Resolve-Path .\target\release\native-pwsh.exe).Path
$pwsh = (Get-Command pwsh -CommandType Application).Source
$output = Join-Path $env:TEMP ("native-launch-" + [guid]::NewGuid())
node tools\benchmark-native-launch.cjs --native $native --pwsh $pwsh --output $output
```

Native child failure follows PowerShell's `-Command` exit behavior: a final
child exit code of 7 sets `$LASTEXITCODE` to 7, while the shell exits with 1.
Use `exit $LASTEXITCODE` explicitly when the caller needs that exact code.

### Minimal launch and exit: `-Version`

`native-pwsh.exe -Version` (or `--version`, case-insensitive) prints its own
package version and exits before engine/context initialization, cancellation
hooks, editor loading, or fallback. Use this option alone; combining it with
host options returns an argument error. A `-Version` token after `-c` remains
part of the source command, not a host option.

| Invocation | Timed samples | Median | 95% of runs finished within |
|---|---:|---:|---:|
| `native-pwsh.exe -Version` | 96 | 22.0 ms | 26.2 ms |
| `pwsh.exe -Version` | 96 | 398.1 ms | 456.7 ms |

This fixed Windows x64 release-build comparison measures minimal
launch-through-output-and-exit completion, not command execution, first byte
or an internal startup timer. The measured version implementation was
`39be316`, integrated as
[`ecb66cf`](https://github.com/asklar/native-pwsh/commit/ecb66cf).
Both binaries' exact version output, zero exit status and empty stderr were
checked. The native output is `native-pwsh 0.1.0`, not PowerShell's version.

Three batches of 32 balanced paired rounds followed five untimed
warmups/backend/batch. Executable/filesystem caches were warm, stdin was null,
streams were captured, the UTF-8 console/TEMP were exclusively owned, and other
shared-host activity was uncontrolled. No profiles ran. This benchmark is
separate from both the full command catalog and the external-executable
`whoami.exe` comparison; do not pool their samples.

[Raw distributions and software hashes](benchmarks/windows-x64-39be316-version-launch.json),
[individual timed samples](benchmarks/windows-x64-39be316-version-launch-samples.jsonl),
[warmups](benchmarks/windows-x64-39be316-version-launch-warmups.jsonl) and
[qualification observations](benchmarks/windows-x64-39be316-version-launch-qualification.jsonl)
are retained. To repeat the fixed measurement after building release binaries:

```powershell
node tools\benchmark-version-launch.cjs --native $native --pwsh $pwsh --pwsh-version 7.7.1 --output $output
```

Use explicit absolute paths and a new output directory, as in the
`whoami.exe` example above; `--pwsh-version` must match the installed reference.

### Previous full benchmark: `6311e05`

| Execution route | Cases | Samples per case/backend | native-pwsh | Direct pwsh |
|---|---:|---:|---:|---:|
| Native execution | 538 | 20 | 68.3 ms | 468.4 ms |
| Fallback to pwsh | 96 | 20 | 659.0 ms | 574.2 ms |

That earlier run measured **6.86 times faster** native execution and
**84.8 ms (14.8%)** fallback overhead. Its
[raw report](benchmarks/windows-x64-6311e05-warm-20.json) remains unchanged
and opens in the same reusable viewer.
The two runs used different host-load conditions and revisions; their
absolute times and speed ratios are not an isolated estimate of the code
changes' effect. The earlier run retains its original 538/96 route split.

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
The exporter allowlists oracle version metadata and refuses retained private-path,
credential and captured-identity candidates, including nested fields. This is a
publication guard, not a general anonymizer: review free-text commands and metadata
before publication. Never upload an entire local benchmark output directory;
configuration, attempts and diagnostic logs can retain paths or unvalidated output.
The manual performance workflow uploads only an allowlisted numeric export and
its report, or a fixed failure record when qualification/export cannot complete.
It does not upload raw wrapper output, environment/configuration snapshots,
logs, binaries or source archives. Failed or inconclusive comparisons retain
their actual outcome; privacy export does not turn them into successful runs.
Use a `.html` output name with the same export command for a self-contained
viewer with the report already loaded when a downloadable attachment is useful.
Keep generated HTML outside the repository; `.json` is the canonical completed
report, while `.jsonl` supports incremental progress and individual samples.
Regenerate the small static README chart from those retained measurements with
`node tools\benchmark-chart.cjs`; its test rejects missing, failed or mismatched
sample counts and checks that the committed SVG matches the data.

## Native startup identity and formatting

Starting with 0.1.1, the native subset accepts these read-only startup accessors
without loading .NET:

- `$PID` is the current native executable's OS process ID.
- `$PSVersionTable.PSVersion` is **string** package-version text, currently
  `0.1.1`, matching `--explain`'s `package_version`. It is not the installed
  PowerShell version or a CLR `Version` object.
- `[runspace]::DefaultRunspace.InstanceId` is a UUID **string** identifying this
  native process. It is generated once on first use, remains stable for the
  process lifetime (including across native sessions), and is generated
  independently in every process. This read-only default-runspace facade is
  not a CLR runspace. Creating/opening runspaces and other runspace APIs remain
  unsupported. On Windows, first access dynamically loads `UuidCreate` from
  System32's `rpcrt4.dll`; the module is released after generation. Neither
  preflight nor standalone `-Version` generates an identity, and UUID/COM DLLs
  are not added to the executable's eager import table.
- `$ExecutionContext.SessionState.Path.CurrentLocation.ProviderPath` returns the
  native engine's current filesystem location. A captured `CurrentLocation`
  retains its original path; location changes do not change the host process cwd.

The `-f` operator supports statically proven string templates with numeric
`{0}` items, repeated/reordered indices, and escaped `{{` / `}}` braces.
Arguments are bounded, proven scalar strings, integers, Boolean values or null;
arrays supply the argument list. Alignment, format specifiers, floating-point
and arbitrary object formatting remain unsupported. `[Console]::WriteLine`
(also `[System.Console]`) accepts one proven string, writes it directly to the
host stdout with a platform newline, and emits no success-pipeline value.
Other Console overloads and methods remain unsupported.

`$ErrorActionPreference='Stop'` and
`Get-ChildItem -LiteralPath '<absolute directory>' -File -ErrorAction Stop`
are admitted within the existing filesystem boundary. Only statically known
`Stop` preference assignments and listing error actions are supported.
Missing or uninspectable listing fixtures can be rejected during preflight;
filesystem failures after native execution starts terminate without fallback
or replay. Use untimed `--explain` on the complete intended source, then
`--mode native-only -NoLogo -NoProfile -NonInteractive -Command SOURCE` to
require native execution. Unsupported syntax anywhere still rejects the whole
invocation before source effects. No benchmark sources or results are changed
by this compatibility addition.

## Project contract and implementation plan

The goal is useful PowerShell-compatible agent scripting without starting .NET
on the native path, not a complete PowerShell or CLR reimplementation.
Compatibility is decided for the **whole invocation before any source effects**.
Unsupported syntax, host options and unproven value domains delegate to real
pwsh; runtime failures after native execution starts never cause a replay.
Compatibility eligibility does not grant filesystem or process permissions.
On Windows the initial native location is a local-drive directory, expanded to
its long spelling before validation without resolving logical directory links.
Other initial path namespaces delegate before source effects.

The architecture is a native parser and admission pass, a closed typed value
model and evaluator, native cmdlets, shared output formatting/redirection, and
a Windows process/fallback backend. Values remain typed between commands.
The common evaluator owns operators, scope, cardinality, error/status and
current-pipeline-object behavior: cmdlets must not invent separate semantics
for an operator merely because it appears inside `Where-Object`.

The current catalog contains **634 paired synthetic workloads**
(539 required native-only, 95 explicit fallback), including composed functions,
filesystem/search, JSON/warnings, numeric types and Windows cancellation/cleanup.
Whole-suite and focused parser/argument-boundary qualification have passed.
The benchmark still verifies every recorded invocation's output, status and
semantic filesystem effects before accepting its timing.
The private-console test explicitly launches its intentionally ignored helper.
These counts do not establish complete cmdlet parameter coverage or an observed
percentage of agent work.
The [case-linked support matrix](test-support/coverage.json) gives exact forms,
restrictions and reference case IDs. A native row declares a required route;
only an actual successful test run is evidence it passes.

The unchanged historical Version-predicate case now requires native execution.
The latest benchmark uses the current 539/95 route split; the previous report
has not been relabelled or recomputed using those routes.

### Remaining work and order

| Track | Current gap / next deliverable | State |
|---|---|---|
| Filesystem | Provider Unicode/escaped wildcards, intermediate/recursive ordering, Filter/Depth/Include/Exclude, path arrays and wildcard Set-Location implemented. Advanced attributes/common parameters and link following remain outside the admitted subset. | Implemented bounded contract |
| JSON | Ordered AsHashtable, Unicode/case/empty keys, finite Double/BigInteger/dates/DateKind, runtime config members/default serialization and separate truncation warnings implemented. General CLR adaptation and unordered multi-key hashtable serialization remain excluded. | Implemented bounded contract |
| Operators and binding | Shared regex/captures, presence/Not, explicit integer-width/Double/JSON type identities and standalone InputObject forms implemented. Unqualified .NET regex/culture/CLR domains and unsupported binding combinations still delegate. | Implemented bounded contract |
| Other cmdlet parameters | ICU Sort-Object, finite Double Measure statistics, typed calculated Select fields and runtime Unicode file/pipeline Select-String implemented. Full parameter-set/common-parameter compatibility is not claimed. | Implemented bounded contract |
| Language | Static nonrecursive functions/simple parameters/defaults, caller scopes, return streams, bounded for/while/do, local break/continue and runtime foreach/indexing implemented. Advanced functions/closures/dynamic execution remain excluded. | Implemented bounded contract |
| Streams and lifecycle | On-demand Get-Content lines, native byte chains, object formatting into native stdin, alternating native/cmdlet/native groups, bounded backpressure, output-failure latching and contained cancellation implemented. Native-pipeline redirections remain excluded. | Implemented bounded contract |
| Evidence and benchmark UX | Offline/preloaded viewer, incremental JSONL, portable raw evidence, phase diagnostics, owned warm/disabled module-cache experiments and local artifact tooling implemented. Full 634-case, 20-samples/backend warm-cache evidence is linked above. | Measurement published |
| Real workload coverage | Separately authorized, privacy-scoped command corpus and held-out task evaluation. Synthetic cases do not establish this coverage. | Authorization required |
| Production host integration | Separate approval/policy identity, sandbox/lifecycle integration, telemetry and rollback in the actual agent host. | Separately scoped |
| Distribution and platforms | Native Windows x64 and ARM64 qualification and tag-triggered unsigned ZIP releases record revision/compiler/component hashes and dependency notices. Code signing, broader cultures and portable backends remain. | Native x64/ARM64 qualified; unsigned release automation |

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
Release builds use ThinLTO and one code-generation unit to reduce executable
footprint through whole-program optimization. This is a build setting, not a
claim that a smaller binary alone establishes latency parity.
Windows child completion and console cancellation use signalled waits; no
sleeping console-monitor thread is started for each invocation.

From the standalone repository root:

```powershell
node tools\test-fast.cjs
cargo build --release
.\target\release\native-pwsh.exe -nop -noni -c '$x = ''ready''; $x'
```

The fast lane compares 26 deterministic native-only catalog cases against
captured pwsh output, exit status and semantic filesystem effects. It does not
locate, probe or start pwsh. Stale source/fixture metadata, missing captures,
unexpected fallback and any exact mismatch fail rather than refreshing silently.
It also runs focused oracle-free decoder, binary-pipe, type-default and host
checks. It is a quick regression lane, not the entire compatibility suite.

Refresh references explicitly against pwsh 7.7.1:

```powershell
node tools\capture-references.cjs --overwrite --oracle (Get-Command pwsh).Source
```

Only the selected fixed synthetic cases are captured. The complete live
`cargo build --workspace` followed by `cargo test --workspace` runs the full
suite; process, host and runtime-sensitive
differential checks still use a real pinned oracle.

Manual Windows qualification also runs a separate, dedicated-guest
noninteractive performance job. It compares exact archived current and main
release builds, plus a matched current build with only the REPL
import/module/interactive dispatch removed. Each archive retains its own
release profile. The predefined 13,824-launch comparison records exact outputs,
CPU/cycles, process lifetime, spawn time, faults and memory alongside medians
and p95s; source/binary hashes, raw samples and signed confidence intervals are
retained as workflow artifacts.

Dispatch with
`gh workflow run windows.yml --repo asklar/native-pwsh --ref main`.
Push/PR qualification does not start performance measurements. A supported
positive latency increase fails this check even below its material guard;
passing is not a mathematical zero-impact claim or a replacement for earlier
evidence or real-workload coverage.

### Native-only interactive session

Run `native-pwsh.exe` without a command or file from a terminal to start the
REPL. It uses no profiles and never falls back to pwsh, even in auto mode.
On Windows the editor is in the adjacent native `native_pwsh_repl.dll`,
loaded only after interactive routing. Command invocations neither load nor
require this component, so editor code and dependencies are absent from their
image. Keep the executable and editor DLL together when distributing the REPL;
the executable remains the only user-facing entrypoint.
The executable owns the prompt loop, engine, session state and command
execution. It asks the DLL for the next edited line, then executes that line
itself. The DLL contains Rustyline, history, completion display and clipboard
paste, not a second compiled engine. A synchronous host callback checks whether
input needs another line; completion names are copied into the editor before
each read. No session objects, Rust strings or allocators cross the DLL boundary.

The versioned `native_pwsh_editor_v3` interface uses opaque editor handles,
borrowed UTF-8 slices and function pointers. The DLL frees its editor and the
EXE owns received input. Keep matching EXE/DLL versions together: an older DLL
without this interface fails with a terminal diagnostic rather than running
a separate engine or falling back. Missing/corrupt editor components do not
affect command invocations. Editor loading does not display Windows error dialogs.

The editor-only refactor measured at `74381a6` reduced the Windows DLL from
3.99 MB to 0.43 MB. The EXE grew from 3.75 MB to 3.83 MB because it now owns the
interactive session loop; their combined disk size fell 45%.
A fixed 4,608-launch comparison found no statistically supported completion-time
increase against the previously delivered build. This is not a zero-cost claim:
median peak working memory increased 32-52 KiB across the four commands, and
one command's CPU-cycle measurement increased. The separate matched build
without REPL support still had inconclusive timing comparisons.
[Raw numeric measurements and signed comparison intervals](benchmarks/windows-x64-74381a6-editor-boundary.json)
retain those differences and the shared-host conditions. The editor DLL is
absent from noninteractive imports regardless of the timing uncertainty.
Variables, admitted static functions, cwd, environment, `$?` and
`$LASTEXITCODE` survive between submissions:

```powershell
native-pwsh.exe
$x = 40
function add { param($value=0) $value + $x }
add 2
exit
```

An unsupported submission prints its reason and leaves session state and files
unchanged. Runtime failures retain effects already performed; they are never
replayed. Incomplete supported syntax continues in the multiline editor.
Ctrl+C cancels the current input or execution without ending the session;
Escape clears the entire input currently being edited, including multiline input
and recalled history, without submitting it or deleting stored history.
`exit [code]` or Ctrl+D on an empty input ends it. `-NoLogo` suppresses the
introductory banner. Tab cycles native cmdlet, retained function and variable names.
Literal file/directory completion uses the current session directory, including
after `cd`, or an entered relative/absolute path. Dot-prefixed names and quoted,
spaced and Unicode paths are supported. Completion does not evaluate variables,
subexpressions or entered source, and does not change the process directory.
At command position, bare filesystem names receive an explicit relative prefix;
quoted executable paths also receive the call operator when needed.
Arrow keys, cursor editing and Unicode-aware deletion use the Rustyline editor.
Prompt animation is off by default. With `/animate on`, only the active prompt's
`native-pwsh` label has a rainbow sweep on color-capable terminals, refreshed every
100 ms while waiting for input. Submitting or
cancelling input restores its regular color before the editor returns. Cwd,
command text, output and previous prompts do not animate. `NO_COLOR`,
`CLICOLOR=0`, unsupported terminals and the Windows accessibility animation switch
disable the sweep. No animation thread runs during editing or execution.
Windows idle ticks write only the styled label in one cursor-preserving terminal
write, without clearing the input area or rewriting the cwd/command. Normal edit,
resize and final-submission repaint remain owned by the line editor.
The vendored Rustyline 19 integration adds timeout-driven editor repaint and a
final-paint lifecycle hook; its upstream license, provenance and local delta are
in `third-party/rustyline/LICENSE` and `third-party/rustyline/NOTICE`.

| REPL command | Behavior |
|---|---|
| `/animate on` | Enable prompt animation and save the preference |
| `/animate off` | Disable prompt animation and save the preference |
| `/animate` | Show the saved preference without changing it |
| `/` | Show the command list with descriptions as you type |

Typing `/` immediately shows only command names and descriptions beneath the
input. Typing `/animate` shows ghost-text choices for `on`, `off`, and no argument,
each with a description. Tab accepts the suggested command/argument, never the
description; Enter with no argument shows the saved setting. Controls are recognized only as
standalone, unquoted REPL submissions, never within scripts, strings or pipelines.
Unknown slash commands and absolute paths still follow normal shell processing.
Ordinary command, variable and filesystem completion retains its existing behavior.

The preference is read only when creating the interactive editor. It is stored as
`animate=true` or `animate=false` in `%LOCALAPPDATA%\native-pwsh\repl.conf` on Windows,
or `$XDG_CONFIG_HOME/native-pwsh/repl.conf` (`$HOME/.config/native-pwsh/repl.conf`
when unset) on Unix. Startup, status and help do not create a settings file;
explicit changes replace it atomically. Invalid settings and save failures report
an error rather than silently discarding the file or claiming a change was saved.
Command/file modes and standalone `-Version` do not read these settings.
Input cancellation belongs to the editor; process cancellation is installed
only while executing a submission, so the two handlers do not compete.
Command input and retained functions are bounded by the source limit; retained
values count toward execution budgets. Native proof limits can still reject
operations on large or unqualified values. History stays in memory (up to 100
entries, excluding submissions over 16 KiB); no history file is read or written.
This is not PSReadLine: parameter completion and profile customization are
not implemented.
`Clear-Host`, `cls` and `clear` clear the interactive console without emitting
control sequences into redirected stdout or resetting session variables.

`-NonInteractive`, command/file modes and redirected stdin do not enter this
prompt. Their existing one-shot/delegation behavior is unchanged.
Variable completion includes session locals and `$env:NAME`; candidates are
refreshed after submissions and never include variable values.

Library hosts can keep a `Session::new(context)` and call
`session.execute(source, output)` for each submission. Each session owns its
state; sessions do not share process-global variables. The standalone
`plan`/`execute` functions retain fresh one-shot variable/status semantics.

### Script files

Version 0.1.4 adds native `.ps1` invocation from a command or the persistent
session, including supported scripts used as pipeline producers:

```powershell
.\build-info.ps1
& '.\scripts\report.ps1' -Name 'example' | Select-Object -First 1
'before'; & '.\scripts\report.ps1' | more.com; 'after'
native-pwsh -NoProfile -NonInteractive -File .\scripts\report.ps1 -Name example
```

The complete invocation and every referenced script are loaded, parsed and
qualified before any command executes. Execution uses those validated contents,
not a second read of the files. A nested unsupported operation rejects the
entire invocation; auto mode delegates the original arguments to PowerShell
once, and native-only/REPL mode reports the unsupported reason. Runtime failures
never trigger fallback or replay.

Supported files use UTF-8 (optional BOM) or BOM-marked UTF-16, the existing
bounded language subset, simple untyped `param()` declarations with exact named
or positional arguments/defaults, and static prefix function definitions.
Calls have child-local scope, inherit readable caller variables, and do not
export their functions. `$PSScriptRoot` and `$PSCommandPath` identify the current
script; nested calls such as `& "$PSScriptRoot\child.ps1"` qualify. Explicit
relative paths use the invocation's current directory, not the script directory.
Bare `.ps1` command names search PATH; `-File name.ps1` resolves relative to cwd.
Script `return` ends that script, and `exit` sets `$LASTEXITCODE` without ending
the caller; entry-point `-File` preserves its process exit code. Supported
output can flow into cmdlets/native programs, but script bodies themselves
retain the existing bounded capture boundary rather than a new streaming host.

Dot-sourcing, piped input into a script, `$args`/`$input`, advanced parameters,
arbitrary dynamic call targets, recursion, network/reparse-point paths and
script invocation after filesystem/environment/lookup mutations remain upfront
fallback boundaries. Loaded files share the source-byte budget, with at most
64 distinct files and the existing finite expansion/depth limits.

On Windows, native file execution inspects the policy configuration of the
reference `pwsh` resolved from PATH (or `--fallback-pwsh`, also configurable
through `Context::script_policy_host`) without starting it. Only known
Bypass/Unrestricted/RemoteSigned local-file profiles qualify. Group policy,
`PowerShellPolicies` configuration, Restricted/AllSigned, zone metadata, signatures and
`#requires` delegate to PowerShell rather than bypassing authorization. An
unreadable/unknown policy configuration also fails closed. Native eligibility
does not grant sandbox or process-policy approval.

### Host messages and native commands

`Write-Host` supports qualified scalar/flat-array objects, `-Separator` and
`-NoNewline`. `Write-Warning` supports a scalar message. Their host output is
not success-pipeline data and bypasses stream-1 redirection; buffered object
formatting retains PowerShell's emission order. Color options, piped input to
these host-message cmdlets, diagnostic preferences, Write-Verbose, Write-Debug
and Write-Information remain outside the native subset.

Direct native `.exe`/`.com` invocation supports known scalar arguments,
including values retained in the session. Pipeline values use the admitted
PowerShell display formatter automatically before feeding a native command or
consecutive group of native commands; they do not have to already be strings:

```powershell
gc license.txt | more.com
gc license.txt | more
& {
    'hello'
} | more.com
gci -recurse | Where-Object -Property Length -lt 3000 | more
gci | Select-Object Name,Length | more.com
1,2,3 | more.com
```

Strings, numbers, nulls and admitted hashtable/filesystem/selected-object views
use plain PowerShell-style formatted text, not a generic object `.ToString()`.
Null input emits no text. Literal scriptblocks use their validated output shape;
they no longer require a separate string-only constant proof. Unsupported
language, value-display metadata and rendering profiles still reject the
entire invocation before any source effects or native child starts.

In the Windows REPL, native programs inherit the host's standard handles, so
console programs and pagers can interact normally; console modes are restored
when they return. Inherited console output is not byte-metered by the capture
budget. Noninteractive/library capture retains its output limit. Native stdin
uses UTF-8 formatted text with line terminators. Qualified filesystem,
Get-Content and transform prefixes feed the native consumer incrementally;
a bounded input queue and concurrent output draining prevent duplex pipe
deadlocks. Genuine capture/sort/formatting barriers retain their own bounded
buffers. A closed native stdin drains upstream without replaying it.
Job containment and cancellation remain in force.

Consecutive native commands use OS byte pipes without text conversion, so
intermediate binary data is preserved. Native stdout can also become string
records for supported cmdlets or assignment capture:

```powershell
cmd.exe /d /c echo native | findstr.exe native
where.exe pwsh.exe | Select-Object -First 1
cmd.exe /d /c echo native | Where-Object { $_ -like '*native*' } | more.com
$lines = cmd.exe /d /c echo captured
$lines | Sort-Object
```

The string boundary requires the qualified UTF-8 output profile: an attached
Windows console must use code page 65001; the no-console UTF-8 profile is also
admitted. Other console encodings reject before effects. CR/LF/CRLF delimiters,
empty lines, final partial lines, UTF-8 BOM data and malformed UTF-8 replacement
follow the pinned PowerShell reference. Native stderr remains a separate raw
byte stream, not success objects. CLIXML output fails explicitly at runtime
without replaying native work.

For a native chain, earlier stages finish before the final stage's records
reach cmdlets, so callbacks see the correct `$LASTEXITCODE`. A bounded prefix
buffer maintains that ordering while draining pipes; exceeding its budget
fails explicitly instead of growing without limit. Where/ForEach/Select tails
then pull decoded records incrementally; sorting, JSON
and other supported batch tails retain bounded buffers and their existing
value-domain restrictions. Positive `Select-Object -First` stops its native
source; earlier native stages finish naturally first, matching PowerShell's
completion and `$LASTEXITCODE` behavior. Cancellation still terminates the
entire contained chain. A producer that never exits can therefore require
cancellation even when a later cmdlet has enough records.

Native groups can be separated by admitted cmdlets. Native-to-cmdlet-to-native
streaming drains the downstream process even while waiting for upstream output;
stdin backpressure cannot prevent concurrent stdout/stderr draining.
Sorting, capture and non-streaming compound tails still impose bounded batch
barriers. Each cmdlet's existing argument and value-domain qualification still
applies; this is not full PowerShell language coverage.
Native-pipeline redirections/merged stderr still reject before effects. Filesystem
proofs are invalidated at the native boundary; an external program cannot
silently invalidate a later listing's preflight snapshot.
The `more` function spelling is qualified here only for the zero-argument
Windows text-pipeline form; explicit `more.com` remains a native executable.

### Environment provider

`$env:NAME` and the native `Env:` provider share the session environment.
`Get-ChildItem`, `Get-Item`, `Test-Path`, `Set-Item`, `New-Item`, `Clear-Item`
and `Remove-Item` support their qualified `Env:` forms. These include root
enumeration (`gci env:/`), wildcard or literal names, empty/Unicode values,
`-Name`, the applicable `-Force`/`-Recurse`, `Test-Path -PathType` and
`Set-Item -PassThru`. Items preserve DictionaryEntry identity and Name/Key/Value
properties. Clear-Item removes an environment variable, as PowerShell does.
Changes affect the session and its subsequent children, not the parent shell.

Use explicit `Sort-Object Name` when ordering wildcard provider results matters;
PowerShell's wildcard expansion can reflect runtime-dependent dictionary order.
Mixed provider path arrays, environment-provider locations, provider pipeline
binding, Get-Item on the root collection, New-Item without a non-null value
and unlisted parameters still reject before effects.

### Bounded native .NET-shaped APIs

These are native implementations of specific signatures, not a loaded CLR,
reflection bridge or general support for the named classes:

| Surface | Supported forms |
|---|---|
| `[System.Environment]` / `[Environment]` | OSVersion.Version, ProcessId, ProcessPath, NewLine, Is64BitProcess, Is64BitOperatingSystem; GetEnvironmentVariable(string) reads session environment. |
| OS-derived `System.Version` | Major, Minor, Build, Revision; parameterless ToString(); normal Version table output and qualified type tests. Windows Revision is zero, matching .NET OSVersion rather than the Windows update revision. |
| `[System.Diagnostics.Process]` | GetCurrentProcess() with Id, ProcessName and HasExited; the identity is native-pwsh, not a fictional pwsh process. |
| `[System.Diagnostics.ProcessStartInfo]` | new() / new(string); FileName, WorkingDirectory, UseShellExecute=false, CreateNoWindow; ArgumentList.Add(string). |
| Owned launched `Process` | Process.Start(startInfo), Id, ProcessName, HasExited, WaitForExit() and ExitCode after exit. |

For example:

```powershell
[System.Environment]::OSVersion.Version
$start = [System.Diagnostics.ProcessStartInfo]::new($env:ComSpec)
$start.ArgumentList.Add('/d')
$start.ArgumentList.Add('/c')
$start.ArgumentList.Add('exit 23')
$child = [System.Diagnostics.Process]::Start($start)
$child.WaitForExit()
$child.ExitCode
```

FileName must be an absolute native `.exe`/`.com` path. A nonempty
WorkingDirectory must be absolute; an empty one uses the host process working
directory, not the PowerShell provider location. No shell/elevation/credential
activation is added. Only ArgumentList is supported, not the ambiguous
Arguments command-line string. Standard handles are inherited; redirected
stream properties, process enumeration, other PIDs, Kill, arbitrary constructors
and configuration aliases are outside this first slice.

Configuration changes and launches require straight-line top-level submissions
with known configuration values. They are checked for the entire submission
before execution. In one-shot mode, each started process must be assigned to
its own local and awaited before the invocation ends. The REPL can retain a
child between submissions; unfinished owned children are terminated on runtime
failure/cancellation or when their session is released. Runtime failures never
replay through pwsh. Process.Start does not overwrite `$LASTEXITCODE`.

Unknown types, members and overloads fail closed. CLR-specific Environment.Version,
CurrentDirectory, assembly loading, Add-Type and reflection remain unsupported.
The editor and completion tables are initialized only for interactive input.
On Windows their native DLL is not loaded or required by command invocations.
The full benchmark above records the earlier `7538d0a` engine and editor
architecture, not the later host-driven editor refactor. The matched
REPL/no-REPL comparison is separate
evidence; the full comparison does not prove universal zero REPL cost.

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
Without it, command mode delegates to pwsh unchanged rather than silently skipping
profiles. File, stdin-source (`-Command -`), encoded-command, interactive and
other unsupported host-option modes also delegate, retaining their original argv, cwd,
environment and standard handles. No flags are silently injected into these
delegated invocations. Native-only mode refuses them before source execution.
Extensions must precede the first unsupported host option or file operand;
the remaining argument tail belongs unchanged to pwsh or the script.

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
  `Write-Output`, `Write-Error`, `Write-Host`, `Write-Warning`, `Sort-Object`,
  `Measure-Object`; interactive `Clear-Host` and its aliases.
- JSON: `ConvertFrom-Json`, `ConvertTo-Json`.
- Environment provider: qualified item-command forms above, including `Set-Item`
  and `Clear-Item`.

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
including strings, booleans, arrays, hashtables, Int32/Int64/UInt64, Double,
BigInteger and JSON date representations.
Plain JSON objects retain their verified PSCustomObject identity; a selected
object's display shape alone cannot prove CLR identity. Integer widths are
preserved through literals, JSON, filesystem/statistics fields and arithmetic;
they are not guessed from numeric range. Arbitrary CLR identities delegate. These are shared
operators, not complete CLR type or cmdlet parameter-set parity.

Filesystem enumeration currently requires the admitted Windows en-US ICU
profile. Sorting uses native ICU with the corresponding .NET comparison rules,
not an ASCII-only filename guard or ordinal approximation. Unicode filenames
are covered by paired sorting/display cases. GCI supports bounded recursive
enumeration, provider Unicode/escaped/intermediate patterns and distinct Win32
`-Filter` semantics, Depth, Include/Exclude and hidden items.
`Get-ChildItem`/`dir` (including `-Recurse` and `-Name`) pulls one result at a
time for an omitted path or one literal path, both for direct display and
qualified `Where-Object`/`ForEach-Object`/`Select-Object` tails. Each input and
its downstream output reach the sink before the next input is requested.
Positive `Select-Object -First` stops the runtime producer; `-First 0` drains
it. Source diagnostics are delivered as events, not saved until traversal ends.
Memory is bounded by active sorted-directory buffers, per-input callback output
and explicitly retained state, not the complete recursive result.
Preflight still scans all source metadata and later statements before source
effects, including for `-First 1`; runtime streaming does not remove that initial
scan. Normal CLI and REPL filesystem streams do not impose cumulative
result-count, traversal-work or formatted-output-byte quotas. Drained inputs
release both value-count and byte reservations; callback-retained state stays
charged. Cancellation, sink backpressure and per-input work limits remain.
Wide shell listings use bounded in-memory sort chunks and disk-backed stable
merges rather than retaining a complete directory. Output keeps directory-first
ICU ordering; object recursion keeps discovery order and `-Name` recursion keeps
collated order. Snapshot attributes, sizes and timestamps survive spilling.
Normal directory and ancestor cursors stay in memory under one shared finite
live-memory allowance. Consuming a row releases its reservation; exhausting a
cursor immediately frees its backing allocation, and stopping releases all
remaining cursors. Ancestor lists spill only under aggregate memory pressure,
not on every descent. Wide-directory sort chunks can also spill when full.
Suspended disk cursors do not retain open readers.
Shell traversal uses an iterative stack without the parser's depth-64 ceiling;
explicit `-Depth` still applies. Traversal frames grow with path depth, subject
to platform path/OS resources, not the parser or embedding depth budget.
Scratch runs use an exclusively owned temporary workspace, removed after normal
completion, early stop, errors or cancellation. Disk failures are reported
explicitly. A workspace is kept outside the source when possible; if the source
includes the temporary root, only this invocation's exact owned scratch
workspace is excluded, never user-created files with a similar name.
Individual entries, output chunks and per-input callback work remain bounded;
capture, embedding, syntax and native API ownership budgets are unchanged.
Library contexts keep finite cumulative quotas by default, including contexts
created with `Context::current()` or `Context::from_snapshot()`. Shell streaming
is a separate explicit opt-in via `Context::shell_filesystem_streaming`, enabled
by the CLI and REPL entry points only; it does not change `Limits` globally.
Captures such as `@(dir -Recurse)`, sorting/aggregation pipelines, redirections,
path arrays, wildcard paths and Include/Exclude forms keep bounded batch
collection and can still reject a large result before any source effects.
Sort-Object without a property orders admitted filesystem objects by their
full-path string keys, preserving the original objects for downstream filters.
Default ordering is resolved through shared type metadata: an explicit
`-Property` wins, otherwise the first input's declared `DefaultKeyPropertySet`
is used, otherwise the type's qualified comparison/string-conversion adapter
is used. Display columns are not sorting defaults. Environment entries have
no declared default key set; their fallback compares the entry string rather
than inventing a `Name` property default. Other cmdlets retain their own
documented omitted-parameter behavior; for example, Measure-Object does not
borrow ordering keys.
Get-Item/Test-Path support qualified wildcard/path-array forms; Set-Location
resolves matching containers without silently choosing the first of several
matches or changing the parent process cwd. Link-following, advanced attributes,
unsupported common parameters and directory copying still delegate upfront.
Command arguments accept unquoted dot-prefixed relative paths such as
`cd .github` and `Set-Location -LiteralPath .config\child`; expression member
access and dot-sourcing eligibility are unchanged.

JSON supports bounded runtime file/config data, nested/array property access,
ordered objects/AsHashtable and key identity/order rules, finite Double,
BigInteger, DateKind/date values, escaping and pretty/compact serialization.
Depth truncation warnings remain host warnings, not success values or `>`
file contents. Unordered multi-key hashtables and general CLR/Newtonsoft/stream-3
adaptation remain outside the native contract.

Get-Content line mode streams through Where/ForEach/Select tails and closes
readers on early stop; large-source tests exercise that behavior under a smaller
native memory budget. Raw content, other sources, individual callback output
and selected-object formatting retain bounded buffers. Effectful callback
interruption remains outside the admitted callback subset. Native byte and
native-to-string boundaries follow the separate contract above.
Select-String includes direct-file, regex, raw/list/quiet and qualified Unicode
forms without reading source file contents during classification. It does not
silently substitute Rust regex for unrestricted .NET regex semantics.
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
committed revision. It uses `cargo build --release --locked --target <Windows-MSVC-triple>`
for the native x64 or ARM64 architecture and produces
exactly five files: the executable, interactive-only editor DLL, short runtime
README, consolidated license file and build identity. The identity records
component hashes, source revision/compiler information and hashes/byte ranges
for every embedded project/dependency notice. It never overwrites an
existing destination or publishes a release. This is a traceable local package,
not proof of bit-for-bit reproducible builds or signed production readiness.
Notices follow the executable and editor DLL's reachable dependency edges from
Cargo metadata filtered for that same target, including build tools and
procedural-macro dependencies conservatively. Unrelated platform and dev-only
dependencies are excluded. Reachable vendored/path crates retain their notices;
only the project's two package roots are excluded from dependency notices.
This attribution inventory is not a measurement of linked code or binary size.
The clipboard-win 5.5.0 archive omits its declared BSL-1.0 license file.
Its [pinned upstream license](https://raw.githubusercontent.com/DoumanAsh/clipboard-win/a71229f8eab05000491982a0e6b4b3e66b3e0c6c/LICENSE)
is included under `third-party\clipboard-win-5.5.0\LICENSE`; packaging verifies
the reviewed dependency identity and exact license hash, and records that
provenance in `build-identity.json`. The complete notice text is embedded in the
package's `LICENSE.txt`. Other missing or changed notices still fail.
The Windows qualification workflow pins Rust and verifies the PowerShell
oracle archive checksum, runs native/differential and tooling tests, then
retains an unsigned commit-labelled artifact. A workflow file is not proof
that a particular run passed; inspect its actual result before using an
artifact as qualified evidence. No signed release is created automatically.

### Versioned Windows releases

Pushing a version tag such as `v0.1.1` starts the
[release workflow](.github/workflows/release.yml). The tag must match the
`[package].version` in both `Cargo.toml` and `repl\Cargo.toml`; a mismatch fails
before the build. Preview versions such as `v0.2.0-preview.1` become GitHub
prereleases. Normal pushes and pull requests build and test but do not publish
releases.

Qualification runs natively on Windows x64 (`windows-2025`) and Windows ARM64
(`windows-11-arm`), each with its own Rust 1.100.0 toolchain and checksum-pinned
PowerShell 7.7.1 reference for that architecture. Both must pass the full live
differential suite, editor/ABI checks and packaging before either ZIP is
published. The fixed captured-reference execution is x64-only and is skipped
on ARM64; ARM64 still runs the live paired catalog, not an emulated x64 build.

Each release contains:

- `native-pwsh-v<VERSION>-windows-x64.zip` and its `.sha256` checksum file.
- `native-pwsh-v<VERSION>-windows-arm64.zip` and its `.sha256` checksum file.

Each ZIP contains exactly:

- `native-pwsh.exe`
- `native_pwsh_repl.dll`
- `README.md`
- `LICENSE.txt` (including complete dependency licenses/notices)
- `build-identity.json`

Benchmark data/viewers/charts, test inventory and lockfiles stay in the source
repository, not the runtime download. Build identity uses package schema v2.
A packaging-only replacement changes the ZIP checksum, not the recorded binary
hashes or source tag; always verify the current download's checksum. Publication verifies component
hashes, actual PE machine types, the five-file layout and every embedded license
segment, not just archive names.
The binaries are **unsigned**. Assets are first uploaded to a draft, which
becomes public only after the upload command succeeds. A publishing failure
never overwrites an existing release or replaces its assets; first inspect
whether a draft/release was already created before retrying.

After updating both versions, refreshing `Cargo.lock`, committing and pushing
the qualified source, create an annotated tag and push only that tag:

```powershell
git tag -a v0.1.1 -m "native-pwsh v0.1.1"
git push origin v0.1.1
```

These are maintainer commands, not automatic version bumps. The workflow does
not create tags or promote an unqualified local build. Its GitHub token has
write access only in the final publishing job; build/test jobs stay read-only.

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
Child TEMP/TMP/TMPDIR point to a separately recreated runtime-scratch directory
inside the same owned root, not the semantic workspace or its parent-listing
fixture. Runtime temporary-file cleanup therefore cannot remove test inputs.
The fixed catalog's explicit file mutations use the observed semantic slot;
runtime scratch and module caches remain owned and are cleaned separately.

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
fresh launches. A fixed untimed standard-command discovery prepares and confirms
a persisted cache once, then seeds each case's owned cache; both backends share it.
Short command warmups alone do not guarantee persistence because pwsh defers
writing its module cache. Preparation fails explicitly if no cache is persisted.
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
separately. Child TEMP/cache paths are isolated; the chosen module-cache regime
and oracle identity are recorded explicitly. Warm mode uses only a prepared
benchmark-owned cache; disabled mode does not represent normal cache reuse.
