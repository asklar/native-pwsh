// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

#[path = "../test-support/catalog.rs"]
mod catalog;

use catalog::{cases, compare, Backend, ExpectedRoute, Observation, Sandbox};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

fn assert_timing_segments(id: &str, observation: &Observation) {
    assert!(
        !observation.spawn.is_zero()
            && !observation.containment.is_zero()
            && !observation.run_after_resume.is_zero(),
        "{id}: actual Windows child launch must record every timing segment"
    );
    assert_eq!(
        observation.elapsed,
        observation.spawn + observation.containment + observation.run_after_resume,
        "{id}: timing segments must exactly partition launch-to-completion"
    );
}

#[test]
fn readonly_membership_repeatedly_preserves_the_semantic_parent_fixture() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let case = cases()
        .iter()
        .find(|case| case.id == "membership-where-named-tags")
        .unwrap();
    let mut sandbox = Sandbox::new().unwrap();
    for _ in 0..8 {
        let actual = sandbox.run(executable, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        for observation in [&actual, &expected] {
            assert_eq!(
                observation.filesystem["parent.txt"]["bytes"],
                serde_json::json!(b"owned parent\r\n".as_slice())
            );
        }
    }
}

#[test]
fn v1_cross_lane_composition_matches_pinned_oracle() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases()
        .iter()
        .filter(|case| case.feature == "integration:v1")
    {
        let actual = sandbox.run(executable, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        if case.route == ExpectedRoute::Native {
            assert_eq!(actual.exit_code, Some(0), "{}", case.id);
            assert!(actual.stderr.is_empty(), "{}", case.id);
            assert!(!actual.stdout.is_empty(), "{}", case.id);
        } else if case.id == "v1-cross-empty-pipe-function" {
            assert!(actual.filesystem.get("work\\trace.txt").is_none());
            assert!(expected.filesystem.get("work\\trace.txt").is_none());
        } else {
            for observation in [&actual, &expected] {
                assert_eq!(
                    observation.filesystem["work\\trace.txt"]["bytes"],
                    serde_json::json!(b"once\r\n".as_slice())
                );
            }
        }
    }
}

#[test]
fn compositional_streams_match_pinned_oracle_exactly() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases().iter().filter(|case| case.feature == "streams:v1") {
        let native = sandbox.run(executable, case, Backend::Native).unwrap();
        let pwsh = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &native, &pwsh).unwrap();
        match case.id {
            "streams-callback-order" => {
                for observation in [&native, &pwsh] {
                    assert_eq!(
                        observation.filesystem["work\\trace.txt"]["bytes"],
                        serde_json::json!(b"up\r\ndown\r\nup\r\ndown\r\n".as_slice())
                    );
                }
            }
            "streams-first-downstream" | "streams-stop-no-replay" | "streams-effectful-first" => {
                for observation in [&native, &pwsh] {
                    assert_eq!(
                        observation.filesystem["work\\trace.txt"]["bytes"],
                        serde_json::json!(b"once\r\n".as_slice())
                    );
                }
            }
            _ => {}
        }
    }
}

#[test]
fn runtime_search_cases_match_pinned_oracle() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    let mut failures = Vec::new();
    for case in cases().iter().filter(|case| {
        case.feature == "search:v1" || case.id == "v1-string-mutated-source-fallback"
    }) {
        let actual = sandbox.run(executable, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        if let Err(error) = compare(case, &actual, &expected) {
            failures.push(error);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn statistics_cases_match_pinned_oracle() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    let mut failures = Vec::new();
    for case in cases().iter().filter(|case| {
        case.feature == "statistics:v1"
            || matches!(
                case.id,
                "v1-measure-fractional-fallback" | "fallback-type-unknown-clr"
            )
    }) {
        let actual = sandbox.run(executable, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        if let Err(error) = compare(case, &actual, &expected) {
            failures.push(error);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn v1_cmdlet_cases_match_pinned_oracle() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    let mut failures = Vec::new();
    for case in cases().iter().filter(|case| {
        case.id.starts_with("v1-")
            || matches!(
                case.id,
                "sort-object-known-limitation"
                    | "measure-sum-known-limitation"
                    | "fallback-select-calculated-property"
                    | "fallback-where-presence-set"
            )
    }) {
        let actual = sandbox.run(executable, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        if let Err(error) = compare(case, &actual, &expected) {
            failures.push(error);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn content_pull_source_catalog_matches_pinned_oracle_exactly() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases()
        .iter()
        .filter(|case| case.feature == "streams:source-v1")
    {
        let native = sandbox.run(executable, case, Backend::Native).unwrap();
        let pwsh = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &native, &pwsh).unwrap();
        if case.id == "source-lines-effectful-first" {
            for observation in [&native, &pwsh] {
                assert_eq!(
                    observation.filesystem["work\\trace.txt"]["bytes"],
                    serde_json::json!(b"once\r\n".as_slice())
                );
            }
        }
    }
}

#[test]
fn integrated_parity_cases_match_pwsh_without_fallback_masking() {
    let native = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").unwrap_or_else(|| "pwsh".into());
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases()
        .iter()
        .filter(|case| case.feature == "integration:parity")
    {
        let actual = sandbox.run(native, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        if case.id == "integration-selected-type-fallback" {
            assert_eq!(
                actual.filesystem["work\\trace.txt"]["bytes"],
                serde_json::json!(b"once\r\n".as_slice())
            );
        } else {
            assert_eq!(actual.exit_code, Some(0), "{}", case.id);
            assert!(!actual.stdout.is_empty(), "{}", case.id);
            assert!(actual.stderr.is_empty(), "{}", case.id);
        }
    }
}

#[test]
fn filesystem_v1_catalog_matches_pinned_pwsh_with_native_only_positives() {
    let native = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE")
        .expect("filesystem v1 differential tests require PWSH_TEST_ORACLE");
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases().iter().filter(|case| {
        case.invocation.is_some()
            && matches!(
                case.feature,
                "Get-ChildItem" | "Get-Item" | "Test-Path" | "Set-Location"
            )
    }) {
        let actual = sandbox.run(native, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        if case.feature != "Set-Location" {
            assert_eq!(actual.exit_code, Some(0), "{}", case.id);
            assert!(actual.stderr.is_empty(), "{}", case.id);
        }
    }
}

#[test]
fn unsupported_console_overloads_still_delegate_once() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    for id in ["cli-fallback-source", "fallback-dotnet-once"] {
        let case = cases().iter().find(|case| case.id == id).unwrap();
        let actual = sandbox.run(executable, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        for observation in [&actual, &expected] {
            assert_eq!(observation.exit_code, Some(17), "{id}");
            assert_eq!(
                observation.filesystem["work\\trace.txt"]["bytes"],
                serde_json::json!(b"once\r\n".as_slice()),
                "{id}"
            );
        }
    }
}

#[test]
fn shared_case_matrix_matches_pwsh_without_fallback_masking_native_gaps() {
    let native_executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").unwrap_or_else(|| "pwsh".into());
    let caller_cwd = std::env::current_dir().unwrap();
    let caller_environment: std::collections::BTreeMap<_, _> = std::env::vars_os().collect();
    let mut sandbox = Sandbox::new().expect("create exclusively owned synthetic fixture");
    let mut failures = Vec::new();
    for (index, case) in cases().iter().enumerate() {
        let pair = if index % 2 == 0 {
            let native = sandbox.run(native_executable, case, Backend::Native);
            let pwsh = sandbox.run(Path::new(&oracle), case, Backend::Pwsh);
            (native, pwsh)
        } else {
            let pwsh = sandbox.run(Path::new(&oracle), case, Backend::Pwsh);
            let native = sandbox.run(native_executable, case, Backend::Native);
            (native, pwsh)
        };
        match pair {
            (Ok(native), Ok(pwsh)) => {
                for observation in [&native, &pwsh] {
                    assert_timing_segments(case.id, observation);
                }
                if let Err(error) = compare(case, &native, &pwsh) {
                    failures.push(error);
                }
                if case.id.starts_with("like-selected-") {
                    for (backend, observation) in [("native", &native), ("pwsh", &pwsh)] {
                        if observation.exit_code != Some(0) || observation.stdout.is_empty() {
                            failures.push(format!(
                                "{} {backend}: the required selected-object/property pipeline must succeed with nonempty output for the seeded src fixture",
                                case.id
                            ));
                        }
                    }
                }
                if case.id.starts_with("fallback-regex-")
                    || case.id.starts_with("fallback-type-")
                    || case.id == "regex-native-error-no-replay"
                    || case.id.starts_with("fallback-filesystem-")
                    || case.id == "fallback-test-path-wildcard-type"
                    || matches!(
                        case.id,
                        "fallback-throw-once"
                            | "fallback-dotnet-once"
                            | "fallback-unknown-select-property"
                            | "fallback-membership-unicode"
                            | "fallback-membership-numeric-format"
                            | "fallback-like-invalid-bracket"
                            | "fallback-like-invalid-range"
                            | "fallback-where-comparison-set"
                            | "fallback-where-regex-set"
                            | "fallback-where-type-set"
                            | "fallback-where-presence-set"
                            | "fallback-select-calculated-property"
                            | "native-error-no-replay"
                            | "cli-fallback-source"
                    )
                {
                    for (backend, observation) in [("native", &native), ("pwsh", &pwsh)] {
                        let trace = &observation.filesystem["work\\trace.txt"]["bytes"];
                        let expected = serde_json::json!(b"once\r\n".as_slice());
                        if trace != &expected {
                            failures.push(format!(
                                "{} {backend}: effectful prefix did not run exactly once: {trace}",
                                case.id
                            ));
                        }
                    }
                    if case.id == "fallback-unknown-select-property" {
                        for (backend, observation) in [("native", &native), ("pwsh", &pwsh)] {
                            if observation.exit_code != Some(1)
                                || !String::from_utf8_lossy(&observation.stderr)
                                    .contains("Select-Property")
                            {
                                failures.push(format!(
                                    "{} {backend}: expected CommandNotFound/exit 1, got {:?}, {:?}",
                                    case.id,
                                    observation.exit_code,
                                    String::from_utf8_lossy(&observation.stderr)
                                ));
                            }
                        }
                    }
                }
            }
            (native, pwsh) => failures.push(format!(
                "{} [{}]: independent runner failure: native={:?}, pwsh={:?}",
                case.id,
                case.feature,
                native.as_ref().err(),
                pwsh.as_ref().err()
            )),
        }
    }
    assert_eq!(
        std::env::current_dir().unwrap(),
        caller_cwd,
        "fixture changed caller cwd"
    );
    assert!(
        std::env::vars_os().collect::<std::collections::BTreeMap<_, _>>() == caller_environment,
        "fixture changed caller environment"
    );
    assert!(
        failures.is_empty(),
        "{} case failures:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn shared_regex_and_type_operator_cases_match_the_pinned_oracle() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    let mut failures = Vec::new();
    for case in cases().iter().filter(|case| {
        matches!(case.feature, "language:regex" | "language:types")
            || case.id.starts_with("operator-where-")
            || matches!(
                case.id,
                "fallback-where-regex-set" | "fallback-where-type-set"
            )
    }) {
        let native = sandbox.run(executable, case, Backend::Native).unwrap();
        let pwsh = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        if let Err(error) = compare(case, &native, &pwsh) {
            failures.push(error);
        }
        if case.source.starts_with("'once'") {
            for observation in [&native, &pwsh] {
                assert_eq!(
                    observation.filesystem["work\\trace.txt"]["bytes"],
                    serde_json::json!(b"once\r\n".as_slice()),
                    "{}: prefix must execute exactly once",
                    case.id
                );
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn filesystem_increment_has_native_required_expected_output_and_paired_oracle() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").unwrap_or_else(|| "pwsh".into());
    let mut sandbox = Sandbox::new().unwrap();
    for (id, expected) in [
        ("fallback-recursion-known-limitation", "deep\r\nnested.txt\r\nlast.txt\r\n"),
        ("fallback-wildcard-known-limitation", "alpha.txt\r\nbeta.txt\r\ncopy-source.txt\r\nempty.txt\r\nmove-source.txt\r\nremove-source.txt\r\nrename-source.txt\r\n"),
        ("gci-recursive-name", "deep\r\nnested.txt\r\ndeep\\last.txt\r\n"),
        ("gci-recursive-file", "nested.txt\r\nlast.txt\r\n"),
        ("gci-recursive-directory", "deep\r\n"),
        ("gci-filter-explicit-file", "alpha.txt\r\n"),
        ("gci-wildcard-hidden-name", "hidden.txt\r\n"),
        ("gci-recursive-wildcard-name", "nested.txt\r\ndeep\\last.txt\r\n"),
        ("gci-wildcard-empty", ""),
        ("gci-literal-brackets", "literal[1].txt\r\n"),
        ("gci-unicode-wildcard", "lines.txt\r\nliteral[1].txt\r\n雪.txt\r\n"),
        ("gci-recursive-unicode-name", "literal[1]\r\nlines.txt\r\nliteral[1].txt\r\n雪.txt\r\nliteral[1]\\inside.txt\r\n"),
        ("get-item-wildcard-empty", ""),
        ("get-item-literal-brackets", "literal[1].txt\r\n"),
        ("test-path-wildcard", "True\r\n"),
        ("test-path-wildcard-missing", "False\r\n"),
        ("test-path-literal-brackets", "True\r\n"),
    ] {
        let case = cases().iter().find(|case| case.id == id).unwrap();
        assert_eq!(case.route, ExpectedRoute::Native, "{id}");
        let native = sandbox.run(executable, case, Backend::Native).unwrap();
        let reference = sandbox.run(Path::new(&oracle), case, Backend::Pwsh).unwrap();
        compare(case, &native, &reference).unwrap();
        for observation in [&native, &reference] {
            assert_eq!(observation.exit_code, Some(0), "{id}");
            assert!(observation.stderr.is_empty(), "{id}");
            assert_eq!(observation.stdout, expected.as_bytes(), "{id}");
        }
    }
    for id in [
        "gci-recursive-default",
        "gci-recursive-filter",
        "gci-wildcard-objects",
    ] {
        let case = cases().iter().find(|case| case.id == id).unwrap();
        let native = sandbox.run(executable, case, Backend::Native).unwrap();
        let reference = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &native, &reference).unwrap();
        for observation in [&native, &reference] {
            assert_eq!(observation.exit_code, Some(0), "{id}");
            assert!(observation.stderr.is_empty(), "{id}");
            assert!(!observation.stdout.is_empty(), "{id}");
        }
    }
}

#[test]
fn catalog_covers_all_advertised_families_and_declares_known_gaps() {
    let mut identifiers = BTreeSet::new();
    for case in cases() {
        assert!(
            identifiers.insert(case.id),
            "duplicate case id: {}",
            case.id
        );
        assert!(!case.source.is_empty());
    }
    for family in [
        "Get-ChildItem",
        "Get-Item",
        "Test-Path",
        "Resolve-Path",
        "Join-Path",
        "Split-Path",
        "Get-Location",
        "Set-Location",
        "New-Item",
        "Copy-Item",
        "Move-Item",
        "Rename-Item",
        "Remove-Item",
        "Get-Content",
        "Set-Content",
        "Add-Content",
        "Select-String",
        "Out-File",
        "Where-Object",
        "ForEach-Object",
        "Select-Object",
        "Write-Output",
        "Write-Error",
        "Sort-Object",
        "Measure-Object",
        "ConvertFrom-Json",
        "ConvertTo-Json",
    ] {
        assert!(
            cases().iter().any(|case| case.feature == family),
            "missing {family}"
        );
    }
    let context = native_pwsh::Context::current().unwrap();
    for case in cases()
        .iter()
        .filter(|case| case.route == ExpectedRoute::Fallback)
    {
        assert!(
            case.invocation.is_some() || native_pwsh::plan(case.source, &context).is_err(),
            "{} no longer requires fallback: qualify it and update its explicit route",
            case.id
        );
        eprintln!(
            "Declared fallback/known limitation: {}: {}",
            case.id, case.source
        );
    }
}

#[test]
fn coverage_manifest_matches_executable_case_ids_features_and_routes() {
    let coverage: serde_json::Value =
        serde_json::from_str(include_str!("../test-support/coverage.json")).unwrap();
    assert_eq!(coverage["schema"], "native-pwsh-behavioral-coverage-v1");
    let expected: BTreeMap<_, _> = cases()
        .iter()
        .map(|case| {
            (
                case.id,
                (
                    case.feature,
                    match case.route {
                        ExpectedRoute::Native => "native",
                        ExpectedRoute::Fallback => "fallback",
                    },
                ),
            )
        })
        .collect();
    let mut documented = BTreeMap::new();
    for feature in coverage["features"].as_array().unwrap() {
        let name = feature["feature"].as_str().unwrap();
        for (field, route) in [("nativeCases", "native"), ("fallbackCases", "fallback")] {
            for id in feature[field].as_array().unwrap() {
                let id = id.as_str().unwrap();
                assert!(
                    documented.insert(id, (name, route)).is_none(),
                    "duplicate documented case {id}"
                );
            }
        }
    }
    assert_eq!(
        documented, expected,
        "coverage must not overstate executable evidence"
    );
    let native_count = expected
        .values()
        .filter(|(_, route)| *route == "native")
        .count();
    assert_eq!(coverage["counts"]["total"], expected.len());
    assert_eq!(coverage["counts"]["native"], native_count);
    assert_eq!(
        coverage["counts"]["fallback"],
        expected.len() - native_count
    );
    let families = coverage["advertisedCmdletFamilies"].as_array().unwrap();
    assert_eq!(families.len(), 27);
    for family in families {
        let name = family.as_str().unwrap();
        assert!(expected.values().any(|(feature, _)| *feature == name));
    }
    let mut explained = BTreeSet::new();
    for gap in coverage["unsupportedGaps"].as_array().unwrap() {
        assert!(!gap["reason"].as_str().unwrap().is_empty());
        for id in gap["fallbackCases"].as_array().unwrap() {
            let id = id.as_str().unwrap();
            assert_eq!(expected.get(id).map(|(_, route)| *route), Some("fallback"));
            explained.insert(id);
        }
    }
    for (id, (_, route)) in &expected {
        if *route == "fallback" {
            assert!(
                explained.contains(id),
                "fallback case lacks a documented gap: {id}"
            );
        }
    }
    let where_binding = &coverage["whereObjectBinding"];
    let sets = where_binding["sets"].as_array().unwrap();
    assert_eq!(
        sets.len() as u64,
        where_binding["reference"]["parameterSetCount"]
            .as_u64()
            .unwrap()
    );
    let mut set_names = BTreeSet::new();
    let mut gaps = BTreeSet::new();
    for set in sets {
        let name = set["name"].as_str().unwrap();
        assert!(
            set_names.insert(name),
            "duplicate Where parameter set {name}"
        );
        let native_ids = set["nativeCaseIds"].as_array().unwrap();
        if set["codePresent"].as_bool().unwrap() {
            assert!(
                !native_ids.is_empty(),
                "code-present set {name} has no qualified example"
            );
        } else {
            assert!(
                native_ids.is_empty(),
                "unimplemented set {name} claims native evidence"
            );
            gaps.insert(name);
        }
        for (field, route) in [("nativeCaseIds", "native"), ("fallbackCaseIds", "fallback")] {
            for id in set[field].as_array().unwrap() {
                assert_eq!(
                    expected.get(id.as_str().unwrap()),
                    Some(&("Where-Object", route)),
                    "{name}: parameter-form evidence must reference an actual Where case of the declared route"
                );
            }
        }
    }
    let mut explained_sets = BTreeSet::new();
    for family in where_binding["remainingSetFamilies"].as_array().unwrap() {
        for name in family["sets"].as_array().unwrap() {
            assert!(explained_sets.insert(name.as_str().unwrap()));
        }
    }
    assert_eq!(
        explained_sets, gaps,
        "every missing Where set needs an explicit gap"
    );
    for form in where_binding["forms"].as_array().unwrap() {
        for id in form["nativeCaseIds"].as_array().unwrap() {
            assert_eq!(
                expected.get(id.as_str().unwrap()),
                Some(&("Where-Object", "native"))
            );
        }
    }
    for context in coverage["operatorContextCoverage"]["contexts"]
        .as_array()
        .unwrap()
    {
        for id in context["nativeCaseIds"].as_array().unwrap() {
            assert_eq!(
                expected.get(id.as_str().unwrap()).map(|(_, route)| *route),
                Some("native"),
                "operator-context evidence must reference a native-required executable case"
            );
        }
    }
    for id in coverage["operatorContextCoverage"]["calculatedSelect"]["fallbackCaseIds"]
        .as_array()
        .unwrap()
    {
        assert_eq!(
            expected.get(id.as_str().unwrap()),
            Some(&("Select-Object", "fallback"))
        );
    }
}

#[test]
fn fixture_recreates_mutation_inputs_before_every_backend_launch() {
    let native = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let case = cases()
        .iter()
        .find(|case| case.id == "remove-item-file")
        .unwrap();
    let mut fixture = Sandbox::new().unwrap();
    let first = fixture.run(native, case, Backend::Native).unwrap();
    let second = fixture.run(native, case, Backend::Native).unwrap();
    assert_timing_segments(case.id, &first);
    assert_timing_segments(case.id, &second);
    assert_ne!(
        first.exit_code,
        Some(65),
        "reset validation must execute natively"
    );
    assert_eq!(first.exit_code, Some(0), "{:?}", first.stderr);
    assert_eq!(second.exit_code, Some(0), "{:?}", second.stderr);
    compare(case, &first, &second).unwrap();
    assert!(first.filesystem.get("work\\remove-source.txt").is_none());
}

#[test]
fn oracle_identity_is_a_fixed_isolated_probe_not_a_catalog_workload() {
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").unwrap_or_else(|| "pwsh".into());
    let cwd = std::env::current_dir().unwrap();
    let environment: BTreeMap<_, _> = std::env::vars_os().collect();
    let identity = catalog::oracle_identity(Path::new(&oracle)).unwrap();
    for key in ["Version", "Home", "Framework", "Culture"] {
        assert!(
            identity[key].is_string(),
            "missing oracle identity field {key}"
        );
    }
    assert!(Path::new(identity["Home"].as_str().unwrap()).is_absolute());
    assert_eq!(std::env::current_dir().unwrap(), cwd);
    assert!(std::env::vars_os().collect::<BTreeMap<_, _>>() == environment);
    assert!(!cases().iter().any(|case| case.id == "oracle-identity"));
}

#[test]
fn fixture_rejects_sources_not_in_the_fixed_catalog() {
    let mut fixture = Sandbox::new().unwrap();
    let mut case = cases()[0];
    case.source = "Write-Output 'not a catalog workload'";
    let error = fixture
        .run(
            Path::new(env!("CARGO_BIN_EXE_native-pwsh")),
            &case,
            Backend::Native,
        )
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn comparison_is_exact_for_streams_exit_and_filesystem() {
    fn observation() -> Observation {
        Observation {
            stdout: b"\x1b[32mready\x1b[0m\r\n".to_vec(),
            stderr: vec![],
            exit_code: Some(0),
            elapsed: Duration::ZERO,
            spawn: Duration::ZERO,
            containment: Duration::ZERO,
            run_after_resume: Duration::ZERO,
            filesystem: serde_json::json!({"leaf":{"kind":"file","bytes":[1],"attributes":32}}),
        }
    }
    let case = &cases()[0];
    let expected = observation();
    for changed in 0..5 {
        let mut actual = observation();
        match changed {
            0 => actual.stdout = b"ready\r\n".to_vec(),
            1 => actual.stderr.push(b'!'),
            2 => actual.exit_code = Some(65),
            3 => actual.filesystem["leaf"]["bytes"] = serde_json::json!([2]),
            _ => actual.filesystem["leaf"]["attributes"] = serde_json::json!(2),
        }
        assert!(
            compare(case, &actual, &expected).is_err(),
            "difference {changed} ignored"
        );
    }
    let mut different_time = observation();
    different_time.elapsed = Duration::from_secs(2);
    different_time.spawn = Duration::from_millis(100);
    different_time.containment = Duration::from_millis(200);
    different_time.run_after_resume = Duration::from_millis(1700);
    compare(case, &different_time, &expected).unwrap();
}
