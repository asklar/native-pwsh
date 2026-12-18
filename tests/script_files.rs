// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

mod support;

use native_pwsh::{CapturedOutput, Context, Session};
use std::process::Command;
use support::FreshWorkingDirectory;

fn context(root: &std::path::Path) -> Context {
    let mut context = Context::from_snapshot(root.into(), std::env::vars_os().collect());
    for name in ["TMP", "TEMP", "TMPDIR"] {
        context.set_env(name, Some(root.into()));
    }
    context.set_env("NO_COLOR", Some("1".into()));
    context.set_env("TERM", Some("dumb".into()));
    context.set_env("PSExecutionPolicyPreference", Some("Bypass".into()));
    context.rendering.ansi = false;
    context
}

#[test]
#[cfg(windows)]
fn supported_script_files_match_powershell_in_commands_pipelines_and_file_mode() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    for (name, source) in [
        ("hello.ps1", "'hello'"),
        ("caller.ps1", "$value"),
        (
            "paths.ps1",
            "Get-Content -LiteralPath \"$PSScriptRoot\\data.txt\"",
        ),
        ("native.ps1", "cmd.exe /d /c exit 9"),
        (
            "child.ps1",
            "param($name='default', $count=2)\n$name; $count",
        ),
        ("parent.ps1", "& '.\\child.ps1' -name 'nested' -count 3"),
        (
            "relative.ps1",
            "& \"$PSScriptRoot\\child.ps1\" -name 'relative'; $PSCommandPath",
        ),
        (
            "scoped.ps1",
            "$value='child'; $value; return 'returned'; 'never'",
        ),
        ("metadata.ps1", "$PSScriptRoot; $PSCommandPath"),
        (
            "functions.ps1",
            "function localvalue { param($v) $v }; localvalue 'local'",
        ),
        ("exit.ps1", "'before exit'; exit 7; 'never'"),
        ("early.ps1", "if ($true) { return 'early' }; 'never'"),
    ] {
        std::fs::write(root.join(name), source).unwrap();
    }
    std::fs::write(root.join("data.txt"), "file content").unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(root.join("nested").join("use-parent.ps1"), "parentmetadata").unwrap();
    std::fs::write(root.join("definition-scope.ps1"),
        "function parentmetadata { $PSScriptRoot; $PSCommandPath }; & \"$PSScriptRoot\\nested\\use-parent.ps1\"",
    ).unwrap();
    let context = context(root);
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        ".\\hello.ps1",
        "& '.\\child.ps1' 'positional' 4",
        "& '.\\child.ps1' -count 3 -name 'named'",
        "'before'; & '.\\hello.ps1' | ForEach-Object { \"[$_]\" }; 'after'",
        "& '.\\parent.ps1'",
        "& '.\\relative.ps1'",
        "& '.\\definition-scope.ps1'",
        "$value='caller'; & '.\\scoped.ps1'; $value",
        "$value='caller'; & '.\\caller.ps1'",
        "& '.\\metadata.ps1'",
        "& '.\\functions.ps1'",
        "function localvalue { 'caller' }; & '.\\functions.ps1'; localvalue",
        "& '.\\paths.ps1'",
        "& '.\\early.ps1'",
        "& '.\\exit.ps1'; \"$LASTEXITCODE/$?\"; 'after'",
        "& '.\\native.ps1'; \"$LASTEXITCODE/$?\"",
        "& '.\\hello.ps1'; & '.\\hello.ps1'",
        "$result = & '.\\child.ps1' 'captured'; $result",
        "& '.\\hello.ps1' | more.com",
    ] {
        let expected = Command::new(&oracle)
            .current_dir(root)
            .envs(&context.environment)
            .args(["-nop", "-noni", "-c", source])
            .output()
            .unwrap();
        let mut output = CapturedOutput::default();
        let result = Session::new(context.clone())
            .execute(source, &mut output)
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        assert_eq!(
            Some(result.completion.exit_code),
            expected.status.code(),
            "{source}"
        );
        assert_eq!(output.stdout, expected.stdout, "{source}");
        assert_eq!(output.stderr, expected.stderr, "{source}");
    }
    for (file, arguments) in [
        ("hello.ps1", vec![]),
        ("child.ps1", vec!["-name", "file argument", "-count", "3"]),
        ("exit.ps1", vec![]),
        ("native.ps1", vec![]),
    ] {
        let expected = Command::new(&oracle)
            .current_dir(root)
            .envs(&context.environment)
            .args(["-nop", "-noni", "-File", file])
            .args(&arguments)
            .output()
            .unwrap();
        let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .current_dir(root)
            .envs(&context.environment)
            .args(["--mode", "native-only", "-nop", "-noni", "-File", file])
            .args(&arguments)
            .output()
            .unwrap();
        assert_eq!(actual.status.code(), expected.status.code(), "{file}");
        assert_eq!(actual.stdout, expected.stdout, "{file}");
        assert_eq!(actual.stderr, expected.stderr, "{file}");
    }
}

#[test]
fn nested_unsupported_and_cycles_reject_the_entire_invocation_without_effects() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    for (name, source) in [
        ("bad.ps1", "'bad' > 'inside.txt'; [Not.Supported]::Call()"),
        ("parent.ps1", "& '.\\bad.ps1'"),
        ("cycle.ps1", "& '.\\cycle.ps1'"),
        (
            "unused.ps1",
            "function unused { [Not.Supported]::Call() }; 'otherwise supported'",
        ),
        (
            "requires.ps1",
            "#requires -Version 999\n'bad' > 'inside.txt'",
        ),
        ("invalid.ps1", "}; 'bad' > 'inside.txt'; function ignored {"),
        ("dynamic.ps1", "$target='.\\bad.ps1'; & $target"),
    ] {
        std::fs::write(root.join(name), source).unwrap();
        let source = format!("'bad' > 'prefix.txt'; & '.\\{name}'; 'bad' > 'after.txt'");
        assert!(
            native_pwsh::plan(&source, &context(root)).is_err(),
            "{name}"
        );
        for touched in ["prefix.txt", "inside.txt", "after.txt"] {
            assert!(!root.join(touched).exists(), "{name}: {touched}");
        }
    }
}

#[test]
fn script_sources_are_bounded_and_encodings_and_authorization_fail_closed() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    let path = root.join("encoded.ps1");
    let mut context = context(root);
    for little in [true, false] {
        let mut bytes = if little {
            vec![0xff, 0xfe]
        } else {
            vec![0xfe, 0xff]
        };
        for unit in "'encoded'".encode_utf16() {
            bytes.extend_from_slice(&if little {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        std::fs::write(&path, bytes).unwrap();
        let plan = native_pwsh::plan("& '.\\encoded.ps1'", &context).unwrap();
        let mut output = CapturedOutput::default();
        native_pwsh::execute(plan, &mut context, &mut output).unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "encoded");
    }
    for bytes in [vec![0xff], b"# SIG # Begin signature block\n'bad'".to_vec()] {
        std::fs::write(&path, bytes).unwrap();
        assert!(native_pwsh::plan("& '.\\encoded.ps1'", &context).is_err());
    }
    std::fs::write(&path, "'safe'").unwrap();
    context.set_env("PSExecutionPolicyPreference", Some("AllSigned".into()));
    assert!(native_pwsh::plan("& '.\\encoded.ps1'", &context)
        .err()
        .unwrap()
        .reason
        .contains("AllSigned"));
    context.set_env("PSExecutionPolicyPreference", Some("Bypass".into()));
    let zone = format!("{}:Zone.Identifier", path.display());
    std::fs::write(&zone, "[ZoneTransfer]\r\nZoneId=3").unwrap();
    assert!(native_pwsh::plan("& '.\\encoded.ps1'", &context).is_err());
    std::fs::remove_file(zone).unwrap();
    context.limits.max_source_bytes = 128;
    std::fs::write(&path, format!("'{}'", "x".repeat(256))).unwrap();
    assert!(native_pwsh::plan("& '.\\encoded.ps1'", &context).is_err());
}

#[test]
fn execution_uses_the_planned_script_bytes_and_does_not_reread_the_file() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    std::fs::write(root.join("child.ps1"), "'original'").unwrap();
    std::fs::write(root.join("parent.ps1"), "& \"$PSScriptRoot\\child.ps1\"").unwrap();
    let mut context = context(root);
    let plan = native_pwsh::plan("& '.\\parent.ps1'", &context).unwrap();
    std::fs::write(root.join("child.ps1"), "'changed' > 'bad.txt'").unwrap();
    std::fs::remove_file(root.join("parent.ps1")).unwrap();
    let mut output = CapturedOutput::default();
    native_pwsh::execute(plan, &mut context, &mut output).unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "original");
    assert!(!root.join("bad.txt").exists());
}

#[test]
fn metadata_scope_is_restored_and_file_functions_do_not_leak_into_the_session() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    std::fs::write(
        root.join("child.ps1"),
        "function childonly { 'child' }; childonly",
    )
    .unwrap();
    let mut session = Session::new(context(root));
    session
        .execute("& '.\\child.ps1'", &mut CapturedOutput::default())
        .unwrap();
    assert!(matches!(
        session.execute("childonly", &mut CapturedOutput::default()),
        Err(native_pwsh::SessionError::Unsupported(_))
    ));
    assert!(matches!(
        session.execute("$PSScriptRoot", &mut CapturedOutput::default()),
        Err(native_pwsh::SessionError::Unsupported(_))
    ));
}

#[test]
fn unsupported_nested_source_falls_back_once_with_original_command_and_arguments() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    std::fs::write(
        root.join("fallback.ps1"),
        "param($message)\n'inside' >> 'trace.txt'; [Console]::WriteLine('fallback {0}', $message)",
    )
    .unwrap();
    let context = context(root);
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let source = "'prefix' >> 'trace.txt'; & '.\\fallback.ps1' 'once'; 'after' >> 'trace.txt'";
    let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(root)
        .envs(&context.environment)
        .args(["--fallback-pwsh"])
        .arg(&oracle)
        .args(["-nop", "-noni", "-c", source])
        .output()
        .unwrap();
    assert_eq!(actual.status.code(), Some(0), "{actual:?}");
    assert_eq!(actual.stdout, b"fallback once\r\n");
    assert!(actual.stderr.is_empty());
    assert_eq!(
        std::fs::read(root.join("trace.txt")).unwrap(),
        b"prefix\r\ninside\r\nafter\r\n"
    );
}

#[test]
fn script_lookup_and_contents_cannot_depend_on_prior_invocation_mutations() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    std::fs::write(root.join("child.ps1"), "'original'").unwrap();
    let context = context(root);
    for source in [
        "'changed' > 'child.ps1'; & '.\\child.ps1'",
        "Set-Location '.'; & '.\\child.ps1'",
        "$env:PATH='changed'; & '.\\child.ps1'",
        "cmd.exe /d /c echo changed; & '.\\child.ps1'",
        "'input' | & '.\\child.ps1'",
        ". '.\\child.ps1'",
    ] {
        assert!(native_pwsh::plan(source, &context).is_err(), "{source}");
        assert_eq!(
            std::fs::read(root.join("child.ps1")).unwrap(),
            b"'original'"
        );
    }
}

#[test]
fn script_function_shadowing_cannot_hide_unsupported_unused_caller_definitions() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    std::fs::write(
        root.join("child.ps1"),
        "function shadowed { 'child' }; shadowed",
    )
    .unwrap();
    let source = "function shadowed { [Not.Supported]::Call() }; & '.\\child.ps1'";
    assert!(native_pwsh::plan(source, &context(root)).is_err());
}
