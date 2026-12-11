# Experimental native PowerShell subset

This Rust prototype explores a native scripting evaluator and native cmdlets,
with whole-invocation delegation to real PowerShell for unsupported source.
It is not a replacement for `pwsh`, a security sandbox, or a claim of measured
workload coverage. Development is Windows-first.

## Build and run

From the standalone repository root (`F:\native-pwsh` on this machine):

```powershell
cargo test
cargo build --release
.\target\release\native-pwsh.exe --command '$x = ''ready''; $x'
```

The CLI uses a complete source string. It must finish parsing and eligibility
checking before executing any statement. Auto mode delegates unsupported source
to a real `pwsh` process, preserving the original source, environment, cwd and
standard handles. It does not interpret an initial supported prefix first.
Native execution errors must never trigger replay through PowerShell.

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

The original `--command <one literal source argument>` interface remains a
legacy clean, no-profile, noninteractive contract; unlike `-Command`, it permits
native options afterward. It is not the pwsh-compatible command-tail interface.

`--mode native-only` refuses unsupported source without starting PowerShell.
`--explain` reports the routing decision without running the source. These modes
help distinguish actual native support from successful fallback.

Ordinary output does not require a projection:

```powershell
.\target\release\native-pwsh.exe --explain --command gci
.\target\release\native-pwsh.exe --mode native-only --command gci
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
This does not imply full regex, CLR type-test or parameter-set parity.

Filesystem enumeration currently requires the admitted Windows en-US ICU
profile. Sorting uses native ICU with the corresponding .NET comparison rules,
not an ASCII-only filename guard or ordinal approximation. Unicode filenames
are covered by paired sorting/display cases. Wildcards, GCI recursion and
directory copying are not enabled. JSON admission is limited to constant scalar/array forms;
object adaptation, date conversion and unsupported number semantics delegate.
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
