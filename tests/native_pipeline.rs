// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]
mod support;

use native_pwsh::{CapturedOutput, Context, Session};
use std::os::windows::process::CommandExt;
use std::process::Command;
use support::FreshWorkingDirectory;

fn pipeline_fixture() -> (FreshWorkingDirectory, Context, std::path::PathBuf) {
    let fixture = FreshWorkingDirectory::new().unwrap();
    std::fs::write(fixture.path().join("owner"), b"native-api-test-owned").unwrap();
    let executable = fixture.path().join("pipeline-probe.exe");
    let compiled = Command::new("rustc")
        .current_dir(fixture.path())
        .env("TEMP", fixture.path())
        .env("TMP", fixture.path())
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests\\support\\api_child.rs"))
        .args(["--crate-name", "pipeline_probe", "-o"])
        .arg(&executable)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    let mut context = context(&fixture);
    context.set_env("NPWSH_API_OWNED_ROOT", Some(fixture.path().into()));
    context.set_env("NPWSH_PIPE_HELPER", Some("1".into()));
    (fixture, context, executable)
}

fn native(executable: &std::path::Path, args: &str) -> String {
    format!(
        "& '{}' {args}",
        executable.to_str().unwrap().replace('\'', "''")
    )
}

#[test]
fn formatted_objects_feed_native_stdin_like_powershell() {
    let (fixture, mut context, executable) = pipeline_fixture();
    let work = fixture.path().join("items");
    std::fs::create_dir(&work).unwrap();
    for (name, bytes) in [("alpha.txt", b"alpha".as_slice()), ("beta.txt", b"beta")] {
        let path = work.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_577_934_245),
            ))
            .unwrap();
    }
    context.cwd = work.clone();
    context.shell_filesystem_streaming = true;
    context.set_env("NPWSH_PIPE_TEXT", Some("environment text".into()));
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for producer in [
        "1,2,3",
        "$null",
        "@{Name='hello'}",
        "gci -File",
        "gci -recurse | where-object -property Length -lt 3000",
        "gci -File | Select-Object Name,Length",
        "& { 'hello'; 42 }",
        "& { $message='hello'; $message }",
        "& { $env:NPWSH_PIPE_TEXT }",
        "& { Write-Host 'host message'; 'hello' }",
        "& { 'hello'; 'inside' > 'inside.txt' }",
    ] {
        let source = format!("{producer} | {}", native(&executable, "record"));
        let expected = Command::new(&oracle)
            .current_dir(&work)
            .envs(&context.environment)
            .args(["-nop", "-noni", "-Command", &source])
            .output()
            .unwrap();
        assert!(expected.status.success(), "{source}: {expected:?}");
        let bytes = std::fs::read(fixture.path().join("received-bytes")).unwrap();
        std::fs::remove_file(fixture.path().join("received-bytes")).unwrap();
        let mut session = Session::new(context.clone());
        let mut output = CapturedOutput::default();
        let completion = session.execute(&source, &mut output).unwrap();
        assert_eq!(completion.completion.exit_code, 0, "{source}");
        assert_eq!(output.stdout, expected.stdout, "{source}");
        assert_eq!(output.stderr, expected.stderr, "{source}");
        assert_eq!(
            std::fs::read(fixture.path().join("received-bytes")).unwrap(),
            bytes,
            "{source}"
        );
    }
    for source in [
        "gci -recurse | where-object -property Length -lt 3000 | more",
        "gci -recurse | where-object -property Length -lt 3000 | more.com",
        "$lines = gci -File | more.com; $lines",
        "gci -File | more.com | Select-Object -First 4",
        "$lines = 1,2,3 | more.com; $lines",
        "1,2,3 | cmd.exe /d /c exit 7; \"$LASTEXITCODE/$?\"",
    ] {
        let expected = Command::new(&oracle)
            .current_dir(&work)
            .envs(&context.environment)
            .args(["-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        let mut session = Session::new(context.clone());
        let mut output = CapturedOutput::default();
        let result = session.execute(source, &mut output).unwrap();
        assert_eq!(Some(result.completion.exit_code), expected.status.code());
        assert_eq!(output.stdout, expected.stdout, "{source}");
        assert_eq!(output.stderr, expected.stderr, "{source}");
    }
}

#[test]
fn formatted_native_input_pumps_output_while_writing_and_aborts_on_sink_failure() {
    let (fixture, context, executable) = pipeline_fixture();
    let emitted = vec![b'x'; 2 * 1024 * 1024];
    std::fs::write(fixture.path().join("emit-bytes"), &emitted).unwrap();
    let line = "y".repeat(1024);
    std::fs::write(
        fixture.path().join("input.txt"),
        format!("{line}\r\n").repeat(256),
    )
    .unwrap();
    let source = format!(
        "'once' >> 'trace.txt'; Get-Content input.txt | {}",
        native(&executable, "duplex")
    );
    let (done, receiver) = std::sync::mpsc::channel();
    let cancelled = context.cancelled.clone();
    let watchdog = std::thread::spawn(move || {
        if receiver
            .recv_timeout(std::time::Duration::from_secs(15))
            .is_err()
        {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let mut session = Session::new(context.clone());
    let mut output = CapturedOutput::default();
    let result = session.execute(&source, &mut output);
    let _ = done.send(());
    watchdog.join().unwrap();
    result.unwrap();
    assert_eq!(output.stdout, emitted);
    assert!(output.stderr.is_empty());
    assert_eq!(
        std::fs::read(fixture.path().join("received-bytes")).unwrap(),
        std::fs::read(fixture.path().join("input.txt")).unwrap()
    );
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\n"
    );

    struct Fail;
    impl native_pwsh::Output for Fail {
        fn write(
            &mut self,
            _: native_pwsh::Stream,
            bytes: &[u8],
        ) -> Result<(), native_pwsh::EngineError> {
            if bytes.is_empty() {
                Ok(())
            } else {
                Err(native_pwsh::EngineError::new("owned test sink failed"))
            }
        }
    }
    let mut session = Session::new(context);
    let error = session.execute(&source, &mut Fail).unwrap_err();
    assert!(error.to_string().contains("owned test sink failed"));
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\nonce\r\n"
    );
}

#[test]
fn filesystem_objects_reach_native_stdin_before_upstream_finishes() {
    let (fixture, mut context, executable) = pipeline_fixture();
    let work = fixture.path().join("items");
    std::fs::create_dir(&work).unwrap();
    for index in 0..512 {
        std::fs::write(work.join(format!("file-{index:04}.txt")), b"fixture").unwrap();
    }
    context.cwd = work;
    context.shell_filesystem_streaming = true;
    let seen = fixture.path().join("seen.txt");
    let source = format!(
        "gci -File | ForEach-Object {{ 'seen' >> '{}'; $_ }} | {}",
        seen.to_str().unwrap().replace('\'', "''"),
        native(&executable, "witness")
    );
    struct Witness {
        root: std::path::PathBuf,
        acknowledged: bool,
    }
    impl native_pwsh::Output for Witness {
        fn write(
            &mut self,
            stream: native_pwsh::Stream,
            bytes: &[u8],
        ) -> Result<(), native_pwsh::EngineError> {
            if bytes.is_empty() {
                return Ok(());
            }
            assert_eq!(
                stream,
                native_pwsh::Stream::Output,
                "{}",
                String::from_utf8_lossy(bytes)
            );
            if !bytes.is_empty() && !self.acknowledged {
                assert!(self.root.join("first-input").exists());
                let count = std::fs::read_to_string(self.root.join("seen.txt"))
                    .unwrap()
                    .lines()
                    .count();
                assert!(
                    count > 0 && count < 512,
                    "source already produced {count} rows"
                );
                std::fs::write(self.root.join("input-ack"), b"continue").unwrap();
                self.acknowledged = true;
            }
            Ok(())
        }
    }
    let mut output = Witness {
        root: fixture.path().into(),
        acknowledged: false,
    };
    let mut session = Session::new(context);
    session.execute(&source, &mut output).unwrap();
    assert!(output.acknowledged);
    assert_eq!(std::fs::read_to_string(&seen).unwrap().lines().count(), 512);
    let bytes = std::fs::read(fixture.path().join("received-bytes")).unwrap();
    assert!(bytes
        .windows(b"file-0511.txt".len())
        .any(|part| part == b"file-0511.txt"));
}

#[test]
fn literal_scriptblock_strings_feed_native_stdin_like_pwsh() {
    let (fixture, context, executable) = pipeline_fixture();
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let copy = native(&executable, "copy");
    let record = native(&executable, "record");
    for (producer, bytes) in [
        ("& {\n'hello'\n}", "hello\r\n"),
        ("& { 'first'; ''; 'last' }", "first\r\n\r\nlast\r\n"),
        ("& { 'one','two' }", "one\r\ntwo\r\n"),
        ("& { '雪-🦀' }", "雪-🦀\r\n"),
        ("& { 'line1\nline2' }", "line1\nline2\r\n"),
        ("& {}", ""),
        ("$message='known'; & { $message }", "known\r\n"),
    ] {
        let source = format!(
            "'once' >> 'trace.txt'; 'before'; {producer} | {copy} | {record}; 'after'; $?; $LASTEXITCODE"
        );
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-nop", "-noni", "-c", &source])
            .output()
            .unwrap();
        assert_eq!(expected.status.code(), Some(0), "{source}: {expected:?}");
        assert_eq!(
            std::fs::read(fixture.path().join("received-bytes")).unwrap(),
            bytes.as_bytes(),
            "{source}"
        );
        std::fs::remove_file(fixture.path().join("received-bytes")).unwrap();
        let mut session = Session::new(context.clone());
        let mut output = CapturedOutput::default();
        let actual = session.execute(&source, &mut output).unwrap();
        assert_eq!(
            Some(actual.completion.exit_code),
            expected.status.code(),
            "{source}"
        );
        assert_eq!(output.stdout, expected.stdout, "{source}");
        assert_eq!(output.stderr, expected.stderr, "{source}");
        assert_eq!(
            std::fs::read(fixture.path().join("received-bytes")).unwrap(),
            bytes.as_bytes(),
            "{source}"
        );
        assert_eq!(
            std::fs::read(fixture.path().join("trace.txt")).unwrap(),
            b"once\r\nonce\r\n",
            "{source}"
        );
        std::fs::remove_file(fixture.path().join("trace.txt")).unwrap();
    }
}

#[test]
fn alternating_native_cmdlet_groups_match_pwsh_and_preserve_the_final_sink() {
    let (fixture, context, executable) = pipeline_fixture();
    std::fs::write(
        fixture.path().join("emit-bytes"),
        "beta\r\nalpha\n\n雪-🦀\rtail",
    )
    .unwrap();
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let emit = native(&executable, "emit");
    let copy = native(&executable, "copy");
    let record = native(&executable, "record");
    for pipeline in [
        format!("{emit} | Where-Object {{ $_ -like '*alpha*' }} | {record}"),
        format!("{emit} | Select-Object -First 0 | {record}"),
        format!("{emit} | {copy} | Select-Object -First 3 | {copy} | {record}"),
        format!("{emit} | Select-Object -First 4 | {copy} | Sort-Object | {copy} | Where-Object {{ $_ -like '*beta*' }} | {record}"),
        format!("{} | Where-Object {{ $_ -like '*' }} | {record}", native(&executable, "emit 7")),
        format!("$lines = {emit} | Where-Object {{ $_ -like '*alpha*' }} | {copy}; $lines"),
    ] {
        let source = format!("'once' >> 'trace.txt'; {pipeline}; \"$LASTEXITCODE/$?\"");
        let expected = Command::new(&oracle)
            .current_dir(fixture.path()).envs(&context.environment)
            .args(["-nop", "-noni", "-c", &source]).output().unwrap();
        let recorded = fixture.path().join("received-bytes");
        let bytes = if recorded.exists() {
            let bytes = std::fs::read(&recorded).unwrap();
            std::fs::remove_file(&recorded).unwrap();
            Some(bytes)
        } else { None };
        let mut session = Session::new(context.clone());
        let mut output = CapturedOutput::default();
        let result = session.execute(&source, &mut output).unwrap();
        assert_eq!(Some(result.completion.exit_code), expected.status.code(), "{source}");
        assert_eq!(output.stdout, expected.stdout, "{source}");
        assert_eq!(output.stderr, expected.stderr, "{source}");
        if let Some(bytes) = bytes {
            assert_eq!(std::fs::read(&recorded).unwrap(), bytes, "{source}");
            std::fs::remove_file(&recorded).unwrap();
        }
        assert_eq!(std::fs::read(fixture.path().join("trace.txt")).unwrap(), b"once\r\nonce\r\n", "{source}");
        std::fs::remove_file(fixture.path().join("trace.txt")).unwrap();
    }
}

#[test]
fn native_group_source_wait_drains_downstream_output_and_streams_input() {
    use native_pwsh::{EngineError, Output, Stream};
    for mode in ["gated-lines", "gated-eof"] {
        let (fixture, mut context, executable) = pipeline_fixture();
        std::fs::write(
            fixture.path().join("emit-bytes"),
            vec![b'x'; 2 * 1024 * 1024],
        )
        .unwrap();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        context.cancelled = cancel.clone();
        let (done, wait) = std::sync::mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            if wait
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_err()
            {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
        struct Wake {
            root: std::path::PathBuf,
            bytes: Vec<u8>,
        }
        impl Output for Wake {
            fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
                if bytes.is_empty() {
                    return Ok(());
                }
                assert_eq!(stream, Stream::Output);
                self.bytes.extend_from_slice(bytes);
                if self.bytes.len() == 2 * 1024 * 1024 {
                    std::fs::write(self.root.join("input-ack"), b"ready")?;
                }
                Ok(())
            }
        }
        let source = format!(
            "'once' >> 'trace.txt'; {} | Where-Object {{ $_ -like '*' }} | {}",
            native(&executable, mode),
            native(&executable, "duplex 0 observe")
        );
        let mut output = Wake {
            root: fixture.path().into(),
            bytes: Vec::new(),
        };
        let result = Session::new(context).execute(&source, &mut output);
        let _ = done.send(());
        watchdog.join().unwrap();
        assert_eq!(result.unwrap().completion.exit_code, 0);
        assert_eq!(output.bytes.len(), 2 * 1024 * 1024);
        assert!(output.bytes.iter().all(|byte| *byte == b'x'));
        assert_eq!(
            std::fs::read(fixture.path().join("received-bytes")).unwrap(),
            b"first\r\nsecond\r\n"
        );
        assert_eq!(
            std::fs::read(fixture.path().join("trace.txt")).unwrap(),
            b"once\r\n"
        );
    }
}

#[test]
fn native_stdin_rejects_unqualified_formats_and_source_before_any_effects() {
    let (fixture, context, executable) = pipeline_fixture();
    let copy = native(&executable, "copy");
    let mut session = Session::new(context);
    let producers = [
        "& { { 'hello' } }",
        "& { [System.Diagnostics.ProcessStartInfo]::new() }",
        "& { 'hello'; definitely-not-a-supported-command }",
    ];
    for producer in producers {
        let mut output = CapturedOutput::default();
        let source = format!("'bad' > 'prefix.txt'; {producer} | {copy}");
        assert!(
            matches!(
                session.execute(&source, &mut output),
                Err(native_pwsh::SessionError::Unsupported(_))
            ),
            "{source}"
        );
        assert!(
            output.stdout.is_empty() && output.stderr.is_empty(),
            "{source}"
        );
        for file in ["prefix.txt", "inside.txt", "copy.pid"] {
            assert!(!fixture.path().join(file).exists(), "{source}: {file}");
        }
    }
    let source = format!(
        "'bad' > 'prefix.txt'; & {{\n'hello'\n}} | {copy} | definitely-not-a-supported-command"
    );
    assert!(matches!(
        session.execute(&source, &mut CapturedOutput::default()),
        Err(native_pwsh::SessionError::Unsupported(_))
    ));
    assert!(!fixture.path().join("prefix.txt").exists());
    assert!(!fixture.path().join("copy.pid").exists());
}

#[test]
fn native_byte_chains_preserve_binary_data_without_engine_text_buffering() {
    let (fixture, mut context, executable) = pipeline_fixture();
    let bytes: Vec<u8> = (0..2 * 1024 * 1024)
        .map(|index| (index % 256) as u8)
        .collect();
    std::fs::write(fixture.path().join("emit-bytes"), &bytes).unwrap();
    context.limits.max_output_bytes = 4096;
    let source = format!(
        "{} | {} | {}",
        native(&executable, "emit"),
        native(&executable, "copy"),
        native(&executable, "record")
    );
    let mut session = Session::new(context);
    let mut output = CapturedOutput::default();
    let completion = session.execute(&source, &mut output).unwrap();
    assert_eq!(completion.completion.exit_code, 0);
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(
        std::fs::read(fixture.path().join("received-bytes")).unwrap(),
        bytes
    );
}

#[test]
fn native_output_becomes_strings_for_cmdlets_and_capture_with_correct_exit_status() {
    let (fixture, context, executable) = pipeline_fixture();
    std::fs::write(
        fixture.path().join("emit-bytes"),
        "beta\r\nalpha\n\n雪-🦀\rtail",
    )
    .unwrap();
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let emit = native(&executable, "emit");
    let copy = native(&executable, "copy");
    let cases = [
        format!("{emit} | Sort-Object"),
        format!("{emit} | {copy} | Select-Object -First 2; $?; $LASTEXITCODE"),
        format!("{emit} | Where-Object {{ $_ -like '*beta*' }}"),
        format!("{emit} | Measure-Object | Select-Object -ExpandProperty Count"),
        format!("{emit} | Select-Object -First 0; $?; $LASTEXITCODE"),
        format!("{emit} | Select-String 'alpha' -Raw"),
        format!("$lines={emit}; $lines | Select-Object -First 2; $LASTEXITCODE"),
        format!(
            "{} | {} ; $?; $LASTEXITCODE",
            native(&executable, "emit 7"),
            native(&executable, "copy 0")
        ),
        format!(
            "{} | Measure-Object | Select-Object -ExpandProperty Count; $?; $LASTEXITCODE",
            native(&executable, "emit 7")
        ),
    ];
    for source in cases {
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-nop", "-noni", "-c", &source])
            .output()
            .unwrap();
        let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-mode", "native-only", "-nop", "-noni", "-c", &source])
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
fn native_json_documents_and_unsupported_downstream_work_are_preflighted() {
    let (fixture, context, executable) = pipeline_fixture();
    std::fs::write(
        fixture.path().join("emit-bytes"),
        b"{\r\n\"name\":\"native\",\"count\":3\r\n}\r\n",
    )
    .unwrap();
    let source = format!(
        "{} | ConvertFrom-Json | ConvertTo-Json -Compress",
        native(&executable, "emit")
    );
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let expected = Command::new(oracle)
        .current_dir(fixture.path())
        .envs(&context.environment)
        .args(["-nop", "-noni", "-c", &source])
        .output()
        .unwrap();
    let mut session = Session::new(context);
    let mut output = CapturedOutput::default();
    let completion = session.execute(&source, &mut output).unwrap();
    assert_eq!(
        Some(completion.completion.exit_code),
        expected.status.code(),
        "{expected:?}"
    );
    assert_eq!(output.stdout, expected.stdout);
    assert_eq!(output.stderr, expected.stderr);
    std::fs::remove_file(fixture.path().join("emit.pid")).unwrap();
    for tail in [
        format!(
            "{} | definitely-not-a-supported-command.exe",
            native(&executable, "emit")
        ),
        format!(
            "{} | Where-Object {{ $true }} | {} | definitely-not-a-supported-command.exe",
            native(&executable, "emit"),
            native(&executable, "copy")
        ),
    ] {
        assert!(matches!(
            session.execute(
                &format!("'bad' > 'touched.txt'; {tail}"),
                &mut CapturedOutput::default()
            ),
            Err(native_pwsh::SessionError::Unsupported(_))
        ));
        assert!(!fixture.path().join("touched.txt").exists());
        assert!(!fixture.path().join("emit.pid").exists());
    }
}

#[test]
fn cancellation_stops_every_native_stage_without_replaying_the_prefix() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let (fixture, context, executable) = pipeline_fixture();
    let mut session = Session::new(context);
    for pipeline in [
        format!(
            "{} | Where-Object {{ $_ -like '*' }} | {}",
            native(&executable, "wait-lines"),
            native(&executable, "copy")
        ),
        format!(
            "{} | {} | Where-Object {{ $_ -like '*never*' }}",
            native(&executable, "wait-lines"),
            native(&executable, "copy")
        ),
        format!(
            "& {{\n'hello'\n}} | {} | {}",
            native(&executable, "copy"),
            native(&executable, "wait-lines")
        ),
    ] {
        let source = format!("'once' >> 'trace.txt'; {pipeline}");
        let cancelled = session.context.cancelled.clone();
        let root = fixture.path().to_owned();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !root.join("wait-lines.pid").exists() || !root.join("copy.pid").exists() {
                    if Instant::now() >= deadline {
                        cancelled.store(true, Ordering::Relaxed);
                        panic!("native chain failed to start both owned stages");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                #[link(name = "kernel32")]
                extern "system" {
                    fn OpenProcess(access: u32, inherit: i32, id: u32) -> *mut std::ffi::c_void;
                    fn WaitForSingleObject(handle: *mut std::ffi::c_void, timeout: u32) -> u32;
                    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                }
                let handles = ["wait-lines.pid", "copy.pid"].map(|file| {
                    let id: u32 = std::fs::read_to_string(root.join(file))
                        .unwrap()
                        .parse()
                        .unwrap();
                    // SAFETY: observe only PIDs written by this test's owned helpers.
                    let handle = unsafe { OpenProcess(0x0010_0000, 0, id) };
                    assert!(!handle.is_null());
                    handle
                });
                cancelled.store(true, Ordering::Relaxed);
                for handle in handles {
                    // SAFETY: both owned process handles remain live until closed below.
                    let result = unsafe { WaitForSingleObject(handle, 5000) };
                    unsafe { CloseHandle(handle) };
                    assert_eq!(result, 0, "cancelled native chain left a stage running");
                }
            });
            assert!(matches!(
                session.execute(&source, &mut CapturedOutput::default()),
                Err(native_pwsh::SessionError::Execution(_))
            ));
        });
        for file in ["wait-lines.pid", "copy.pid"] {
            std::fs::remove_file(fixture.path().join(file)).unwrap();
        }
        session.context.cancelled.store(false, Ordering::Relaxed);
    }
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\nonce\r\nonce\r\n"
    );
}

#[test]
fn early_cmdlet_stop_preserves_native_prefix_completion_semantics() {
    let (fixture, context, executable) = pipeline_fixture();
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for code in [0, 7] {
        for (consumer, tail) in [
            ("copy", "Select-Object -First 1; $?; $LASTEXITCODE"),
            (
                "copy",
                "ForEach-Object { $LASTEXITCODE }; $?; $LASTEXITCODE",
            ),
        ] {
            let source = format!(
                "{} | {} | {tail}",
                native(&executable, &format!("delayed-lines {code}")),
                native(&executable, consumer)
            );
            let expected = Command::new(&oracle)
                .current_dir(fixture.path())
                .envs(&context.environment)
                .args(["-nop", "-noni", "-c", &source])
                .output()
                .unwrap();
            assert!(
                fixture.path().join("prefix-completed").exists(),
                "reference did not complete its native prefix: {expected:?}"
            );
            std::fs::remove_file(fixture.path().join("prefix-completed")).unwrap();
            let mut session = Session::new(context.clone());
            let mut output = CapturedOutput::default();
            session.execute(&source, &mut output).unwrap();
            assert_eq!(output.stdout, expected.stdout);
            assert_eq!(output.stderr, expected.stderr);
            assert!(fixture.path().join("prefix-completed").exists());
            std::fs::remove_file(fixture.path().join("prefix-completed")).unwrap();
        }
    }
    let source = format!(
        "{} | {} | Select-Object -First 1; $?; $LASTEXITCODE",
        native(&executable, "delayed-lines 7"),
        native(&executable, "wait-lines")
    );
    let mut session = Session::new(context);
    let mut output = CapturedOutput::default();
    session.execute(&source, &mut output).unwrap();
    assert_eq!(output.stdout, b"first\r\nFalse\r\n7\r\n");
    assert_eq!(output.stderr, b"prefix problem\n");
}

#[test]
fn native_text_boundary_handles_boms_invalid_utf8_and_stderr_without_mixing_data() {
    let (fixture, context, executable) = pipeline_fixture();
    let oracle = native_pwsh::process::resolve_fallback(
        &context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    let source = format!(
        "{} | ForEach-Object {{ $_ }}; $?; $LASTEXITCODE",
        native(&executable, "emit")
    );
    let text = "one\r\n雪-🦀\nlast";
    let mut utf16 = vec![0xff, 0xfe];
    for unit in text.encode_utf16() {
        utf16.extend(unit.to_le_bytes());
    }
    let mut utf32 = vec![0, 0, 0xfe, 0xff];
    for ch in text.chars() {
        utf32.extend((ch as u32).to_be_bytes());
    }
    for bytes in [
        text.as_bytes().to_vec(),
        [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat(),
        utf16,
        utf32,
        vec![0xff, b'a', b'\n', 0xf0, 0x9f],
    ] {
        std::fs::write(fixture.path().join("emit-bytes"), bytes).unwrap();
        std::fs::write(fixture.path().join("error-bytes"), b"problem\nsecond\r").unwrap();
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-nop", "-noni", "-c", &source])
            .output()
            .unwrap();
        let actual = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .current_dir(fixture.path())
            .envs(&context.environment)
            .args(["-mode", "native-only", "-nop", "-noni", "-c", &source])
            .output()
            .unwrap();
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(actual.stderr, expected.stderr);
    }
}

#[test]
fn first_stops_native_producer_without_overwriting_last_exit_or_replaying_effects() {
    let (fixture, context, executable) = pipeline_fixture();
    let mut session = Session::new(context);
    session
        .execute("cmd.exe /d /c exit 13", &mut CapturedOutput::default())
        .unwrap();
    for mode in ["wait-lines", "wait-partial"] {
        let source = format!(
            "'once' >> 'trace.txt'; {} | Select-Object -First 1; $LASTEXITCODE",
            native(&executable, mode)
        );
        let mut output = CapturedOutput::default();
        let completion = session.execute(&source, &mut output).unwrap();
        assert_eq!(completion.completion.exit_code, 0);
        assert_eq!(output.stdout, b"first\r\n13\r\n");
        assert!(output.stderr.is_empty());
        let pid: u32 = std::fs::read_to_string(fixture.path().join(format!("{mode}.pid")))
            .unwrap()
            .parse()
            .unwrap();
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, id: u32) -> *mut std::ffi::c_void;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            fn WaitForSingleObject(handle: *mut std::ffi::c_void, timeout: u32) -> u32;
        }
        // SAFETY: only query the exact PID written by this test-owned producer.
        let process = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        if !process.is_null() {
            // SAFETY: observe only the test-owned producer's signaled process handle.
            let signaled = unsafe { WaitForSingleObject(process, 5000) };
            unsafe { CloseHandle(process) };
            assert_eq!(signaled, 0, "early-stopped native process still running");
        }
    }
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\nonce\r\n"
    );
}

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
        "& {\n'hello'\n} | more.com",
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
            struct CancelOnExit<'a>(&'a std::sync::atomic::AtomicBool);
            impl Drop for CancelOnExit<'_> {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // A failing readiness/PID assertion must fail the test, not strand
            // its writer forever inside a full pipe.
            let _cancel_on_exit = CancelOnExit(&cancelled);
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
