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
        ("NO_COLOR", "1"),
        ("TERM", "dumb"),
        ("NPWSH_API_TEST", "雪-native"),
        ("POWERSHELL_UPDATECHECK", "Off"),
        ("POWERSHELL_TELEMETRY_OPTOUT", "1"),
    ] {
        context.set_env(name, Some(value.into()));
    }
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

fn submit(session: &mut Session, source: &str) -> String {
    let mut output = CapturedOutput::default();
    let result = session
        .execute(source, &mut output)
        .unwrap_or_else(|error| panic!("{source}: {error}"));
    assert_eq!(result.completion.exit_code, 0, "{source}");
    assert!(output.stderr.is_empty(), "{source}: {:?}", output.stderr);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn operating_system_version_and_environment_getters_match_pinned_pwsh() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let context = context(&fixture);
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        "[System.Environment]::OSVersion.Version",
        "[Environment]::OSVersion.Version.ToString()",
        "[Environment]::OSVersion.Version.Major; [Environment]::OSVersion.Version.Minor; [Environment]::OSVersion.Version.Build; [Environment]::OSVersion.Version.Revision",
        "[Environment]::GetEnvironmentVariable('NPWSH_API_TEST')",
        "[Environment]::GetEnvironmentVariable('NPWSH_API_ABSENT')",
        "[Environment]::Is64BitProcess; [Environment]::Is64BitOperatingSystem; [Environment]::NewLine",
        "[Environment]::OSVersion.Version -is [version]",
        "[Environment]::OSVersion.Version | Select-Object -ExpandProperty Build",
    ] {
        let expected = Command::new(&oracle).current_dir(fixture.path()).envs(&context.environment)
            .args(["-nop","-noni","-c",source]).output().unwrap();
        let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh")).current_dir(fixture.path()).envs(&context.environment)
            .args(["-mode","native-only","-nop","-noni","-c",source]).output().unwrap();
        assert_eq!(actual.status.code(), expected.status.code(), "{source}: {actual:?}");
        assert_eq!(actual.stdout, expected.stdout, "{source}");
        assert_eq!(actual.stderr, expected.stderr, "{source}");
    }
}

#[test]
fn current_process_identity_is_truthful_and_typed_values_survive_submissions() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = Session::new(context(&fixture));
    assert_eq!(
        submit(&mut session, "[Environment]::ProcessId").trim(),
        std::process::id().to_string()
    );
    submit(
        &mut session,
        "$p=[System.Diagnostics.Process]::GetCurrentProcess()",
    );
    assert_eq!(
        submit(&mut session, "$p.Id").trim(),
        std::process::id().to_string()
    );
    assert_eq!(
        submit(&mut session, "$p.ProcessName").trim(),
        std::env::current_exe()
            .unwrap()
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
    );
    assert_eq!(
        submit(&mut session, "[Environment]::ProcessId -eq $p.Id").trim(),
        "True"
    );
    submit(&mut session, "$version=[Environment]::OSVersion.Version");
    assert_eq!(submit(&mut session, "$version.Revision").trim(), "0");
    assert_eq!(
        submit(&mut session, "$version.ToString()")
            .trim()
            .split('.')
            .count(),
        4
    );
    submit(&mut session, "$env:NPWSH_API_TEST='session'");
    assert_eq!(
        submit(
            &mut session,
            "[Environment]::GetEnvironmentVariable('NPWSH_API_TEST')"
        )
        .trim(),
        "session"
    );
}

#[test]
fn unsupported_types_members_launch_options_and_dead_code_reject_before_effects() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = Session::new(context(&fixture));
    for tail in [
        "[Environment]::Version",
        "[System.Type]::GetType('System.String')",
        "[System.Diagnostics.Process]::GetProcesses()",
        "[Environment]::GetEnvironmentVariable('PATH','Machine')",
        "if($false){ [Environment]::Exit(1) }",
        "$p=[System.Diagnostics.Process]::GetCurrentProcess(); $p.Kill()",
        "$s=[System.Diagnostics.ProcessStartInfo]::new('cmd.exe'); $s.UseShellExecute=$true",
        "$s=[System.Diagnostics.ProcessStartInfo]::new('cmd.exe'); $s.RedirectStandardOutput=$true",
        "$s=[System.Diagnostics.ProcessStartInfo]::new('cmd.exe'); $alias=$s; $alias.FileName='other.exe'",
        "$s=[System.Diagnostics.ProcessStartInfo]::new('cmd.exe'); if($true){$s.FileName='other.exe'}; $p=[System.Diagnostics.Process]::Start($s)",
        "$p=[System.Diagnostics.Process]::GetCurrentProcess(); $p.WaitForExit()",
        "$s=[System.Diagnostics.ProcessStartInfo]::new('cmd.exe'); $p=[System.Diagnostics.Process]::Start($s)",
    ] {
        let before = session.context.environment.clone();
        let mut output = CapturedOutput::default();
        let result = session.execute(&format!("'bad' > 'touched.txt'; {tail}"), &mut output);
        assert!(matches!(result, Err(SessionError::Unsupported(_))), "{tail}: {result:?}");
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert!(!fixture.path().join("touched.txt").exists());
        assert_eq!(before, session.context.environment);
    }
}

#[test]
fn process_start_info_argument_list_launch_wait_exit_and_environment_are_native() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = Session::new(context(&fixture));
    submit(
        &mut session,
        "$start=[System.Diagnostics.ProcessStartInfo]::new($env:ComSpec)",
    );
    submit(&mut session, "$start.UseShellExecute=$false");
    for argument in ["/d", "/c", "exit 17"] {
        submit(
            &mut session,
            &format!("$start.ArgumentList.Add('{argument}')"),
        );
    }
    submit(
        &mut session,
        "$child=[System.Diagnostics.Process]::Start($start)",
    );
    submit(&mut session, "$child.WaitForExit()");
    assert_eq!(submit(&mut session, "$child.ExitCode").trim(), "17");
    assert_eq!(submit(&mut session, "$child.HasExited").trim(), "True");
    assert_eq!(submit(&mut session, "$child.ProcessName").trim(), "cmd");
    assert_eq!(submit(&mut session, "$LASTEXITCODE"), "");
}

#[test]
fn straight_line_process_configuration_is_preflighted_as_one_invocation() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = Session::new(context(&fixture));
    let source = "$s=[System.Diagnostics.ProcessStartInfo]::new(); $s.FileName=$env:ComSpec; $s.ArgumentList.Add('/d'); $s.ArgumentList.Add('/c'); $s.ArgumentList.Add('exit 23'); $p=[System.Diagnostics.Process]::Start($s); $p.WaitForExit(); $p.ExitCode";
    assert_eq!(submit(&mut session, source).trim(), "23");
    let oracle = native_pwsh::process::resolve_fallback(
        &session.context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let expected = Command::new(oracle)
        .current_dir(fixture.path())
        .envs(&session.context.environment)
        .args(["-nop", "-noni", "-c", source])
        .output()
        .unwrap();
    let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .envs(&session.context.environment)
        .args(["-mode", "native-only", "-nop", "-noni", "-c", source])
        .output()
        .unwrap();
    assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
}

#[test]
fn one_shot_launches_must_be_owned_and_awaited_before_any_source_effects() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let context = context(&fixture);
    for tail in [
        "$p=[System.Diagnostics.Process]::Start($s)",
        "[System.Diagnostics.Process]::Start($s).Id",
        "$a=[System.Diagnostics.Process]::Start($s); $b=[System.Diagnostics.Process]::Start($s); $a.WaitForExit(); $a.WaitForExit()",
        "$a=[System.Diagnostics.Process]::Start($s); if($false){ $a.WaitForExit() }",
    ] {
        let source = format!("'before'; $s=[System.Diagnostics.ProcessStartInfo]::new($env:ComSpec); {tail}");
        assert!(native_pwsh::plan(&source, &context).is_err());
        assert!(!fixture.path().join("touched.txt").exists());
    }
}

#[test]
fn argument_list_matches_dotnet_and_cancellation_reaps_the_owned_child() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let fixture = FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    std::fs::write(root.join("owner"), b"native-api-test-owned").unwrap();
    let helper = root.join("api-child.exe");
    let compiled = Command::new("rustc")
        .current_dir(root)
        .env("TEMP", root)
        .env("TMP", root)
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests\\support\\api_child.rs"))
        .args(["--crate-name", "native_api_child", "-o"])
        .arg(&helper)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    let mut context = context(&fixture);
    context.set_env("NPWSH_API_OWNED_ROOT", Some(root.into()));
    context.set_env("NPWSH_API_CHILD_VALUE", Some("inherited-native-雪".into()));
    context.set_env("NPWSH_API_EXE", Some(helper.clone().into()));
    let args = ["", "two words", "a\"b", "trailing\\", "雪-🦀"];
    let mut source = "$s=[System.Diagnostics.ProcessStartInfo]::new($env:NPWSH_API_EXE); $s.WorkingDirectory=$env:NPWSH_API_OWNED_ROOT; $s.CreateNoWindow=$true;".to_owned();
    for argument in args {
        source.push_str(&format!(
            "$s.ArgumentList.Add('{}');",
            argument.replace('\'', "''")
        ));
    }
    source.push_str("$p=[System.Diagnostics.Process]::Start($s); $p.WaitForExit(); $p.ExitCode");
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let expected = Command::new(oracle)
        .current_dir(root)
        .envs(&context.environment)
        .args(["-nop", "-noni", "-c", &source])
        .output()
        .unwrap();
    let observation = std::fs::read(root.join("observation")).unwrap();
    std::fs::remove_file(root.join("observation")).unwrap();
    let mut session = Session::new(context);
    assert_eq!(submit(&mut session, &source).trim(), "37");
    assert_eq!(expected.status.code(), Some(0), "{expected:?}");
    assert_eq!(expected.stdout, b"37\r\n");
    assert!(expected.stderr.is_empty());
    assert_eq!(
        std::fs::read(root.join("observation")).unwrap(),
        observation
    );

    session.context.set_env("NPWSH_API_WAIT", Some("1".into()));
    submit(&mut session, "$p=[System.Diagnostics.Process]::Start($s)");
    let id: u32 = submit(&mut session, "$p.Id").trim().parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "owned child failed to become ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, id: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, timeout: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: observe only the exact child PID returned by this test session.
    let handle = unsafe { OpenProcess(0x0010_0000, 0, id) };
    assert!(!handle.is_null());
    let cancelled = session.context.cancelled.clone();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancelled.store(true, Ordering::Relaxed);
        });
        assert!(matches!(
            session.execute("$p.WaitForExit()", &mut CapturedOutput::default()),
            Err(SessionError::Execution(_))
        ));
    });
    // SAFETY: handle refers to the test-owned child and remains live through wait.
    let signaled = unsafe { WaitForSingleObject(handle, 5000) };
    unsafe { CloseHandle(handle) };
    assert_eq!(signaled, 0, "cancelled child was not reaped");
    session.context.cancelled.store(false, Ordering::Relaxed);
    assert_eq!(submit(&mut session, "$p.HasExited").trim(), "True");
    assert_eq!(submit(&mut session, "42").trim(), "42");
}
