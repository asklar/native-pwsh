// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]
mod support;

use native_pwsh::{CapturedOutput, Context, Session};
use std::process::Command;
use support::FreshWorkingDirectory;

fn redirected_file(path: &std::path::Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot inspect owned redirection fixture: {error}"),
    }
}

#[test]
fn host_output_without_oracle_preserves_separate_host_and_success_channels() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    context.rendering.ansi = false;
    let mut session = Session::new(context);
    let mut output = CapturedOutput::default();
    session.execute("Write-Host 'one','two' -Separator ':' -NoNewline; Write-Host 'end'; Write-Warning 'warning'; Write-Host 'visible' | Measure-Object | Select-Object -ExpandProperty Count",&mut output).unwrap();
    assert_eq!(
        output.stdout,
        b"one:twoend\r\nWARNING: warning\r\nvisible\r\n0\r\n"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn host_messages_match_pwsh_and_are_not_success_pipeline_data_or_redirection_bytes() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    for name in ["TEMP", "TMP", "TMPDIR"] {
        context.set_env(name, Some(fixture.path().into()));
    }
    context.set_env(
        "PSModuleAnalysisCachePath",
        Some(fixture.path().join("NUL").into()),
    );
    context.set_env("NO_COLOR", Some("1".into()));
    context.set_env("TERM", Some("dumb".into()));
    context.rendering.ansi = false;
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        "Write-Host 'hello'",
        "Write-Host",
        "Write-Host 'one','two' -Separator ':' -NoNewline; Write-Host 'end'",
        "Write-Host 'one' 'two'; $?",
        "Write-Host 'visible' | Measure-Object | Select-Object -ExpandProperty Count",
        "Write-Host 'visible' > 'redirect.txt'; Get-Content 'redirect.txt'; Write-Output 'data'",
        "Write-Warning 'warning'; $?",
        "1,2 | Select-Object @{n='Value';e={$_}}; Write-Host 'done'",
    ] {
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-nop", "-noni", "-c", source])
            .output()
            .unwrap();
        let expected_file = redirected_file(&fixture.path().join("redirect.txt"));
        if expected_file.is_some() {
            std::fs::remove_file(fixture.path().join("redirect.txt")).unwrap();
        }
        let mut session = Session::new(context.clone());
        let mut output = CapturedOutput::default();
        let completion = session
            .execute(source, &mut output)
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        assert_eq!(
            Some(completion.completion.exit_code),
            expected.status.code(),
            "{source}"
        );
        assert_eq!(output.stdout, expected.stdout, "{source}");
        assert_eq!(output.stderr, expected.stderr, "{source}");
        assert_eq!(
            redirected_file(&fixture.path().join("redirect.txt")),
            expected_file,
            "{source}"
        );
        if expected_file.is_some() {
            std::fs::remove_file(fixture.path().join("redirect.txt")).unwrap();
        }
    }
}
