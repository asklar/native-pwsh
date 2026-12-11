// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use native_pwsh::{model::*, process};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        for _ in 0..100 {
            let path = std::env::temp_dir().join(format!(
                "process-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create owned process fixture: {error}"),
            }
        }
        panic!("cannot allocate a fresh process fixture");
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // A deliberately surviving child exits when this fixture-owned lease disappears.
        let _ = std::fs::remove_file(self.0.join("lifetime"));
        for _ in 0..250 {
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        eprintln!(
            "could not clean owned process fixture: {}",
            self.0.display()
        );
    }
}

fn oracle(context: &Context) -> PathBuf {
    let pinned = std::env::var_os("NATIVE_PWSH_TEST_PWSH").map(PathBuf::from);
    process::resolve_fallback(context, pinned.as_deref())
        .expect("actual pwsh required; set NATIVE_PWSH_TEST_PWSH to an absolute executable")
}

#[test]
fn explain_identifies_the_actual_cli_artifact_and_cwd_without_execution() {
    let workspace = Workspace::new();
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_native-pwsh"));
    for (mode, source, expected) in [
        ("auto", "'ready'", "native"),
        ("auto", "[unsupported.Type]::Call()", "fallback"),
        ("native-only", "[unsupported.Type]::Call()", "unsupported"),
    ] {
        let result = std::process::Command::new(&executable)
            .current_dir(&workspace.0)
            .args([
                "--mode",
                mode,
                "--explain",
                "-nop",
                "-noni",
                "-Command",
                source,
            ])
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(if expected == "unsupported" { 65 } else { 0 })
        );
        assert!(result.stderr.is_empty());
        let metadata: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(metadata["mode"], expected);
        assert_eq!(metadata["execution"], false);
        let reported_executable = PathBuf::from(metadata["executable"].as_str().unwrap());
        assert!(reported_executable.is_absolute());
        assert_eq!(
            reported_executable.canonicalize().unwrap(),
            executable.canonicalize().unwrap()
        );
        assert_eq!(
            PathBuf::from(metadata["cwd"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            workspace.0.canonicalize().unwrap()
        );
        assert!(metadata["debug_assertions"].is_boolean());
        assert_eq!(metadata["package_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            metadata["binary_bytes"].as_u64(),
            Some(executable.metadata().unwrap().len())
        );
        assert!(
            metadata["binary_modified_unix_ms"].is_u64()
                || metadata["binary_modified_unix_ms"].is_null()
        );
    }
}

#[test]
fn cli_profile_and_host_mode_preflight_has_no_source_effects() {
    let workspace = Workspace::new();
    let executable = env!("CARGO_BIN_EXE_native-pwsh");
    for (mode, flags, expected) in [
        ("auto", vec!["-c"], "fallback"),
        ("native-only", vec!["-c"], "unsupported"),
        ("auto", vec!["-nop", "-NoExit", "-c"], "fallback"),
        ("native-only", vec!["-nop", "-NoExit", "-c"], "unsupported"),
    ] {
        let result = std::process::Command::new(executable)
            .current_dir(&workspace.0)
            .args(["-mode", mode, "-explain"])
            .args(flags)
            .arg("'once' >> 'trace.txt'")
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(if mode == "native-only" { 65 } else { 0 })
        );
        assert!(result.stderr.is_empty());
        let metadata: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(metadata["mode"], expected);
        assert_eq!(metadata["execution"], false);
        assert!(!workspace.0.join("trace.txt").exists());
    }
    let result = std::process::Command::new(executable)
        .current_dir(&workspace.0)
        .args(["-mode", "native-only", "-c", "'once' >> 'trace.txt'"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(65));
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("-NoProfile"));
    assert!(!workspace.0.join("trace.txt").exists());
}

#[test]
fn fallback_uses_original_source_snapshot_and_explicit_exit() {
    let workspace = Workspace::new();
    let mut context = Context::current().unwrap();
    let pwsh = oracle(&context);
    context.cwd = workspace.0.clone();
    context.set_env("NATIVE_PWSH_MARKER", Some("snapshot-雪.txt".into()));
    let source = "$x = 'untouched ''quote'' 雪'\n[IO.File]::WriteAllText((Join-Path $PWD $env:NATIVE_PWSH_MARKER), $x)\nexit 37";
    assert_eq!(
        process::run_fallback(source, &context, Some(&pwsh)).unwrap(),
        37
    );
    assert_eq!(
        std::fs::read_to_string(workspace.0.join("snapshot-雪.txt")).unwrap(),
        "untouched 'quote' 雪"
    );
}

#[test]
fn phase_diagnostics_are_opt_in_and_preserve_fallback_streams_and_status() {
    let workspace = Workspace::new();
    let pwsh = oracle(&Context::current().unwrap());
    for enabled in [None, Some("0"), Some("1")] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_native-pwsh"));
        if let Some(value) = enabled {
            command.env("NATIVE_PWSH_PHASE_TIMINGS", value);
        } else {
            command.env_remove("NATIVE_PWSH_PHASE_TIMINGS");
        }
        let result = command
            .current_dir(&workspace.0)
            .args(["--fallback-pwsh"])
            .arg(&pwsh)
            .args([
                "-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
                "[Console]::Out.Write('child-output');[Console]::Error.WriteLine('child-error');exit 37",
            ])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(37));
        assert_eq!(result.stdout, b"child-output");
        let stderr = String::from_utf8(result.stderr).unwrap();
        let mut phases = Vec::new();
        for line in stderr.lines() {
            if line == "child-error" {
                continue;
            }
            assert_eq!(enabled, Some("1"), "unexpected default stderr: {line}");
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(value["elapsed_us"].is_u64());
            assert_eq!(value.as_object().unwrap().len(), 2);
            phases.push(value["native_pwsh_phase"].as_str().unwrap().to_owned());
        }
        assert!(stderr.lines().any(|line| line == "child-error"));
        if enabled == Some("1") {
            for expected in [
                "context",
                "console.install",
                "plan",
                "fallback.resolve",
                "process.wait",
                "invocation",
            ] {
                assert!(phases.iter().any(|phase| phase == expected), "{expected}");
            }
            #[cfg(windows)]
            for expected in [
                "process.job_create",
                "process.create",
                "process.contain_resume",
            ] {
                assert!(phases.iter().any(|phase| phase == expected), "{expected}");
            }
        } else {
            assert!(phases.is_empty());
        }
    }
}

#[test]
fn quiet_fallback_observes_programmatic_cancellation_and_reaps_child() {
    let workspace = Workspace::new();
    let mut context = Context::current().unwrap();
    context.cwd = workspace.0.clone();
    let pwsh = oracle(&context);
    let cancelled = context.cancelled.clone();
    let ready = workspace.0.join("ready");
    let worker_ready = ready.clone();
    let start = std::time::Instant::now();
    let result = std::thread::scope(|scope| {
        scope.spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            while !worker_ready.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            cancelled.store(true, Ordering::Relaxed);
        });
        process::run_fallback(
            "[IO.File]::WriteAllText((Join-Path $PWD 'ready'), [string]$PID);Start-Sleep -Seconds 30;[IO.File]::WriteAllText((Join-Path $PWD 'late'), 'must not run')",
            &context,
            Some(&pwsh),
        )
    });
    assert_eq!(result.unwrap_err().message, "execution cancelled");
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    assert!(
        ready.is_file(),
        "child did not reach the cancellation fixture"
    );
    assert!(!workspace.0.join("late").exists());
    #[cfg(windows)]
    {
        let pid = std::fs::read_to_string(ready).unwrap();
        let result = std::process::Command::new(pwsh)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("if (Get-Process -Id {pid} -ErrorAction Ignore) {{ exit 1 }}"),
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "cancelled fallback child remains alive"
        );
    }
}

#[test]
fn native_drains_both_streams_with_nonzero_exit() {
    let workspace = Workspace::new();
    let mut context = Context::current().unwrap();
    context.cwd = workspace.0.clone();
    let pwsh = oracle(&context);
    let mut output = CapturedOutput::default();
    let args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "[Console]::Out.Write(('o'*131072));[Console]::Error.Write(('e'*131072));exit 29",
    ]
    .map(String::from);
    assert_eq!(
        process::run_native(pwsh.to_str().unwrap(), &args, &context, &mut output).unwrap(),
        29
    );
    assert_eq!(output.stdout, vec![b'o'; 131072]);
    assert_eq!(output.stderr, vec![b'e'; 131072]);
}

#[test]
fn native_output_failure_stops_child_instead_of_waiting_for_more_output() {
    struct Reject;
    impl Output for Reject {
        fn write(&mut self, _: Stream, _: &[u8]) -> Result<(), EngineError> {
            Err(EngineError::new("sink failed"))
        }
    }
    let workspace = Workspace::new();
    let mut context = Context::current().unwrap();
    context.cwd = workspace.0.clone();
    let pwsh = oracle(&context);
    let args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "while ($true) {[Console]::Out.Write(('o'*8192));[Console]::Error.Write(('e'*8192))}",
    ]
    .map(String::from);
    let start = std::time::Instant::now();
    let error =
        process::run_native(pwsh.to_str().unwrap(), &args, &context, &mut Reject).unwrap_err();
    assert_eq!(error.message, "sink failed");
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn resolver_uses_only_snapshot_and_rejects_recursive_fallback() {
    let mut context = Context::current().unwrap();
    context.set_env("PATH", Some("".into()));
    assert!(process::resolve_executable("pwsh.exe", &context).is_err());
    assert!(process::resolve_fallback(&context, Some(&std::env::current_exe().unwrap())).is_err());
    assert!(process::resolve_fallback(&context, Some(std::path::Path::new("pwsh.exe"))).is_err());
}

#[cfg(windows)]
#[test]
fn resolver_honors_pathext_order_and_rejects_ambiguous_paths() {
    let workspace = Workspace::new();
    std::fs::write(workspace.0.join("choice.cmd"), b"").unwrap();
    std::fs::write(workspace.0.join("choice.exe"), b"").unwrap();
    let mut context = Context::current().unwrap();
    context.set_env("PATH", Some(workspace.0.as_os_str().into()));
    context.set_env("PATHEXT", Some(".CMD;.EXE".into()));
    assert!(process::resolve_executable("choice", &context)
        .unwrap_err()
        .reason
        .contains(".exe/.com"));
    context.set_env("PATHEXT", Some(".EXE;.CMD".into()));
    assert_eq!(
        process::resolve_executable("choice", &context).unwrap(),
        workspace.0.join("choice.exe").canonicalize().unwrap()
    );
    for path in [
        "C:choice.exe",
        "\\choice.exe",
        "\\\\?\\C:\\choice.exe",
        "choice.ps1",
    ] {
        assert!(
            process::resolve_executable(path, &context).is_err(),
            "{path}"
        );
    }
}

#[cfg(windows)]
#[test]
fn successful_fallback_does_not_kill_intentional_background_processes() {
    let workspace = Workspace::new();
    let mut context = Context::current().unwrap();
    let pwsh = oracle(&context);
    context.cwd = workspace.0.clone();
    context.set_env("NATIVE_PWSH_ORACLE", Some(pwsh.as_os_str().into()));
    let lifetime = workspace.0.join("lifetime");
    std::fs::write(&lifetime, b"owned").unwrap();
    context.set_env("NATIVE_PWSH_LIFETIME", Some(lifetime.into_os_string()));
    let code = process::run_fallback(
            "$p=Start-Process -FilePath $env:NATIVE_PWSH_ORACLE -ArgumentList '-NoLogo','-NoProfile','-NonInteractive','-Command','while (Test-Path -LiteralPath $env:NATIVE_PWSH_LIFETIME) { Start-Sleep -Milliseconds 20 }' -PassThru;[IO.File]::WriteAllText((Join-Path $PWD 'pid'),[string]$p.Id);exit 0",
            &context,
            Some(&pwsh),
        ).unwrap();
    assert_eq!(code, 0);
    let pid: u32 = std::fs::read_to_string(workspace.0.join("pid"))
        .unwrap()
        .parse()
        .unwrap();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
        fn TerminateProcess(handle: *mut std::ffi::c_void, code: u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: target only the pid created by this test, then close its owned handle.
    unsafe {
        let handle = OpenProcess(0x0010_0001, 0, pid);
        assert!(
            !handle.is_null(),
            "background process did not survive successful fallback"
        );
        let state = WaitForSingleObject(handle, 0);
        TerminateProcess(handle, 0);
        WaitForSingleObject(handle, 5000);
        CloseHandle(handle);
        assert_eq!(state, 258, "background child was unexpectedly terminated");
    }
}

#[cfg(windows)]
#[test]
fn cancellation_terminates_windows_job_descendants() {
    struct Cancel {
        token: std::sync::Arc<std::sync::atomic::AtomicBool>,
        bytes: Vec<u8>,
    }

    impl Output for Cancel {
        fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if stream == Stream::Output {
                self.bytes.extend_from_slice(bytes);
                if self.bytes.contains(&b'\n') {
                    self.token.store(true, Ordering::Relaxed);
                }
            }
            Ok(())
        }
    }
    let workspace = Workspace::new();
    let mut context = Context::current().unwrap();
    context.cwd = workspace.0.clone();
    let pwsh = oracle(&context);
    context.set_env("NATIVE_PWSH_ORACLE", Some(pwsh.as_os_str().into()));
    let args = ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
        "$p=Start-Process -FilePath $env:NATIVE_PWSH_ORACLE -ArgumentList '-NoLogo','-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30' -PassThru;[Console]::Out.WriteLine($p.Id);Start-Sleep -Seconds 30"]
        .map(String::from);
    let mut output = Cancel {
        token: context.cancelled.clone(),
        bytes: Vec::new(),
    };
    let start = std::time::Instant::now();
    let error =
        process::run_native(pwsh.to_str().unwrap(), &args, &context, &mut output).unwrap_err();
    assert_eq!(error.message, "execution cancelled");
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    let pid: u32 = String::from_utf8(output.bytes)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: query only synchronize access; a returned valid handle is closed once.
    unsafe {
        let handle = OpenProcess(0x0010_0000, 0, pid);
        if !handle.is_null() {
            let result = WaitForSingleObject(handle, 5000);
            CloseHandle(handle);
            assert_eq!(result, 0, "descendant remains alive after cancellation");
        }
    }
}
