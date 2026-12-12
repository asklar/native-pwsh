// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

#[path = "../test-support/catalog.rs"]
#[allow(dead_code)]
mod catalog;
mod support;

use catalog::{cases, compare, Backend, Sandbox};
use std::path::Path;
use std::process::Command;

fn run_source(
    executable: &Path,
    mode: Option<&str>,
    source: &str,
    fixture: &support::FreshWorkingDirectory,
) -> std::process::Output {
    let mut command = Command::new(executable);
    command
        .current_dir(fixture.path())
        .env("TEMP", fixture.path())
        .env("TMP", fixture.path())
        .env("PSModuleAnalysisCachePath", fixture.path().join("NUL"))
        .env("POWERSHELL_UPDATECHECK", "Off")
        .env("POWERSHELL_TELEMETRY_OPTOUT", "1");
    if let Some(mode) = mode {
        command
            .args(["-mode", mode, "--fallback-pwsh"])
            .arg(std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle"));
    }
    command
        .args(["-NoLogo", "-nop", "-noni", "-Command", source])
        .output()
        .unwrap()
}

#[test]
fn required_grammar_semicolons_reject_before_effects_and_match_pwsh() {
    let native = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    for tail in [
        "if($true); {'body'}",
        "if($false){'first'} elseif($true); {'second'}",
        "if($false){'first'} else; {'second'}",
        "foreach($value in @('body')); {$value}",
        "$value=@{Name=;'body'}",
        "$value=;'body'",
        "Write-Output 'first',;'second'",
        "'first',;'second'",
        "1 +; 2",
        "(;'body')",
        "$value=@{\n;Name='body'}",
        "if($false){$value=;\n'body'}",
    ] {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let source = format!("'once' >> 'trace.txt'; {tail}");
        let strict = run_source(native, Some("native-only"), &source, &fixture);
        assert_eq!(strict.status.code(), Some(65), "{tail}: {strict:?}");
        assert!(strict.stdout.is_empty(), "{tail}");
        assert!(!fixture.path().join("trace.txt").exists(), "{tail}");
        let actual = run_source(native, Some("auto"), &source, &fixture);
        let expected = run_source(Path::new(&oracle), None, &source, &fixture);
        assert_eq!(actual.status.code(), expected.status.code(), "{tail}");
        assert_eq!(actual.stdout, expected.stdout, "{tail}");
        assert_eq!(actual.stderr, expected.stderr, "{tail}");
        assert!(!fixture.path().join("trace.txt").exists(), "{tail}");
    }
    for source in [
        "if($false)\n{'first'}\nelse\n{'second'}",
        "foreach($value in @('first','second'))\n{$value}",
        "$value=\n1 +\n2; $value",
        "Write-Output 'first',\n'second'",
        "(\n'body')",
        "$value=@{\nName=\n'body'}; $value.Name",
    ] {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let actual = run_source(native, Some("native-only"), source, &fixture);
        let expected = run_source(Path::new(&oracle), None, source, &fixture);
        assert_eq!(actual.status.code(), Some(0), "{source}: {actual:?}");
        assert_eq!(actual.status.code(), expected.status.code(), "{source}");
        assert_eq!(actual.stdout, expected.stdout, "{source}");
        assert_eq!(actual.stderr, expected.stderr, "{source}");
    }
}

#[test]
fn powershell_specific_native_argument_forms_delegate_without_replay() {
    let executable = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases()
        .iter()
        .filter(|case| case.feature == "process:argument-boundaries")
    {
        let strict_fixture = support::FreshWorkingDirectory::new().unwrap();
        let strict = run_source(
            executable,
            Some("native-only"),
            case.source,
            &strict_fixture,
        );
        assert_eq!(strict.status.code(), Some(65), "{}: {strict:?}", case.id);
        assert!(strict.stdout.is_empty());
        assert!(!strict_fixture.path().join("trace.txt").exists());
        let actual = sandbox.run(executable, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        assert_eq!(actual.exit_code, Some(0), "{}", case.id);
        for observation in [&actual, &expected] {
            assert_eq!(
                observation.filesystem["work\\trace.txt"]["bytes"],
                serde_json::json!(b"once\r\n".as_slice())
            );
        }
    }
}

#[test]
fn malformed_pipes_and_explicit_pipeline_binding_refuse_before_effects() {
    for source in [
        "'once' >> 'trace.txt'; Write-Output 'ready' |",
        "'once' >> 'trace.txt'; Write-Output 'ready' | # incomplete",
        "'once' >> 'trace.txt'; Write-Output 'ready' |; Select-Object -First 1",
        "'once' >> 'trace.txt'; Write-Output 'ready' |\n; Select-Object -First 1",
        "'once' >> 'trace.txt'; if ($false) { Write-Output 'ready' |; Select-Object -First 1 }",
        "'once' >> 'trace.txt'; 'ready' |\n Write-Output 'after'",
    ] {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .current_dir(fixture.path())
            .args(["-mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(65), "{source}: {output:?}");
        assert!(output.stdout.is_empty(), "{source}");
        assert!(!fixture.path().join("trace.txt").exists(), "{source}");
    }
}

#[test]
fn pipe_grammar_matches_pwsh_in_auto_and_native_routes() {
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases()
        .iter()
        .filter(|case| case.feature == "language:pipeline-grammar")
    {
        let actual = sandbox
            .run(
                Path::new(env!("CARGO_BIN_EXE_native-pwsh")),
                case,
                Backend::Native,
            )
            .unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        if case.id.starts_with("pipe-empty-") {
            for observation in [&actual, &expected] {
                assert_eq!(observation.exit_code, Some(1), "{}", case.id);
                assert!(observation.stdout.is_empty(), "{}", case.id);
                assert!(
                    observation.filesystem.get("work\\trace.txt").is_none(),
                    "{}",
                    case.id
                );
            }
        } else {
            assert_eq!(
                actual.filesystem["work\\trace.txt"]["bytes"],
                serde_json::json!(b"once\r\n".as_slice()),
                "{}",
                case.id
            );
        }
    }
}
