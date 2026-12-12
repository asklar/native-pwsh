// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]
mod support;

use native_pwsh::{CapturedOutput, Context, Session};
use std::os::windows::process::CommandExt;
use std::process::Command;
use support::FreshWorkingDirectory;

fn context(fixture: &FreshWorkingDirectory) -> Context {
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    for name in ["TEMP", "TMP", "TMPDIR"] {
        context.set_env(name, Some(fixture.path().into()));
    }
    for (name, value) in [
        ("NO_COLOR", "1"),
        ("TERM", "dumb"),
        ("POWERSHELL_UPDATECHECK", "Off"),
        ("POWERSHELL_TELEMETRY_OPTOUT", "1"),
    ] {
        context.set_env(name, Some(value.into()));
    }
    context.set_env(
        "PSModuleAnalysisCachePath",
        Some(fixture.path().join("NUL").into()),
    );
    context.rendering.ansi = false;
    context
}

#[test]
fn content_pipes_to_more_and_more_com_match_real_pwsh() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    std::fs::write(fixture.path().join("license.txt"), "one\r\ntwo\r\n雪\r\n").unwrap();
    std::fs::write(fixture.path().join("empty.txt"), "").unwrap();
    let context = context(&fixture);
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        "gc license.txt|more.com",
        "gc license.txt|more",
        "gc empty.txt|more.com; $?; $LASTEXITCODE",
        "gc missing.txt|more.com; $?; $LASTEXITCODE",
    ] {
        let expected = Command::new(&oracle)
            .creation_flags(0x0800_0000)
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-nop", "-noni", "-c", source])
            .output()
            .unwrap();
        let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .creation_flags(0x0800_0000)
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-mode", "native-only", "-nop", "-noni", "-c", source])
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
fn retained_functions_do_not_prevent_direct_native_calls_and_arguments_use_session_values() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = Session::new(context(&fixture));
    session
        .execute(
            "function retained { 'retained' }; $message='native'",
            &mut CapturedOutput::default(),
        )
        .unwrap();
    let mut output = CapturedOutput::default();
    session
        .execute("cmd.exe /d /c echo $message", &mut output)
        .unwrap();
    assert_eq!(output.stdout, b"native\r\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn native_stdin_matches_outputencoding_and_handles_early_consumer_exit() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    std::fs::write(fixture.path().join("owner"), b"native-api-test-owned").unwrap();
    std::fs::write(fixture.path().join("license.txt"), "one\r\n雪-🦀\r\n").unwrap();
    let executable = fixture.path().join("stdin-probe.exe");
    let compilation = Command::new("rustc")
        .current_dir(fixture.path())
        .env("TEMP", fixture.path())
        .env("TMP", fixture.path())
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests\\support\\api_child.rs"))
        .args(["--crate-name", "native_stdin_probe", "-o"])
        .arg(&executable)
        .output()
        .unwrap();
    assert!(compilation.status.success(), "{compilation:?}");
    let mut context = context(&fixture);
    context.set_env("NPWSH_API_OWNED_ROOT", Some(fixture.path().into()));
    context.set_env("NPWSH_API_STDIN", Some("read".into()));
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let source = format!(
        "gc license.txt | & '{}'",
        executable.to_str().unwrap().replace('\'', "''")
    );
    let expected = Command::new(oracle)
        .current_dir(fixture.path())
        .envs(&context.environment)
        .args(["-nop", "-noni", "-c", &source])
        .output()
        .unwrap();
    assert_eq!(expected.status.code(), Some(0), "{expected:?}");
    let bytes = std::fs::read(fixture.path().join("stdin-bytes")).unwrap();
    std::fs::remove_file(fixture.path().join("stdin-bytes")).unwrap();
    let mut session = Session::new(context);
    session
        .execute(&source, &mut CapturedOutput::default())
        .unwrap();
    assert_eq!(
        std::fs::read(fixture.path().join("stdin-bytes")).unwrap(),
        bytes
    );
    std::fs::write(fixture.path().join("large.txt"), "x".repeat(1024 * 1024)).unwrap();
    session
        .context
        .set_env("NPWSH_API_STDIN", Some("one".into()));
    let source = source.replace("gc license.txt", "gc large.txt -Raw");
    session
        .execute(&source, &mut CapturedOutput::default())
        .unwrap();
    assert_eq!(
        std::fs::read(fixture.path().join("stdin-bytes")).unwrap(),
        b"x"
    );
    session.context.set_env("NPWSH_API_STDIN", None);
    session
        .context
        .set_env("NPWSH_API_CHILD_VALUE", Some("owned".into()));
    session.context.set_env("NPWSH_API_WAIT", Some("1".into()));
    let cancelled = session.context.cancelled.clone();
    let ready = fixture.path().join("ready");
    std::thread::scope(|scope| {
        scope.spawn(move || {
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready.exists() {
                assert!(
                    Instant::now() < deadline,
                    "native stdin consumer never became ready"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let id: u32 = std::fs::read_to_string(&ready).unwrap().parse().unwrap();
            #[link(name = "kernel32")]
            extern "system" {
                fn OpenProcess(access: u32, inherit: i32, id: u32) -> *mut std::ffi::c_void;
                fn WaitForSingleObject(handle: *mut std::ffi::c_void, timeout: u32) -> u32;
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            }
            // SAFETY: observe only the exact test-owned child PID from its owned ready file.
            let handle = unsafe { OpenProcess(0x0010_0000, 0, id) };
            assert!(!handle.is_null());
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            // SAFETY: the owned process handle remains live through this bounded wait.
            let signaled = unsafe { WaitForSingleObject(handle, 5000) };
            unsafe { CloseHandle(handle) };
            assert_eq!(signaled, 0, "cancelled stdin consumer was not terminated");
        });
        assert!(matches!(
            session.execute(
                &format!("'once' >> 'trace.txt'; {source}"),
                &mut CapturedOutput::default()
            ),
            Err(native_pwsh::SessionError::Execution(_))
        ));
    });
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\n"
    );
    session
        .context
        .cancelled
        .store(false, std::sync::atomic::Ordering::Relaxed);
    session
        .execute("42", &mut CapturedOutput::default())
        .unwrap();
}
