// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[path = "../test-support/catalog.rs"]
mod catalog;
#[path = "../test-support/progress.rs"]
mod progress;

use catalog::{Backend, ExpectedRoute, Observation, Sandbox};
use serde_json::{json, Value};
use std::error::Error;
use std::path::PathBuf;

struct Options {
    native: PathBuf,
    pwsh: PathBuf,
    iterations: usize,
    filter: Option<String>,
    progress_jsonl: Option<PathBuf>,
    warm_module_cache: bool,
}

fn options() -> Result<Options, Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let directory = executable.parent().ok_or("benchmark has no directory")?;
    let directory = if directory.file_name().is_some_and(|name| name == "deps") {
        directory.parent().ok_or("missing build directory")?
    } else {
        directory
    };
    let mut result = Options {
        native: directory.join(if cfg!(windows) {
            "native-pwsh.exe"
        } else {
            "native-pwsh"
        }),
        pwsh: std::env::var_os("PWSH_TEST_ORACLE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("pwsh")),
        iterations: 10,
        filter: None,
        progress_jsonl: None,
        warm_module_cache: false,
    };
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--native" => result.native = arguments.next().ok_or("--native needs a path")?.into(),
            "--pwsh" => result.pwsh = arguments.next().ok_or("--pwsh needs a path")?.into(),
            "--iterations" => {
                result.iterations = arguments
                    .next()
                    .ok_or("--iterations needs a count")?
                    .parse()?;
                if result.iterations == 0 {
                    return Err("iterations must be greater than zero".into());
                }
            }
            "--filter" => result.filter = Some(arguments.next().ok_or("--filter needs an id")?),
            "--module-cache" => {
                result.warm_module_cache = match arguments.next().as_deref() {
                    Some("warm") => true,
                    Some("disabled") => false,
                    _ => return Err("--module-cache must be warm or disabled".into()),
                };
            }
            "--progress-jsonl" if result.progress_jsonl.is_none() => {
                result.progress_jsonl = Some(
                    arguments
                        .next()
                        .ok_or("--progress-jsonl needs a new file path")?
                        .into(),
                );
            }
            "--bench" => {}
            "--help" => {
                println!(
                    "compatibility [--native executable] [--pwsh executable] \
                     [--iterations count] [--filter case-id-substring] \
                     [--progress-jsonl new-file] [--module-cache warm|disabled]\n\
                     Runs only the fixed synthetic case catalog in fresh owned temporary fixtures."
                );
                std::process::exit(0);
            }
            _ => return Err(format!("unknown benchmark option: {argument}").into()),
        }
    }
    result.native = std::fs::canonicalize(&result.native)?;
    if result.pwsh.components().count() > 1 {
        result.pwsh = std::fs::canonicalize(&result.pwsh)?;
    }
    Ok(result)
}

fn milliseconds(observation: &Observation) -> f64 {
    observation.elapsed.as_secs_f64() * 1000.0
}

fn distribution(samples: &[f64]) -> Value {
    if samples.is_empty() {
        return json!({
            "samples": 0,
            "medianLaunchToCompletionMs": null,
            "p95LaunchToCompletionMs": null
        });
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    let median = if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    };
    let p95 = if sorted.len() >= 20 {
        Some(sorted[(sorted.len() * 95).div_ceil(100) - 1])
    } else {
        None
    };
    json!({
        "samples": sorted.len(),
        "medianLaunchToCompletionMs": median,
        "p95LaunchToCompletionMs": p95,
        "rawLaunchToCompletionMs": samples
    })
}

fn comparison_distribution(samples: &[f64], passed: bool) -> Value {
    if passed {
        distribution(samples)
    } else {
        json!({
            "samplesRecordedBeforeFailure": samples.len(),
            "medianLaunchToCompletionMs": null,
            "p95LaunchToCompletionMs": null,
            "rawLaunchToCompletionMs": samples,
            "metricsOmittedReason": "case failed correctness or completion; not eligible for performance comparison"
        })
    }
}

#[derive(Default)]
struct Samples {
    total: Vec<f64>,
    spawn: Vec<f64>,
    containment: Vec<f64>,
    run: Vec<f64>,
    create_plus_run: Vec<f64>,
}

impl Samples {
    fn push(&mut self, observation: &Observation) {
        self.total.push(milliseconds(observation));
        self.spawn.push(observation.spawn.as_secs_f64() * 1000.0);
        self.containment
            .push(observation.containment.as_secs_f64() * 1000.0);
        self.run
            .push(observation.run_after_resume.as_secs_f64() * 1000.0);
        self.create_plus_run
            .push((observation.spawn + observation.run_after_resume).as_secs_f64() * 1000.0);
    }

    fn report(&self, passed: bool) -> Value {
        let mut result = comparison_distribution(&self.total, passed);
        result["metric"] = json!("harnessed launch through output and exit completion");
        result["components"] = json!({
            "processCreation": comparison_distribution(&self.spawn, passed),
            "suspendedContainmentBookkeeping": comparison_distribution(&self.containment, passed),
            "postResumeToCompletion": comparison_distribution(&self.run, passed),
            "processCreatePlusRunExcludingExplicitSuspension": comparison_distribution(&self.create_plus_run, passed),
        });
        result
    }
}

fn run() -> Result<bool, Box<dyn Error>> {
    let mut options = options()?;
    let run_id = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    let mut progress = options
        .progress_jsonl
        .as_deref()
        .map(progress::ProgressLog::create)
        .transpose()?;
    let oracle_identity = catalog::oracle_identity(&options.pwsh)?;
    if options.pwsh.components().count() == 1 {
        let home = oracle_identity["Home"]
            .as_str()
            .ok_or("oracle did not report PSHOME")?;
        options.pwsh = std::fs::canonicalize(std::path::Path::new(home).join(if cfg!(windows) {
            "pwsh.exe"
        } else {
            "pwsh"
        }))?;
    }
    // Set before the runner creates threads, in this standalone benchmark only.
    // This also pins the executable used by explicitly labelled fallback cases.
    std::env::set_var("PWSH_TEST_ORACLE", &options.pwsh);
    let cache_seed = if options.warm_module_cache {
        Some(catalog::module_cache_seed(&options.pwsh)?)
    } else {
        None
    };
    if let Some(log) = &mut progress {
        log.write(&json!({
            "schema": "native-pwsh-benchmark-progress-v1",
            "event": "runStarted",
            "runId": run_id,
            "nativeExecutable": options.native,
            "pwshExecutable": options.pwsh,
            "oracleIdentity": oracle_identity,
            "requestedIterationsPerBackend": options.iterations,
            "filter": options.filter,
            "moduleCache": if options.warm_module_cache { "owned reusable cache, seeded by untimed standard-command discovery and confirmed persisted" } else { "persistent cache reuse disabled" },
            "moduleCacheSeedBytes": cache_seed.as_ref().map(Vec::len),
            "timing": "harnessed process creation through captured output and exit completion",
            "interpretation": "Completed-case records are preliminary subsets, not full-catalog aggregates. Native and fallback routes must remain separate."
        }))?;
    }
    let mut results = Vec::new();
    let mut failures = 0usize;
    for case in catalog::cases().iter().filter(|case| {
        options
            .filter
            .as_ref()
            .is_none_or(|filter| case.id.contains(filter))
    }) {
        let mut fixture = Sandbox::with_cache_seed(cache_seed.as_deref())?;
        let warm_native = fixture.run(&options.native, case, Backend::Native)?;
        let warm_pwsh = fixture.run(&options.pwsh, case, Backend::Pwsh)?;
        let mut mismatch = catalog::compare(case, &warm_native, &warm_pwsh).err();
        let mut native_samples = Samples::default();
        let mut pwsh_samples = Samples::default();
        if mismatch.is_none() {
            for iteration in 0..options.iterations {
                let (native, pwsh) = if iteration.is_multiple_of(2) {
                    (
                        fixture.run(&options.native, case, Backend::Native)?,
                        fixture.run(&options.pwsh, case, Backend::Pwsh)?,
                    )
                } else {
                    let pwsh = fixture.run(&options.pwsh, case, Backend::Pwsh)?;
                    let native = fixture.run(&options.native, case, Backend::Native)?;
                    (native, pwsh)
                };
                if let Err(error) = catalog::compare(case, &native, &pwsh) {
                    mismatch = Some(error);
                    break;
                }
                native_samples.push(&native);
                pwsh_samples.push(&pwsh);
            }
        }
        let passed = mismatch.is_none();
        if !passed {
            failures += 1;
        }
        eprintln!(
            "{}: {} ({}/{})",
            case.id,
            if passed { "passed" } else { "FAILED" },
            native_samples.total.len(),
            options.iterations
        );
        results.push(json!({
            "id": case.id,
            "feature": case.feature,
            "source": case.source,
            "pwshInvocationArguments": case.invocation,
            "status": if passed { "passed" } else { "failed" },
            "expectedEngineRoute": match case.route {
                ExpectedRoute::Native => "native",
                ExpectedRoute::Fallback => "fallback"
            },
            "engineInvocationMode": match case.route {
                ExpectedRoute::Native => "native-only",
                ExpectedRoute::Fallback => "auto (expected fallback)"
            },
            "error": mismatch,
            "engine": native_samples.report(passed),
            "pwsh": pwsh_samples.report(passed),
        }));
        if let Some(log) = &mut progress {
            log.write(&json!({
                "schema": "native-pwsh-benchmark-progress-v1",
                "event": "caseCompleted",
                "completedCases": results.len(),
                "failedCases": failures,
                "case": results.last().expect("just inserted benchmark case")
            }))?;
        }
    }
    if results.is_empty() {
        return Err("no cases matched the filter".into());
    }
    let report = json!({
        "schema": "native-pwsh-command-benchmark-v1",
        "runId": run_id,
        "nativeExecutable": options.native,
        "pwshExecutable": options.pwsh,
        "oracleIdentity": oracle_identity,
        "os": std::env::consts::OS,
        "architecture": std::env::consts::ARCH,
        "requestedIterationsPerBackend": options.iterations,
        "timing": "harnessed fresh process spawn through both captured pipe EOFs and exit observation",
        "timedLaunchPolicy": "includes suspended spawn, job assignment, direct initial-thread resume using Rust 1.100 ChildExt and reader startup; no global thread search; not pure engine startup",
        "timingComponents": "process creation, explicit suspended containment bookkeeping, and post-resume completion are recorded separately; create-plus-run omits only the measured interval while the child is explicitly suspended, not a pure-engine-cost claim",
        "excludedWork": "fixture/reset, job creation, fallback preflight, filesystem snapshots, comparison, and subsequent cleanup",
        "fixturePolicy": "fresh owned temporary fixture for every backend invocation; setup, cleanup and validation excluded from timing",
        "filesystemObservation": "exact semantic-slot entry kinds, attributes and bytes, including an immutable parent sentinel; runtime scratch and module caches use separate owned directories outside that observation tree; fixed catalog source mutations stay in the semantic slot",
        "cacheRegime": "fixture files just seeded; filesystem cache not flushed; not a cold-cache experiment",
        "moduleCache": if options.warm_module_cache { "owned reusable per-case cache, seeded by untimed standard-command discovery with persisted cache confirmed, then shared by both backends; never a user cache" } else { "persistent cache reuse disabled" },
        "moduleCacheSeedBytes": cache_seed.as_ref().map(Vec::len),
        "childEnvironmentOverrides": {
            "TEMP": "<fresh owned runtime-temp directory, separate from semantic workspace>",
            "TMP": "<fresh owned runtime-temp directory, separate from semantic workspace>",
            "TMPDIR": "<fresh owned runtime-temp directory, separate from semantic workspace>",
            "PSModuleAnalysisCachePath": if options.warm_module_cache { "<owned fixture root>\\module-cache\\analysis.cache; retained across slot resets and removed with the owned fixture" } else { "<fresh owned runtime-temp directory>\\NUL; persistent module-analysis cache reuse disabled" },
            "POWERSHELL_UPDATECHECK": "Off",
            "POWERSHELL_TELEMETRY_OPTOUT": "1",
            "NATIVE_PWSH_CASE_STATE": "inherited"
        },
        "order": "one untimed paired validation/warmup per case; measured backend order alternates",
        "percentiles": "p95 omitted below 20 successful samples; small sample medians are development observations",
        "firstByteTiming": null,
        "firstByteTimingReason": "not instrumented; this benchmark measures launch through completion",
        "cases": results,
        "failedCases": failures
    });
    if let Some(log) = &mut progress {
        log.write(&json!({
            "schema": "native-pwsh-benchmark-progress-v1",
            "event": "runCompleted",
            "completedCases": report["cases"].as_array().expect("case array").len(),
            "failedCases": failures,
            "report": report
        }))?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(failures == 0)
}

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("benchmark failed: {error}");
            std::process::exit(1);
        }
    }
}
