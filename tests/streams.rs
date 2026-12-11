// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod support;

use native_pwsh::{execute, plan, Context, EngineError, Limits, Output, RenderingProfile, Stream};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use support::FreshWorkingDirectory;

fn context(root: &Path) -> Context {
    Context {
        cwd: root.into(),
        environment: BTreeMap::new(),
        limits: Limits::default(),
        cancelled: Arc::new(AtomicBool::new(false)),
        rendering: RenderingProfile {
            supported: true,
            width: 80,
            ansi: false,
        },
    }
}

const EFFECTFUL: &str = "1,2,3 | ForEach-Object { 'seen' >> 'trace.txt'; $_ } | ForEach-Object { $_ }; 'unreachable' >> 'after.txt'";

struct FailOutput;

impl Output for FailOutput {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        if stream == Stream::Output && !bytes.is_empty() {
            Err(EngineError::new("injected downstream failure"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn downstream_failure_stops_before_next_callback_without_replay() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = context(fixture.path());
    let script = plan(EFFECTFUL, &context).unwrap();
    let error = execute(script, &mut context, &mut FailOutput).unwrap_err();
    assert_eq!(error.message, "injected downstream failure");
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        if cfg!(windows) {
            b"seen\r\n".as_slice()
        } else {
            b"seen\n".as_slice()
        }
    );
    assert!(!fixture.path().join("after.txt").exists());
    // Both callback and outer redirection handles must be closed on failure.
    std::fs::rename(
        fixture.path().join("trace.txt"),
        fixture.path().join("closed.txt"),
    )
    .unwrap();
}

#[test]
fn formatter_cleanup_never_reenters_a_failed_host_output() {
    struct FailOnce(usize);
    impl Output for FailOnce {
        fn write(&mut self, _: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if !bytes.is_empty() {
                self.0 += 1;
                return Err(EngineError::new("host disconnected"));
            }
            Ok(())
        }
    }
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = context(fixture.path());
    let script = plan("Get-Location | ForEach-Object { $_ }", &context).unwrap();
    let mut output = FailOnce(0);
    assert_eq!(
        execute(script, &mut context, &mut output)
            .unwrap_err()
            .message,
        "host disconnected"
    );
    assert_eq!(
        output.0, 1,
        "formatter cleanup must not retry a failed host"
    );
}

#[test]
fn redirection_open_failure_precedes_stream_callbacks_and_releases_opened_files() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = context(fixture.path());
    std::fs::create_dir(fixture.path().join("blocked")).unwrap();
    std::fs::write(fixture.path().join("opened.txt"), b"old bytes").unwrap();
    let script = plan(
        "1,2 | ForEach-Object { 'not-run' >> 'trace.txt'; $_ } > 'opened.txt' 2> 'blocked'",
        &context,
    )
    .unwrap();
    let error = execute(
        script,
        &mut context,
        &mut native_pwsh::CapturedOutput::default(),
    )
    .unwrap_err();
    assert!(error.message.contains("Redirection"));
    assert!(std::fs::read(fixture.path().join("opened.txt"))
        .unwrap()
        .is_empty());
    assert!(!fixture.path().join("trace.txt").exists());
    std::fs::rename(
        fixture.path().join("opened.txt"),
        fixture.path().join("closed.txt"),
    )
    .unwrap();
}

struct CancelOutput(Arc<AtomicBool>);

impl Output for CancelOutput {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        if stream == Stream::Output && !bytes.is_empty() {
            self.0.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[test]
fn cancellation_at_delivery_does_not_run_later_callbacks_or_statements() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = context(fixture.path());
    let script = plan(EFFECTFUL, &context).unwrap();
    let mut output = CancelOutput(context.cancelled.clone());
    let error = execute(script, &mut context, &mut output).unwrap_err();
    assert_eq!(error.message, "execution cancelled");
    assert_eq!(
        std::fs::read_to_string(fixture.path().join("trace.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(!fixture.path().join("after.txt").exists());
}

struct AcknowledgedOutput {
    delivered: mpsc::SyncSender<Vec<u8>>,
    release: mpsc::Receiver<()>,
}

impl Output for AcknowledgedOutput {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        if stream == Stream::Output && !bytes.is_empty() {
            self.delivered.send(bytes.to_vec()).unwrap();
            self.release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        Ok(())
    }
}

#[test]
fn slow_sink_applies_backpressure_before_next_input_callback() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = context(fixture.path());
    let script = plan(
        "1,2,3 | ForEach-Object { 'seen' >> 'trace.txt'; $_ } | ForEach-Object { $_ }",
        &context,
    )
    .unwrap();
    let (delivered, received) = mpsc::sync_channel(0);
    let (release, acknowledged) = mpsc::sync_channel(0);
    let trace = fixture.path().join("trace.txt");
    let observer = std::thread::spawn(move || {
        for expected in 1..=3 {
            let bytes = received.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                bytes,
                format!("{expected}{}", if cfg!(windows) { "\r\n" } else { "\n" }).as_bytes()
            );
            assert_eq!(
                std::fs::read_to_string(&trace).unwrap().lines().count(),
                expected
            );
            release.send(()).unwrap();
        }
    });
    let result = execute(
        script,
        &mut context,
        &mut AcknowledgedOutput {
            delivered,
            release: acknowledged,
        },
    );
    observer.join().unwrap();
    assert!(result.unwrap().success);
}

#[test]
fn positive_first_limits_intermediate_work_but_first_zero_drains() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let source = format!(
        "{} | ForEach-Object {{ $_ }} | Select-Object -First ",
        (1..=80)
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    for (count, succeeds) in [(1, true), (0, false)] {
        let mut context = context(fixture.path());
        let script = plan(&format!("{source}{count}"), &context).unwrap();
        context.limits.max_steps = 300;
        let result = execute(
            script,
            &mut context,
            &mut native_pwsh::CapturedOutput::default(),
        );
        assert_eq!(result.is_ok(), succeeds, "First {count}: {result:?}");
        if let Err(error) = result {
            assert!(error.message.contains("step limit"));
        }
    }
}

#[test]
fn whole_source_refusal_happens_before_any_stream_prefix_effect() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let context = context(fixture.path());
    assert!(plan(
        &format!("{EFFECTFUL}; unsupported-stream-command"),
        &context
    )
    .is_err());
    assert!(!fixture.path().join("trace.txt").exists());
    assert!(plan(
        "1,2 | ForEach-Object { $_; 'not-run' >> 'trace.txt' } | Select-Object -First 1",
        &context,
    )
    .is_err());
    assert!(!fixture.path().join("trace.txt").exists());
}

#[test]
fn content_first_reads_only_the_requested_prefix_under_a_small_budget() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let path = fixture.path().join("large.txt");
    let mut contents = b"\r\nfirst\r\n".to_vec();
    contents.resize(1024 * 1024, b'x');
    std::fs::write(&path, contents).unwrap();
    let mut context = context(fixture.path());
    let script = plan(
        "Get-Content 'large.txt' | Where-Object { $_ } | ForEach-Object { $_ } | Select-Object -First 1; $?",
        &context,
    )
    .unwrap();
    context.limits.max_output_bytes = 16 * 1024;
    let mut output = native_pwsh::CapturedOutput::default();
    assert!(execute(script, &mut context, &mut output).unwrap().success);
    assert_eq!(
        output.stdout,
        format!("first{0}True{0}", if cfg!(windows) { "\r\n" } else { "\n" }).as_bytes()
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn content_first_zero_still_drains_and_bounds_an_oversized_line_without_replay() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let path = fixture.path().join("large.txt");
    let mut contents = b"first\n".to_vec();
    contents.resize(128 * 1024, b'x');
    std::fs::write(&path, contents).unwrap();
    let mut context = context(fixture.path());
    let script = plan(
        "'once' >> 'trace.txt'; Get-Content 'large.txt' | Select-Object -First 0; 'not-run' >> 'after.txt'",
        &context,
    )
    .unwrap();
    context.limits.max_output_bytes = 16 * 1024;
    let mut output = native_pwsh::CapturedOutput::default();
    let error = execute(script, &mut context, &mut output).unwrap_err();
    assert!(error.message.contains("byte limit"), "{error}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(
        std::fs::read_to_string(fixture.path().join("trace.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(!fixture.path().join("after.txt").exists());
    assert_content_handle_closed(&path);
}

fn assert_content_handle_closed(path: &Path) {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    options
        .open(path)
        .expect("reader must close before returning from execute");
}

#[test]
fn content_source_stops_and_closes_on_downstream_failure_and_cancellation() {
    for cancel in [false, true] {
        let fixture = FreshWorkingDirectory::new().unwrap();
        let path = fixture.path().join("large.txt");
        let mut bytes = b"first\n".to_vec();
        bytes.resize(128 * 1024, b'x');
        std::fs::write(&path, bytes).unwrap();
        let later = fixture.path().join("later.txt");
        std::fs::write(&later, b"later\n").unwrap();
        let mut context = context(fixture.path());
        let script = plan(
            "'once' >> 'trace.txt'; Get-Content -LiteralPath 'large.txt','later.txt' | ForEach-Object { $_ }; 'not-run' >> 'after.txt'",
            &context,
        )
        .unwrap();
        context.limits.max_output_bytes = 16 * 1024;
        let error = if cancel {
            let mut output = CancelOutput(context.cancelled.clone());
            execute(script, &mut context, &mut output).unwrap_err()
        } else {
            execute(script, &mut context, &mut FailOutput).unwrap_err()
        };
        assert_eq!(
            error.message,
            if cancel {
                "execution cancelled"
            } else {
                "injected downstream failure"
            }
        );
        assert!(!fixture.path().join("after.txt").exists());
        assert_eq!(
            std::fs::read_to_string(fixture.path().join("trace.txt"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_content_handle_closed(&path);
        assert_content_handle_closed(&later);
    }
}

#[test]
fn content_stop_unwinds_all_readers_without_executing_later_statements() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    for path in ["first.txt", "later.txt"] {
        std::fs::write(fixture.path().join(path), b"first\nsecond\n").unwrap();
    }
    let mut context = context(fixture.path());
    let script = plan(
        "Get-Content -LiteralPath 'first.txt','later.txt' | ForEach-Object { $_; Write-Error 'stop' -ErrorAction Stop }; 'not-run' >> 'after.txt'",
        &context,
    )
    .unwrap();
    let mut output = native_pwsh::CapturedOutput::default();
    let completion = execute(script, &mut context, &mut output).unwrap();
    assert_eq!(completion.exit_code, 1);
    assert!(!completion.success);
    assert!(!fixture.path().join("after.txt").exists());
    assert_eq!(
        output.stdout,
        format!("first{}", if cfg!(windows) { "\r\n" } else { "\n" }).as_bytes()
    );
    for path in ["first.txt", "later.txt"] {
        assert_content_handle_closed(&fixture.path().join(path));
    }
}

#[test]
fn content_delivery_backpressure_defers_reading_the_next_bound_path() {
    struct InspectReads {
        next_path: std::path::PathBuf,
        delivered: usize,
    }
    impl Output for InspectReads {
        fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if stream == Stream::Output && !bytes.is_empty() {
                self.delivered += 1;
                let expected = match self.delivered {
                    1 => {
                        std::fs::write(&self.next_path, b"updated after first delivery\n").unwrap();
                        "first"
                    }
                    2 => "updated after first delivery",
                    _ => panic!("unexpected source delivery"),
                };
                assert_eq!(
                    bytes,
                    format!("{expected}{}", if cfg!(windows) { "\r\n" } else { "\n" }).as_bytes()
                );
            }
            if stream == Stream::Error {
                assert!(bytes.is_empty());
            }
            Ok(())
        }
    }
    let fixture = FreshWorkingDirectory::new().unwrap();
    std::fs::write(fixture.path().join("first.txt"), b"first\n").unwrap();
    std::fs::write(
        fixture.path().join("later.txt"),
        b"must not be read eagerly\n",
    )
    .unwrap();
    let mut context = context(fixture.path());
    let script = plan(
        "Get-Content -LiteralPath 'first.txt','later.txt' | ForEach-Object { $_ }",
        &context,
    )
    .unwrap();
    let mut output = InspectReads {
        next_path: fixture.path().join("later.txt"),
        delivered: 0,
    };
    assert!(execute(script, &mut context, &mut output).unwrap().success);
    assert_eq!(output.delivered, 2);
}

#[test]
fn content_open_failure_is_nonterminating_and_not_replayed() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut context = context(fixture.path());
    let script = plan(
        "'once' >> 'trace.txt'; Get-Content 'missing.txt' | ForEach-Object { 'not-run' >> 'callback.txt'; $_ }; $?; 'after'",
        &context,
    )
    .unwrap();
    let mut output = native_pwsh::CapturedOutput::default();
    assert!(execute(script, &mut context, &mut output).unwrap().success);
    assert_eq!(
        output.stdout,
        format!(
            "False{0}after{0}",
            if cfg!(windows) { "\r\n" } else { "\n" }
        )
        .as_bytes()
    );
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("Get-Content: "));
    assert!(!fixture.path().join("callback.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.path().join("trace.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}
