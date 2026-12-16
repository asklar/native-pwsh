// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

mod support;

use native_pwsh::{CapturedOutput, Context, Session, SessionError};
use std::process::Command;
use support::FreshWorkingDirectory;

fn context(fixture: &FreshWorkingDirectory) -> Context {
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    for (name, value) in [
        ("NPWSH_ENV_TEST_A", "alpha"),
        ("NPWSH_ENV_TEST_B", "beta"),
        ("NPWSH_ENV_TEST_EMPTY", ""),
        ("NPWSH_ENV_TEST_UNICODE", "雪-🦀"),
        ("NO_COLOR", "1"),
        ("TERM", "dumb"),
        ("POWERSHELL_UPDATECHECK", "Off"),
        ("POWERSHELL_TELEMETRY_OPTOUT", "1"),
    ] {
        context.set_env(name, Some(value.into()));
    }
    context.set_env("NPWSH_ENV_TEST_NEW", None);
    for name in ["TEMP", "TMP", "TMPDIR"] {
        context.set_env(name, Some(fixture.path().into()));
    }
    context.set_env(
        "PSModuleAnalysisCachePath",
        Some(fixture.path().join("NUL").into()),
    );
    context.rendering.ansi = false;
    context
}

#[test]
fn omitted_sort_property_uses_shared_type_defaults_and_composes_with_where() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = context(&fixture);
    context.environment.retain(|name, _| {
        name.to_str()
            .is_some_and(|name| name.bytes().all(|byte| (32..=126).contains(&byte)))
    });
    context.set_env("NPWSH_ENV_SORT_TEST", Some("owned-fixture-log".into()));
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        "gci env: | Sort-Object -Descending | Where-Object -Property Name -EQ NPWSH_ENV_SORT_TEST",
        "Get-Item Env:NPWSH_ENV_TEST_B,Env:NPWSH_ENV_TEST_A | Sort-Object | Select-Object Name,Value",
        "Get-Item Env:NPWSH_ENV_TEST_A,Env:NPWSH_ENV_TEST_B | Sort-Object -Descending | Select-Object -ExpandProperty Name",
        "Get-Item Env:NPWSH_ENV_TEST_A,Env:NPWSH_ENV_TEST_A | Sort-Object -Unique | Select-Object -ExpandProperty Name",
        "Get-Item Env:NPWSH_ENV_TEST_A,Env:NPWSH_ENV_TEST_B | Sort-Object -Property Value -Descending | Select-Object -ExpandProperty Name",
    ] {
        let expected=Command::new(&oracle).current_dir(fixture.path()).envs(&context.environment)
            .args(["-nop","-noni","-c",source]).output().unwrap();
        let actual=Command::new(env!("CARGO_BIN_EXE_native-pwsh")).current_dir(fixture.path()).envs(&context.environment)
            .args(["-mode","native-only","-nop","-noni","-c",source]).output().unwrap();
        assert_eq!(actual.status.code(),expected.status.code(),"{source}: {actual:?}");
        assert_eq!(actual.stdout,expected.stdout,"{source}");
        assert_eq!(actual.stderr,expected.stderr,"{source}");
    }
    let mut session = Session::new(context);
    let mut output = CapturedOutput::default();
    session.execute("gci env: | Sort-Object -Descending | Where-Object -Property Name -EQ NPWSH_ENV_SORT_TEST | Select-Object -ExpandProperty Value",&mut output).unwrap();
    assert_eq!(output.stdout, b"owned-fixture-log\r\n");
    let mut output = CapturedOutput::default();
    assert!(matches!(session.execute("'bad' > 'touched.txt'; gci env: | Sort-Object -Descending | Where-Object -Property Name -EQ NPWSH_ENV_SORT_TEST; [Unsupported.Type]::Call()",&mut output),Err(SessionError::Unsupported(_))));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(!fixture.path().join("touched.txt").exists());
}

#[test]
fn environment_provider_reads_mutations_types_and_errors_match_real_pwsh() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let context = context(&fixture);
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let sources = [
        "Get-ChildItem Env:NPWSH_ENV_TEST_A",
        "Get-ChildItem -Path Env:NPWSH_ENV_TEST_A",
        "gci -LiteralPath Env:NPWSH_ENV_TEST_A",
        "dir eNv:/NPWSH_ENV_TEST_A",
        "gci env:/NPWSH_ENV_TEST_* | Sort-Object Name",
        "Get-ChildItem Env:NPWSH_ENV_TEST_* -Name | Sort-Object",
        "Get-ChildItem Env:NPWSH_ENV_TEST_* -Recurse -Force | Sort-Object Name | Select-Object Name,Value",
        "Get-ChildItem Env:NPWSH_ENV_TEST_* | Sort-Object Name -Descending | Select-Object -ExpandProperty Value",
        "Get-Item Env:npwsh_env_test_a | Select-Object Name,Key,Value",
        "Get-Item -LiteralPath Env:NPWSH_ENV_TEST_EMPTY",
        "(Get-Item Env:NPWSH_ENV_TEST_A) -is [System.Collections.DictionaryEntry]",
        "Get-Item Env:NPWSH_ENV_TEST_A | ForEach-Object { $_ -is [hashtable] }",
        "Test-Path Env:; Test-Path Env:/ -PathType Container; Test-Path Env:NPWSH_ENV_TEST_A -PathType Leaf; Test-Path Env:NPWSH_ENV_TEST_A -PathType Container",
        "Test-Path -LiteralPath Env:NPWSH_ENV_TEST_NEW",
        "Test-Path Env:NPWSH_ENV_TEST_*",
        "Get-Item Env:NPWSH_ENV_TEST_NEW; $?",
        "Get-ChildItem Env:NPWSH_ENV_TEST_NEW; $?",
        "Get-ChildItem Env:NPWSH_ENV_TEST_NONE*; $?",
        "Set-Item Env:NPWSH_ENV_TEST_NEW 'created'; $env:NPWSH_ENV_TEST_NEW; Get-Item Env:NPWSH_ENV_TEST_NEW",
        "Set-Item -LiteralPath Env:NPWSH_ENV_TEST_A -Value 'changed' -PassThru; $env:NPWSH_ENV_TEST_A",
        "Set-Item Env:NPWSH_ENV_TEST_A ''; Get-Item Env:NPWSH_ENV_TEST_A",
        "Set-Item Env:NPWSH_ENV_TEST_A $null; Test-Path Env:NPWSH_ENV_TEST_A",
        "Set-Item 'Env:NPWSH_ENV_TEST_[AB]' 'both'; Get-ChildItem 'Env:NPWSH_ENV_TEST_[AB]' | Sort-Object Name",
        "New-Item Env:NPWSH_ENV_TEST_NEW -Value 'created'; $env:NPWSH_ENV_TEST_NEW",
        "New-Item Env:NPWSH_ENV_TEST_A -Value 'duplicate'; $?",
        "New-Item Env:NPWSH_ENV_TEST_A -Value 'replaced' -Force",
        "Clear-Item Env:NPWSH_ENV_TEST_A; Test-Path Env:NPWSH_ENV_TEST_A",
        "Remove-Item -LiteralPath Env:NPWSH_ENV_TEST_A -Force; $null -eq $env:NPWSH_ENV_TEST_A",
        "Remove-Item 'Env:NPWSH_ENV_TEST_[AB]'; Test-Path 'Env:NPWSH_ENV_TEST_[AB]'",
        "Remove-Item Env:NPWSH_ENV_TEST_NEW; $?",
        "Clear-Item Env:NPWSH_ENV_TEST_NEW; $?",
    ];
    for source in sources {
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
            .envs(&context.environment)
            .env_remove("NPWSH_ENV_TEST_NEW")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                source,
            ])
            .output()
            .unwrap();
        let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .current_dir(fixture.path())
            .envs(&context.environment)
            .env_remove("NPWSH_ENV_TEST_NEW")
            .args(["-mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{source}: {actual:?}"
        );
        assert_eq!(actual.stdout, expected.stdout, "{source}");
        assert_eq!(actual.stderr, expected.stderr, "{source}");
    }
}

#[test]
fn provider_and_variable_syntax_share_session_environment_without_changing_parent() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let parent = std::env::var_os("NPWSH_ENV_TEST_A");
    let mut session = Session::new(context(&fixture));
    for source in [
        "$env:NPWSH_ENV_TEST_A='variable'",
        "Set-Item Env:NPWSH_ENV_TEST_B 'provider'",
        "$env:NPWSH_ENV_TEST_NEW='new'",
    ] {
        session
            .execute(source, &mut CapturedOutput::default())
            .unwrap();
    }
    let mut output = CapturedOutput::default();
    session.execute("Get-Item Env:NPWSH_ENV_TEST_A | Select-Object -ExpandProperty Value; $env:NPWSH_ENV_TEST_B", &mut output).unwrap();
    assert_eq!(output.stdout, b"variable\r\nprovider\r\n");
    assert_eq!(std::env::var_os("NPWSH_ENV_TEST_A"), parent);
    assert!(session
        .environment_names()
        .any(|name| name == "NPWSH_ENV_TEST_NEW"));
    session
        .execute(
            "Remove-Item Env:NPWSH_ENV_TEST_NEW",
            &mut CapturedOutput::default(),
        )
        .unwrap();
    assert!(!session
        .environment_names()
        .any(|name| name == "NPWSH_ENV_TEST_NEW"));
}

#[test]
fn unsupported_provider_forms_never_execute_a_supported_prefix() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = Session::new(context(&fixture));
    for tail in [
        "Get-Item 'Env:NPWSH_ENV_TEST_A','file.txt'",
        "Set-Item Env:NPWSH_ENV_TEST_A 'changed'; [Unsupported.Type]::Call()",
        "Set-Location Env:",
        "Get-ChildItem Env: -File",
        "Set-Item Env:NPWSH_ENV_TEST_A @('unsupported','array')",
        "New-Item Env:NPWSH_ENV_TEST_NEW",
        "Get-Item Env:",
    ] {
        let before = session.context.environment.clone();
        let source = format!("'bad' > 'touched.txt'; {tail}");
        assert!(
            matches!(
                session.execute(&source, &mut CapturedOutput::default()),
                Err(SessionError::Unsupported(_))
            ),
            "{tail}"
        );
        assert_eq!(before, session.context.environment);
        assert!(!fixture.path().join("touched.txt").exists());
    }
}
