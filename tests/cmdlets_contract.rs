// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

mod support;

use native_pwsh::{CapturedOutput, Context};
use std::process::Command;

#[test]
fn default_filesystem_sort_preserves_objects_and_matches_pwsh() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let work = fixture.path().join("work");
    let runtime = fixture.path().join("runtime");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&runtime).unwrap();
    for directory in ["a-dir", "z-dir"] {
        std::fs::create_dir(work.join(directory)).unwrap();
    }
    for (name, contents) in [
        ("README.md", "readme"),
        ("b.txt", "beta"),
        ("a-dir\\same.txt", "first"),
        ("z-dir\\same.txt", "second"),
        ("a-dir\\z.txt", "third"),
        ("z-dir\\a.txt", "fourth"),
    ] {
        std::fs::write(work.join(name), contents).unwrap();
    }
    let mut context = Context::from_snapshot(work.clone(), std::env::vars_os().collect());
    for name in ["TEMP", "TMP", "TMPDIR"] {
        context.set_env(name, Some(runtime.clone().into_os_string()));
    }
    context.set_env(
        "PSModuleAnalysisCachePath",
        Some(runtime.join("NUL").into()),
    );
    context.set_env("NO_COLOR", Some("1".into()));
    context.set_env("TERM", Some("dumb".into()));
    context.set_env("POWERSHELL_UPDATECHECK", Some("Off".into()));
    context.set_env("POWERSHELL_TELEMETRY_OPTOUT", Some("1".into()));
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let sources = [
        "gci | Sort-Object -Descending | Where-Object -Property Name -EQ README.md",
        "Get-ChildItem | Sort-Object | Select-Object -ExpandProperty Name",
        "Get-ChildItem | Sort-Object -Descending | Select-Object -ExpandProperty Name",
        "Get-ChildItem -Recurse | Sort-Object | Select-Object -ExpandProperty FullName",
        "Get-ChildItem -Recurse | Sort-Object -Descending -Stable | Select-Object -ExpandProperty FullName",
        "Get-Item 'z-dir\\same.txt','a-dir\\same.txt' | Sort-Object | Select-Object -ExpandProperty FullName",
        "Get-Item 'README.md','README.md' | Sort-Object -Unique | Select-Object -ExpandProperty FullName",
        "Get-ChildItem | Sort-Object -Property Name -Descending | Select-Object -ExpandProperty Name",
        "Get-ChildItem 'a-dir\\missing-*' | Sort-Object | Select-Object -ExpandProperty Name",
        "Resolve-Path 'z-dir','a-dir' | Sort-Object -Descending | Select-Object -ExpandProperty Path",
    ];
    for source in sources {
        let expected = Command::new(&oracle)
            .current_dir(&work)
            .envs(&context.environment)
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
            .current_dir(&work)
            .envs(&context.environment)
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
    let mut session = native_pwsh::Session::new(context);
    let mut output = CapturedOutput::default();
    session
        .execute("$files=Get-ChildItem", &mut output)
        .unwrap();
    let source = "$files | Sort-Object -Descending | Where-Object -Property Name -EQ README.md | Select-Object -ExpandProperty Name";
    session.execute(source, &mut output).unwrap();
    assert_eq!(output.stdout, b"README.md\r\n");
    assert!(output.stderr.is_empty());
    let mut output = CapturedOutput::default();
    assert!(matches!(session.execute(
        "'bad' > 'touched.txt'; gci | Sort-Object -Descending | Where-Object -Property Name -EQ",
        &mut output,
    ), Err(native_pwsh::SessionError::Unsupported(_))));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(!work.join("touched.txt").exists());
    for (name, contents) in [
        ("README.md", "readme"),
        ("a-dir\\same.txt", "first"),
        ("z-dir\\same.txt", "second"),
    ] {
        assert_eq!(std::fs::read_to_string(work.join(name)).unwrap(), contents);
    }
    std::fs::write(work.join("é.txt"), "unicode").unwrap();
    std::fs::write(work.join("雪.txt"), "unicode").unwrap();
    let source = "Get-ChildItem | Sort-Object -Descending | Select-Object -ExpandProperty FullName";
    let expected = Command::new(&oracle)
        .current_dir(&work)
        .envs(&session.context.environment)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            source,
        ])
        .output()
        .unwrap();
    let mut output = CapturedOutput::default();
    let completion = session.execute(source, &mut output).unwrap();
    assert_eq!(
        Some(completion.completion.exit_code),
        expected.status.code()
    );
    assert_eq!(output.stdout, expected.stdout);
    assert_eq!(output.stderr, expected.stderr);
}

#[test]
fn unsupported_cmdlet_domains_reject_the_whole_source_before_effects() {
    for tail in [
        "1,'two' | Sort-Object",
        "1,'bad' | Measure-Object -Sum",
        "ConvertFrom-Json '[1e308,1e308]' | Measure-Object -Sum",
        "'a' | Select-String '(?=a)'",
        "if ($false) { 'a' | Select-String '(?=a)' }",
        "1 | Select-Object @{n='X';e={ 'effect' >> 'calculation.txt'; $_ }}",
        "1 | Select-Object @{n='X';e={ $(Write-Output $_) }}",
        "Set-Content 'new.txt' 'alpha'; Select-String '(?=a)' 'new.txt'",
        "Get-Content 'missing.txt' | Measure-Object -Sum",
    ] {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let source = format!("'once' >> 'trace.txt'; {tail}");
        let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .current_dir(fixture.path())
            .env("TEMP", fixture.path())
            .env("TMP", fixture.path())
            .env("PSModuleAnalysisCachePath", fixture.path().join("NUL"))
            .args([
                "--mode",
                "native-only",
                "-nop",
                "-noni",
                "-Command",
                &source,
            ])
            .output()
            .unwrap();
        assert_eq!(actual.status.code(), Some(65), "{tail}: {actual:?}");
        assert!(actual.stdout.is_empty(), "{tail}");
        assert_eq!(
            std::fs::read_dir(fixture.path()).unwrap().count(),
            0,
            "{tail}"
        );
    }
}

#[test]
fn changed_file_domains_fail_without_replaying_the_completed_prefix() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let path = fixture.path().join("input.txt");
    std::fs::write(&path, "alpha\r\n").unwrap();
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    let plan = native_pwsh::plan(
        "Select-String '^a' 'input.txt'; 'once' >> 'trace.txt'; Select-String '^a' 'input.txt'",
        &context,
    );
    // Both reads are runtime validated, without borrowing a source snapshot.
    assert!(plan.is_ok());
    let plan = native_pwsh::plan(
        "'once'; Get-Content 'input.txt' | Select-Object @{n='Line';e={$_}}; 'unreachable' >> 'trace.txt'",
        &context,
    )
    .unwrap();
    std::fs::write(&path, [0xff]).unwrap();
    let mut output = CapturedOutput::default();
    let result = native_pwsh::execute(plan, &mut context, &mut output);
    assert!(result.is_err());
    assert_eq!(output.stdout, b"once\r\n");
    assert!(!fixture.path().join("trace.txt").exists());
}

#[test]
fn sorting_and_matching_proofs_respect_bounded_work() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    context.limits.max_steps = 8;
    for source in [
        "'once' >> 'trace.txt'; 'abcdefgh' | Select-String 'abcdefgh'",
        "'once' >> 'trace.txt'; 8,7,6,5,4,3,2,1 | Sort-Object",
    ] {
        assert!(native_pwsh::plan(source, &context).is_err(), "{source}");
        assert!(!fixture.path().join("trace.txt").exists());
    }
}

#[test]
fn runtime_sources_do_not_need_content_snapshots_and_faults_never_replay() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    for source in [
        "Get-Content 'missing.txt' | Sort-Object",
        "Get-Content 'missing.txt' | Measure-Object Length -Sum",
        "Get-Content 'missing.txt' | Select-Object @{n='Size';e={$_.Length + 1}}",
        "& { Get-Content 'missing.txt' } | Sort-Object",
        "Select-String '^a' 'missing.txt'",
    ] {
        assert!(native_pwsh::plan(source, &context).is_ok(), "{source}");
    }
    let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .env("TEMP", fixture.path())
        .env("TMP", fixture.path())
        .args([
            "--mode",
            "auto",
            "-nop",
            "-noni",
            "-Command",
            "'once' >> 'trace.txt'; Get-Content 'missing.txt' | Sort-Object",
        ])
        .output()
        .unwrap();
    assert_eq!(actual.status.code(), Some(1), "{actual:?}");
    assert!(actual.stdout.is_empty(), "{actual:?}");
    assert!(!actual.stderr.is_empty());
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\n"
    );
}

#[test]
fn unsupported_runtime_unicode_pattern_fails_without_replay() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    std::fs::write(fixture.path().join("input.txt"), "雪 alpha\r\n").unwrap();
    let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .env("TEMP", fixture.path()).env("TMP", fixture.path())
        .args(["--mode", "auto", "-nop", "-noni", "-Command",
            "'once' >> 'trace.txt'; Get-Content 'input.txt' | Select-String '.'; 'unreachable' >> 'suffix.txt'"])
        .output().unwrap();
    assert_eq!(actual.status.code(), Some(1), "{actual:?}");
    assert!(
        String::from_utf8_lossy(&actual.stderr).contains("dot, negative classes"),
        "{actual:?}"
    );
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\n"
    );
    assert!(!fixture.path().join("suffix.txt").exists());
}

#[test]
fn runtime_statistic_overflow_fails_natively_without_replay() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    std::fs::write(fixture.path().join("input.txt"), b"first\r\nsecond\r\n").unwrap();
    let source = "'once' >> 'trace.txt'; Get-Content 'input.txt' | ForEach-Object {1e308} | Measure-Object -Sum; 'unreachable' >> 'suffix.txt'";
    let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .env("TEMP", fixture.path())
        .env("TMP", fixture.path())
        .args(["--mode", "auto", "-nop", "-noni", "-Command", source])
        .output()
        .unwrap();
    assert_eq!(actual.status.code(), Some(1), "{actual:?}");
    assert!(
        String::from_utf8_lossy(&actual.stderr).contains("finite Double sum limit"),
        "{actual:?}"
    );
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\n"
    );
    assert!(!fixture.path().join("suffix.txt").exists());
}

#[test]
fn file_encodings_and_match_modes_have_exact_dual_backend_output() {
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let slot = fixture.path().join("slot");
    let text = "beta\r\nalpha\r\nalpha\r\n";
    let unicode = [
        vec![0xff, 0xfe],
        text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    ]
    .concat();
    let utf8 = [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat();
    for (bytes, source, expected) in [
            (unicode.as_slice(), "Select-String '^a' -LiteralPath 'input.txt' -Encoding Unicode -Raw -List; Get-Content 'input.txt' -Encoding Unicode | Sort-Object -Unique",
                b"alpha\r\nalpha\r\nbeta\r\n".as_slice()),
            (utf8.as_slice(), "Select-String '^a' -LiteralPath 'input.txt' -Encoding utf8 -NotMatch -Raw; Select-String '^z' -LiteralPath 'input.txt' -Encoding utf8 -Quiet",
                b"beta\r\nFalse\r\n".as_slice()),
        ] {
            let mut observations = Vec::new();
            for native in [true, false] {
                if slot.exists() { std::fs::remove_dir_all(&slot).unwrap(); }
                std::fs::create_dir(&slot).unwrap();
                std::fs::write(slot.join("input.txt"), bytes).unwrap();
                let mut command = if native {
                    let mut command = Command::new(env!("CARGO_BIN_EXE_native-pwsh"));
                    command.args(["--mode", "native-only", "--fallback-pwsh"]).arg(&oracle);
                    command
                } else {
                    Command::new(&oracle)
                };
                let result = command.current_dir(&slot)
                    .env("TEMP", &slot).env("TMP", &slot)
                    .env("PSModuleAnalysisCachePath", slot.join("NUL"))
                    .args(["-nop", "-noni", "-Command", source]).output().unwrap();
                assert_eq!(result.status.code(), Some(0), "{source}: {result:?}");
                assert!(result.stderr.is_empty(), "{source}: {result:?}");
                assert_eq!(result.stdout, expected, "{source}");
                assert_eq!(std::fs::read(slot.join("input.txt")).unwrap(), bytes);
                assert_eq!(std::fs::read_dir(&slot).unwrap().count(), 1);
                observations.push(result);
            }
            assert_eq!(observations[0].stdout, observations[1].stdout);
            assert_eq!(observations[0].stderr, observations[1].stderr);
            assert_eq!(observations[0].status.code(), observations[1].status.code());
    }
}
