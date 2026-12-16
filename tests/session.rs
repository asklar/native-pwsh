// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod support;

use native_pwsh::{CapturedOutput, Context, EngineError, Output, Session, SessionError, Stream};
use std::process::Command;
use support::FreshWorkingDirectory;

fn session(fixture: &FreshWorkingDirectory) -> Session {
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    context.set_env("NO_COLOR", Some("1".into()));
    context.set_env("TERM", Some("dumb".into()));
    context.rendering.ansi = false;
    for name in ["TEMP", "TMP", "TMPDIR"] {
        context.set_env(name, Some(fixture.path().into()));
    }
    context.set_env(
        "PSModuleAnalysisCachePath",
        Some(fixture.path().join("NUL").into()),
    );
    Session::new(context)
}

fn submit(session: &mut Session, source: &str) -> String {
    let mut output = CapturedOutput::default();
    let completion = session
        .execute(source, &mut output)
        .unwrap_or_else(|error| panic!("{source}: {error}"));
    assert!(!completion.exited, "{source}");
    assert_eq!(completion.completion.exit_code, 0, "{source}");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn variables_functions_json_and_cwd_survive_submissions_and_match_pwsh() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    std::fs::create_dir(fixture.path().join("work")).unwrap();
    let mut session = session(&fixture);
    let sources = [
        "$x = 40",
        "function add { param($value=0) $value + $x }",
        "add 2",
        "$x = 50",
        "add 2",
        "$config = '{\"name\":\"native\",\"count\":3}' | ConvertFrom-Json",
        "$config.name; $config.count",
        "$items = 3,1,2",
        "$items | Sort-Object",
        "$env:NATIVE_PWSH_SESSION_VALUE = 'retained'",
        "$env:NATIVE_PWSH_SESSION_VALUE",
        "Set-Location 'work'",
        "Get-Location | Select-Object -ExpandProperty Path",
        "function add { param($value=0) $value + 1 }",
        "add 2",
    ];
    let mut actual = String::new();
    for source in sources {
        actual.push_str(&submit(&mut session, source));
    }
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
        .env_remove("NATIVE_PWSH_SESSION_VALUE")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &sources.join("; "),
        ])
        .output()
        .unwrap();
    assert_eq!(expected.status.code(), Some(0), "{expected:?}");
    assert!(expected.stderr.is_empty(), "{expected:?}");
    assert_eq!(actual.as_bytes(), expected.stdout);
}

#[test]
fn unsupported_submission_cannot_mutate_state_define_functions_or_touch_files() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = session(&fixture);
    submit(&mut session, "$x = 7");
    submit(&mut session, "function identity { $x }");
    for source in [
        "$x=99; 'bad' > 'touched.txt'; [Unsupported.Type]::Call()",
        "function identity { 99 }; [Unsupported.Type]::Call()",
        "$env:NATIVE_PWSH_SESSION_BAD='changed'; 'bad' > 'touched.txt'; if($false){Invoke-Expression '7'}",
        "'bad' > 'touched.txt' |; $x=99",
    ] {
        let before = session.context.environment.clone();
        let cwd = session.context.cwd.clone();
        let mut output = CapturedOutput::default();
        assert!(matches!(session.execute(source, &mut output), Err(SessionError::Unsupported(_))), "{source}");
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert!(!fixture.path().join("touched.txt").exists());
        assert_eq!(session.context.environment, before);
        assert_eq!(session.context.cwd, cwd);
        assert_eq!(submit(&mut session, "identity").trim(), "7");
    }
}

#[test]
fn dot_prefixed_directory_arguments_preserve_session_location_and_preflight() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    std::fs::create_dir(fixture.path().join(".github")).unwrap();
    std::fs::create_dir(fixture.path().join(".github").join(".config")).unwrap();
    let mut session = session(&fixture);
    for (source, relative) in [
        ("cd .github", ".github"),
        ("Set-Location -LiteralPath .config", ".github\\.config"),
        ("cd ..", ".github"),
        ("cd .", ".github"),
        ("cd ..", ""),
        ("cd .github\\.config", ".github\\.config"),
    ] {
        assert_eq!(submit(&mut session, source), "");
        assert_eq!(
            std::fs::canonicalize(&session.context.cwd).unwrap(),
            std::fs::canonicalize(fixture.path().join(relative)).unwrap(),
            "{source}"
        );
    }
    let before = session.context.cwd.clone();
    let mut output = CapturedOutput::default();
    assert!(matches!(
        session.execute("cd ..; [Unsupported.Type]::Call()", &mut output),
        Err(SessionError::Unsupported(_))
    ));
    assert_eq!(session.context.cwd, before);
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[test]
fn sessions_are_independent_and_status_matches_powershell_submission_boundaries() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut first = session(&fixture);
    let mut second = session(&fixture);
    submit(&mut first, "$x = 42");
    assert_eq!(submit(&mut second, "$x"), "");
    assert_eq!(submit(&mut first, "$x").trim(), "42");
    let mut output = CapturedOutput::default();
    first
        .execute("Write-Error 'expected'", &mut output)
        .unwrap();
    assert!(!output.stderr.is_empty());
    assert_eq!(submit(&mut first, "$?").trim(), "False");
    assert_eq!(submit(&mut first, "$?").trim(), "True");
    if cfg!(windows) {
        first
            .execute("cmd.exe /d /c exit 7", &mut CapturedOutput::default())
            .unwrap();
        assert_eq!(submit(&mut first, "$LASTEXITCODE").trim(), "7");
        assert_eq!(submit(&mut first, "$LASTEXITCODE").trim(), "7");
    }
}

#[test]
fn runtime_output_failure_preserves_completed_assignments_without_replay() {
    struct Broken;
    impl Output for Broken {
        fn write(&mut self, _: Stream, _: &[u8]) -> Result<(), EngineError> {
            Err(EngineError::new("test output failure"))
        }
    }
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = session(&fixture);
    assert!(matches!(
        session.execute("$x=9; 'output'; $x=10", &mut Broken),
        Err(SessionError::Execution(_))
    ));
    assert_eq!(submit(&mut session, "$?").trim(), "False");
    assert_eq!(submit(&mut session, "$x").trim(), "9");
    let exit = session
        .execute("exit 12", &mut CapturedOutput::default())
        .unwrap();
    assert!(exit.exited);
    assert_eq!(exit.completion.exit_code, 12);
}

#[test]
fn continuation_is_parse_only_and_does_not_accept_invalid_pipeline_separators() {
    for source in [
        "function add {\n",
        "'unfinished",
        "1 |\n",
        "$x =\n",
        "if ($true) {\n",
        "'before'; Write-Output `\r\n",
    ] {
        assert!(Session::needs_more_input(source), "{source}");
    }

    for source in [
        "'done'\n",
        "1 |; 2",
        "function add { 1 }\n",
        "[Unsupported.Type]::Call()",
        "# comment ending in `\r\n",
        "'literal ``'\r\n",
    ] {
        assert!(!Session::needs_more_input(source), "{source}");
    }
}

#[test]
fn cancelled_submission_keeps_values_and_can_be_followed_by_another_command() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = session(&fixture);
    submit(&mut session, "$x=42");
    session
        .context
        .cancelled
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(
        session.execute("$x=99", &mut CapturedOutput::default()),
        Err(SessionError::Execution(_))
    ));
    session
        .context
        .cancelled
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(submit(&mut session, "$x").trim(), "42");
}

#[test]
fn redirected_input_does_not_enter_the_native_prompt_or_execute_a_prefix() {
    use std::io::Write;
    use std::process::Stdio;
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .args(["-mode", "native-only", "-nop"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"'bad' > 'touched.txt'\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(65));
    assert!(output.stdout.is_empty());
    assert!(!fixture.path().join("touched.txt").exists());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .starts_with("Unsupported:"));
}

#[test]
fn clear_host_aliases_are_host_actions_with_preflight_and_persistent_state() {
    #[derive(Default)]
    struct Host {
        output: CapturedOutput,
        clears: usize,
    }
    impl Output for Host {
        fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            self.output.write(stream, bytes)
        }
        fn clear_host(&mut self) -> Result<(), EngineError> {
            self.clears += 1;
            Ok(())
        }
    }
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = session(&fixture);
    let mut host = Host::default();
    assert!(matches!(
        session.execute("'before'; cls", &mut host),
        Err(SessionError::Unsupported(_))
    ));
    assert_eq!(host.clears, 0);
    assert!(host.output.stdout.is_empty());
    session.context.clear_host = true;
    session
        .execute("$x=42; 'before'; cls; clear; Clear-Host; $x", &mut host)
        .unwrap();
    assert_eq!(host.clears, 3);
    assert_eq!(host.output.stdout, b"before\r\n42\r\n");
    assert!(host.output.stderr.is_empty());
    for source in [
        "'bad'; cls; [Unsupported.Type]::Call()",
        "'bad'; cls unexpected",
        "'bad'; 1 | cls",
    ] {
        let mut rejected = Host::default();
        assert!(
            matches!(
                session.execute(source, &mut rejected),
                Err(SessionError::Unsupported(_))
            ),
            "{source}"
        );
        assert_eq!(rejected.clears, 0);
        assert!(rejected.output.stdout.is_empty() && rejected.output.stderr.is_empty());
    }
    assert_eq!(submit(&mut session, "$x").trim(), "42");
}

#[test]
fn clear_host_failure_is_not_replayed_and_does_not_execute_following_statements() {
    struct BrokenHost;
    impl Output for BrokenHost {
        fn write(&mut self, _: Stream, _: &[u8]) -> Result<(), EngineError> {
            Ok(())
        }
        fn clear_host(&mut self) -> Result<(), EngineError> {
            Err(EngineError::new("owned test host failed"))
        }
    }
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = session(&fixture);
    session.context.clear_host = true;
    assert!(matches!(
        session.execute("$x=7; cls; $x=8", &mut BrokenHost),
        Err(SessionError::Execution(_))
    ));
    assert_eq!(submit(&mut session, "$x").trim(), "7");
}

#[test]
fn large_retained_values_and_per_submission_limits_do_not_poison_the_session() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let text = "x".repeat(20_000);
    std::fs::write(fixture.path().join("value.txt"), &text).unwrap();
    let mut session = session(&fixture);
    submit(
        &mut session,
        "$text = Get-Content -LiteralPath 'value.txt' -Raw",
    );
    assert_eq!(submit(&mut session, "$text").trim_end(), text);
    submit(&mut session, "$text=$null; $x=1");
    session.context.limits.max_steps = 100;
    assert!(matches!(
        session.execute("while($true) { $x += 1 }", &mut CapturedOutput::default()),
        Err(SessionError::Execution(_))
    ));
    session.context.limits.max_steps = 1_000_000;
    assert!(submit(&mut session, "$x").trim().parse::<i32>().unwrap() > 1);
    assert_eq!(submit(&mut session, "42").trim(), "42");
}

#[cfg(windows)]
fn listing_fixture() -> FreshWorkingDirectory {
    let fixture = FreshWorkingDirectory::new().unwrap();
    for directory in 0..16 {
        let path = fixture.path().join(format!("directory-{directory:02}"));
        std::fs::create_dir(&path).unwrap();
        for file in 0..4 {
            std::fs::write(path.join(format!("file-{file}.txt")), b"x").unwrap();
        }
    }
    fixture
}

#[cfg(windows)]
#[test]
fn recursive_display_streams_below_collection_budget_and_matches_pwsh_bytes() {
    let fixture = listing_fixture();
    let mut session = session(&fixture);
    let oracle = native_pwsh::process::resolve_fallback(
        &session.context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        "dir -recurse",
        "dir -recurse -Name",
        "dir -recurse -File",
        "dir -Depth 0 -Directory",
        "dir -recurse -Filter *.txt",
        "dir -LiteralPath . -recurse -Force",
    ] {
        session.context.limits.max_output_bytes = 16 * 1024 * 1024;
        let buffered = submit(
            &mut session,
            &format!("{source} | Where-Object {{ $true }}"),
        );
        session.context.limits.max_output_bytes = 64 * 1024;
        let streamed = submit(&mut session, source);
        assert_eq!(streamed, buffered, "{source}");
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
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
        assert_eq!(expected.status.code(), Some(0), "{expected:?}");
        assert!(expected.stderr.is_empty(), "{expected:?}");
        assert_eq!(streamed.as_bytes(), expected.stdout, "{source}");
    }
    for source in [
        "$items = @(dir -recurse)",
        "dir -recurse | Sort-Object Name",
        "dir -recurse > listing.txt",
        "dir -recurse -Path .\\*",
    ] {
        let mut output = CapturedOutput::default();
        let error = session.execute(source, &mut output).unwrap_err();
        assert!(
            matches!(error, SessionError::Unsupported(_)),
            "{source}: {error}"
        );
        assert!(
            error.to_string().contains("retained-byte"),
            "{source}: {error}"
        );
        assert!(
            output.stdout.is_empty() && output.stderr.is_empty(),
            "{source}"
        );
        assert!(!fixture.path().join("listing.txt").exists());
    }
}

#[cfg(windows)]
#[test]
fn recursive_display_preflights_later_unsupported_constructs_before_any_effect() {
    let fixture = listing_fixture();
    let mut session = session(&fixture);
    session.context.limits.max_output_bytes = 64 * 1024;
    submit(&mut session, "$x=7");
    let mut output = CapturedOutput::default();
    let error = session
        .execute(
            "$x=9; dir -recurse; 'bad' > touched.txt; [Unsupported.Type]::Call()",
            &mut output,
        )
        .unwrap_err();
    assert!(matches!(error, SessionError::Unsupported(_)), "{error}");
    assert!(!error.to_string().contains("retained-byte"), "{error}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(!fixture.path().join("touched.txt").exists());
    assert_eq!(submit(&mut session, "$x").trim(), "7");
}

#[cfg(windows)]
#[test]
fn recursive_display_stops_on_sink_failure_or_cancellation_without_replay() {
    struct Interrupt {
        writes: usize,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    }
    impl Output for Interrupt {
        fn write(&mut self, _: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if bytes.is_empty() {
                return Ok(());
            }
            self.writes += 1;
            if let Some(cancel) = &self.cancel {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            } else {
                Err(EngineError::new("owned listing sink failure"))
            }
        }
    }
    let fixture = listing_fixture();
    let mut session = session(&fixture);
    session.context.shell_filesystem_streaming = true;
    session.context.limits.max_output_bytes = 64 * 1024;
    for cancel in [false, true] {
        let mut output = Interrupt {
            writes: 0,
            cancel: cancel.then(|| session.context.cancelled.clone()),
        };
        let error = session
            .execute("$x=7; dir -recurse; $x=8", &mut output)
            .unwrap_err();
        assert!(matches!(error, SessionError::Execution(_)), "{error}");
        assert_eq!(
            output.writes, 1,
            "must stop pulling at the first failed/cancelled write"
        );
        session
            .context
            .cancelled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(submit(&mut session, "$?").trim(), "False");
        assert_eq!(submit(&mut session, "$x").trim(), "7");
    }
}

#[cfg(windows)]
#[test]
fn recursive_display_reports_runtime_directory_changes_after_preflight() {
    struct RemoveChild {
        child: Option<std::path::PathBuf>,
        output: CapturedOutput,
    }
    impl Output for RemoveChild {
        fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if !bytes.is_empty() {
                if let Some(child) = self.child.take() {
                    std::fs::remove_dir_all(child)?;
                }
            }
            self.output.write(stream, bytes)
        }
    }
    let fixture = listing_fixture();
    let mut session = session(&fixture);
    session.context.shell_filesystem_streaming = true;
    session.context.limits.max_output_bytes = 64 * 1024;
    let plan = native_pwsh::plan("dir -recurse", &session.context).unwrap();
    let moved = fixture.path().with_extension("moved");
    std::fs::rename(fixture.path(), &moved).unwrap();
    let mut output = CapturedOutput::default();
    let result = native_pwsh::execute(plan, &mut session.context, &mut output);
    std::fs::rename(&moved, fixture.path()).unwrap();
    assert_eq!(result.unwrap().exit_code, 1);
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.starts_with("Get-ChildItem:"), "{error}");
    assert_eq!(error.matches("Get-ChildItem:").count(), 1);

    let mut during_output = RemoveChild {
        child: Some(fixture.path().join("directory-00")),
        output: CapturedOutput::default(),
    };
    let completion = session.execute("dir -recurse", &mut during_output).unwrap();
    assert_eq!(completion.completion.exit_code, 1);
    let stdout = String::from_utf8(during_output.output.stdout).unwrap();
    let stderr = String::from_utf8(during_output.output.stderr).unwrap();
    assert_eq!(stdout.matches("file-0.txt").count(), 15);
    assert_eq!(stderr.matches("Get-ChildItem:").count(), 1);
}

#[cfg(windows)]
#[test]
fn recursive_display_keeps_the_total_output_quota_despite_releasing_objects() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    for parent in 0..8 {
        for directory in 0..8 {
            let path = fixture
                .path()
                .join(format!("parent-{parent}"))
                .join(format!("directory-{directory}"));
            std::fs::create_dir_all(&path).unwrap();
            for file in 0..32 {
                std::fs::write(path.join(format!("ordinary-file-{file:02}.txt")), b"").unwrap();
            }
        }
    }
    let mut session = session(&fixture);
    session.context.limits.max_output_bytes = 128 * 1024;
    native_pwsh::plan("dir -recurse", &session.context).unwrap();
    let mut output = CapturedOutput::default();
    let error = session
        .execute("$x=7; dir -recurse; $x=8", &mut output)
        .unwrap_err();
    assert!(matches!(error, SessionError::Execution(_)), "{error}");
    assert!(error.to_string().contains("byte limit"), "{error}");
    assert!(!output.stdout.is_empty());
    assert!(output.stdout.len() + output.stderr.len() <= session.context.limits.max_output_bytes);
    assert_eq!(submit(&mut session, "$x").trim(), "7");
}

#[cfg(windows)]
#[test]
fn recursive_object_pipeline_streams_the_reported_length_predicate_and_preserves_types() {
    let fixture = listing_fixture();
    for directory in 0..16 {
        std::fs::write(
            fixture
                .path()
                .join(format!("directory-{directory:02}"))
                .join("file-0.txt"),
            vec![b'x'; 4001],
        )
        .unwrap();
    }
    let mut session = session(&fixture);
    session.context.limits.max_output_bytes = 64 * 1024;
    let oracle = native_pwsh::process::resolve_fallback(
        &session.context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        "gci -recurse | where-object -Property Length -gt 3000",
        "gci -recurse | where-object -Property Length -gt 3000 | Select-Object -ExpandProperty FullName",
        "gci -recurse | Where-Object { $_.Length -gt 3000 } | ForEach-Object { $_.Length }",
        "gci -recurse | Where-Object { $_.Length -gt 3000 } | Select-Object Name,Length",
        "gci -recurse | Where-Object -Property Length -gt 3000 | ForEach-Object { $_.Name } | Select-Object -First 2",
        "gci -recurse | Where-Object Name -eq file-0.txt | Select-Object -First 2",
        "gci -recurse -Name | Where-Object { $true } | Select-Object -First 4",
    ] {
        let actual = submit(&mut session, source);
        assert!(!actual.is_empty(), "{source}");
        let expected = Command::new(&oracle)
            .current_dir(fixture.path()).envs(&session.context.environment)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", source])
            .output().unwrap();
        assert_eq!(expected.status.code(), Some(0), "{expected:?}");
        assert!(expected.stderr.is_empty(), "{expected:?}");
        assert_eq!(actual.as_bytes(), expected.stdout, "{source}");
    }
    for source in [
        "$all = @(gci -recurse | where-object -Property Length -gt 3000)",
        "gci -recurse | Sort-Object Name",
    ] {
        let mut output = CapturedOutput::default();
        let error = session.execute(source, &mut output).unwrap_err();
        assert!(matches!(error, SessionError::Unsupported(_)), "{error}");
        assert!(error.to_string().contains("retained-byte"), "{error}");
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
}

#[cfg(windows)]
#[test]
fn recursive_object_pipeline_observes_runtime_changes_and_positive_first_stops_pulls() {
    struct RemoveLater {
        later: Option<std::path::PathBuf>,
        fail: bool,
        output: CapturedOutput,
    }
    impl Output for RemoveLater {
        fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if stream == Stream::Output && !bytes.is_empty() {
                if let Some(path) = self.later.take() {
                    std::fs::remove_dir_all(path)?;
                    if self.fail {
                        return Err(EngineError::new("owned pipeline sink failure"));
                    }
                }
            }
            self.output.write(stream, bytes)
        }
    }
    for first in ["", " | Select-Object -First 1", " | Select-Object -First 0"] {
        let fixture = listing_fixture();
        let mut session = session(&fixture);
        session.context.limits.max_output_bytes = 64 * 1024;
        // Emit the first directory before runtime traversal reaches its children.
        // The last directory then disappears after preflight but before its pull.
        let mut output = RemoveLater {
            later: Some(fixture.path().join("directory-15")),
            fail: false,
            output: CapturedOutput::default(),
        };
        let source = if first.ends_with("0") {
            // First 0 emits nothing but must still execute the upstream callback.
            "gci -recurse | Where-Object { $true } | Select-Object -First 0"
        } else {
            &format!("gci -recurse | Where-Object {{ $true }}{first}")
        };
        if first.ends_with("0") {
            // A missing root after planning proves First 0 does not skip the
            // producer just because the consumer will emit no values.
            let plan = native_pwsh::plan(source, &session.context).unwrap();
            let moved = fixture.path().with_extension("drain");
            std::fs::rename(fixture.path(), &moved).unwrap();
            let result = native_pwsh::execute(plan, &mut session.context, &mut output);
            std::fs::rename(moved, fixture.path()).unwrap();
            assert_eq!(result.unwrap().exit_code, 1);
            assert!(!output.output.stderr.is_empty());
        } else {
            let completion = session.execute(source, &mut output).unwrap();
            assert!(
                output.later.is_none(),
                "sink must run while the source is active"
            );
            let expected = if first.is_empty() { 1 } else { 0 };
            assert_eq!(completion.completion.exit_code, expected, "{first}");
            let errors = String::from_utf8(output.output.stderr).unwrap();
            assert_eq!(
                errors.matches("Get-ChildItem:").count(),
                expected as usize,
                "{first}"
            );
        }
    }
    let fixture = listing_fixture();
    let mut session = session(&fixture);
    session.context.limits.max_output_bytes = 64 * 1024;
    let later = fixture.path().join("directory-15");
    let mut output = RemoveLater {
        later: Some(later.clone()),
        fail: true,
        output: CapturedOutput::default(),
    };
    let error = session
        .execute(
            "$x=7; gci -recurse | Where-Object { $true }; $x=8",
            &mut output,
        )
        .unwrap_err();
    assert!(matches!(error, SessionError::Execution(_)), "{error}");
    assert!(
        error.to_string().contains("owned pipeline sink failure"),
        "{error}"
    );
    assert!(!later.exists());
    assert!(
        output.output.stderr.is_empty(),
        "failed sink must stop later directory pulls"
    );
    assert_eq!(submit(&mut session, "$x").trim(), "7");
}

#[cfg(windows)]
#[test]
fn recursive_object_pipeline_preflight_cancellation_and_callback_retention_remain_bounded() {
    let fixture = listing_fixture();
    let mut session = session(&fixture);
    session.context.shell_filesystem_streaming = true;
    session.context.limits.max_output_bytes = 64 * 1024;
    submit(&mut session, "$x=7");
    let mut output = CapturedOutput::default();
    let error = session.execute(
        "$x=9; gci -recurse | Where-Object -Property Length -gt 3000; [Unsupported.Type]::Call()",
        &mut output,
    ).unwrap_err();
    assert!(matches!(error, SessionError::Unsupported(_)), "{error}");
    assert!(!error.to_string().contains("retained-byte"), "{error}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(submit(&mut session, "$x").trim(), "7");

    struct Cancel(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Output for Cancel {
        fn write(&mut self, _: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if !bytes.is_empty() {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        }
    }
    let mut cancelled = Cancel(session.context.cancelled.clone());
    let error = session.execute(
        "$x=7; gci -recurse | Where-Object { $true } | Select-Object -ExpandProperty Name; $x=8",
        &mut cancelled,
    ).unwrap_err();
    assert!(matches!(error, SessionError::Execution(_)), "{error}");
    session
        .context
        .cancelled
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(submit(&mut session, "$x").trim(), "7");

    // Streaming does not widen callback eligibility or make retained state an
    // unaccounted escape from the existing capture/iteration proof boundary.
    let error = session
        .execute(
            "$last=$null; gci -recurse | ForEach-Object { $last=$_ }",
            &mut output,
        )
        .unwrap_err();
    assert!(matches!(error, SessionError::Unsupported(_)), "{error}");
    assert!(error.to_string().contains("mutate bindings"), "{error}");
}

#[test]
fn filesystem_producer_gate_preserves_environment_provider_streaming_tail_dispatch() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let mut session = session(&fixture);
    session.context.set_env(
        "NATIVE_PWSH_PIPELINE_PROVIDER",
        Some("environment-value".into()),
    );
    assert_eq!(
        submit(
            &mut session,
            "gci env:/ | Where-Object -Property Name -eq NATIVE_PWSH_PIPELINE_PROVIDER | Select-Object -ExpandProperty Value",
        ).trim(),
        "environment-value"
    );
}

#[cfg(windows)]
#[test]
fn shell_streaming_selects_all_8192_files_without_cumulative_value_exhaustion() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    for directory in 0..128 {
        let path = fixture.path().join(format!("d{directory:03}"));
        std::fs::create_dir(&path).unwrap();
        for file in 0..64 {
            std::fs::write(path.join(format!("f{file:02}.txt")), vec![b'x'; 4096]).unwrap();
        }
    }
    let output = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .args([
            "-mode",
            "native-only",
            "-nop",
            "-noni",
            "-c",
            "gci -recurse | where-object -Property Length -gt 3000",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.matches(".txt").count(), 8192);
}

#[cfg(windows)]
#[test]
fn shell_streaming_scopes_count_work_and_output_exemptions_to_filesystem_display() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    for parent in 0..8 {
        for directory in 0..8 {
            let path = fixture
                .path()
                .join(format!("parent-{parent}"))
                .join(format!("directory-{directory}"));
            std::fs::create_dir_all(&path).unwrap();
            for file in 0..32 {
                std::fs::write(path.join(format!("file-{file:02}.txt")), b"x").unwrap();
            }
        }
    }
    let mut session = session(&fixture);
    assert!(
        !session.context.shell_filesystem_streaming,
        "embedding defaults stay bounded"
    );
    session.context.limits.max_values = 128;
    session.context.limits.max_steps = 512;
    session.context.limits.max_output_bytes = 128 * 1024;
    let source = "gci -recurse | Where-Object -Property Length -gt 0";
    let error = session
        .execute(source, &mut CapturedOutput::default())
        .unwrap_err();
    assert!(matches!(error, SessionError::Unsupported(_)), "{error}");
    session.context.shell_filesystem_streaming = true;
    let stdout = submit(&mut session, source);
    assert_eq!(stdout.matches(".txt").count(), 2048);
    assert!(stdout.len() > session.context.limits.max_output_bytes);
    for source in [
        "$all=@(gci -recurse)",
        "gci -recurse | Sort-Object Name",
        "while($true) { 1 }",
        "gci -recurse | ForEach-Object { while($true) { 1 } }",
    ] {
        assert!(
            session
                .execute(source, &mut CapturedOutput::default())
                .is_err(),
            "{source}"
        );
    }
    let mut output = CapturedOutput::default();
    let error = session
        .execute(
            "$x=7; gci -recurse | Where-Object -Property Length -gt 0; while($true) { 1 }",
            &mut output,
        )
        .unwrap_err();
    assert!(matches!(error, SessionError::Execution(_)), "{error}");
    assert_eq!(submit(&mut session, "$x").trim(), "7");
}

#[cfg(windows)]
#[test]
fn shell_streaming_preserves_individual_entry_and_syntax_limits() {
    let fixture = listing_fixture();
    let mut session = session(&fixture);
    session.context.shell_filesystem_streaming = true;
    session.context.limits.max_output_bytes = 4096;
    assert!(session
        .execute("gci -recurse", &mut CapturedOutput::default())
        .unwrap_err()
        .to_string()
        .contains("byte budget"));
    session.context.limits.max_output_bytes = 64 * 1024;
    session.context.limits.max_depth = 0;
    assert!(session
        .execute("gci -recurse", &mut CapturedOutput::default())
        .unwrap_err()
        .to_string()
        .contains("depth"));
}

#[cfg(windows)]
#[test]
fn shell_external_sort_matches_in_memory_and_pinned_oracle_bytes_and_cleans_runs() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let temporary = FreshWorkingDirectory::new().unwrap();
    for directory in ["z-dir", "a_dir", "a-dir", "資料"] {
        let path = fixture.path().join(directory);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("leaf.txt"), b"x").unwrap();
    }
    for index in 0..96 {
        let prefix = ["a_b", "a-b", "é", "Ｅ", "雪", "alpha"][index % 6];
        std::fs::write(
            fixture.path().join(format!("{prefix}-{index:03}.txt")),
            b"payload",
        )
        .unwrap();
    }
    let mut session = session(&fixture);
    session.context.shell_filesystem_streaming = true;
    for name in ["TMP", "TEMP", "TMPDIR"] {
        session.context.set_env(name, Some(temporary.path().into()));
    }
    let oracle = native_pwsh::process::resolve_fallback(
        &session.context,
        std::env::var_os("PWSH_TEST_ORACLE")
            .as_deref()
            .map(std::path::Path::new),
    )
    .unwrap();
    for source in [
        "gci -recurse",
        "gci -recurse -Name",
        "gci -recurse | Where-Object -Property Length -gt 0",
        "gci -recurse -File -Filter *.txt",
        "gci -Depth 0 -Name",
    ] {
        session.context.limits.max_output_bytes = 16 * 1024 * 1024;
        let memory = submit(&mut session, source);
        session.context.limits.max_output_bytes = 64 * 1024;
        let spilled = submit(&mut session, source);
        assert_eq!(spilled, memory, "{source}");
        assert_eq!(
            std::fs::read_dir(temporary.path()).unwrap().count(),
            0,
            "preflight/runtime cleanup: {source}"
        );
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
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
        assert_eq!(expected.status.code(), Some(0), "{expected:?}");
        assert!(expected.stderr.is_empty(), "{expected:?}");
        assert_eq!(spilled.as_bytes(), expected.stdout, "{source}");
    }
}

#[cfg(windows)]
#[test]
fn shell_spill_cleans_after_early_stop_sink_failure_cancel_and_later_unsupported() {
    struct Interrupt {
        temporary: std::path::PathBuf,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        saw_spill: bool,
    }
    impl Output for Interrupt {
        fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
            if stream == Stream::Output && !bytes.is_empty() {
                self.saw_spill |= std::fs::read_dir(&self.temporary)?.next().is_some();
                if let Some(cancel) = &self.cancel {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                } else {
                    return Err(EngineError::new("owned forced-spill sink failure"));
                }
            }
            Ok(())
        }
    }
    let fixture = FreshWorkingDirectory::new().unwrap();
    let temporary = FreshWorkingDirectory::new().unwrap();
    for index in 0..80 {
        std::fs::write(fixture.path().join(format!("file-{index:03}.txt")), b"x").unwrap();
    }
    let mut session = session(&fixture);
    session.context.shell_filesystem_streaming = true;
    session.context.limits.max_output_bytes = 64 * 1024;
    session
        .context
        .set_env("TMP", Some(temporary.path().into()));
    for cancel in [false, true] {
        let mut output = Interrupt {
            temporary: temporary.path().into(),
            cancel: cancel.then(|| session.context.cancelled.clone()),
            saw_spill: false,
        };
        let error = session.execute("$x=7; gci; $x=8", &mut output).unwrap_err();
        assert!(matches!(error, SessionError::Execution(_)), "{error}");
        assert!(
            output.saw_spill,
            "small configured budget must use disk-backed output"
        );
        session
            .context
            .cancelled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
        assert_eq!(submit(&mut session, "$x").trim(), "7");
    }
    assert!(!submit(&mut session, "gci | Select-Object -First 1").is_empty());
    assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
    let mut output = CapturedOutput::default();
    let error = session
        .execute("$x=9; gci; [Unsupported.Type]::Call()", &mut output)
        .unwrap_err();
    assert!(matches!(error, SessionError::Unsupported(_)), "{error}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
    assert_eq!(submit(&mut session, "$x").trim(), "7");

    let invalid = temporary.path().join("not-a-directory");
    std::fs::write(&invalid, b"sentinel").unwrap();
    session
        .context
        .set_env("TMP", Some(invalid.into_os_string()));
    let error = session.execute("$x=9; gci", &mut output).unwrap_err();
    assert!(
        error.to_string().contains("filesystem listing spill:"),
        "{error}"
    );
    assert_eq!(submit(&mut session, "$x").trim(), "7");
    assert_eq!(
        std::fs::read(temporary.path().join("not-a-directory")).unwrap(),
        b"sentinel"
    );
}

#[cfg(windows)]
#[test]
fn shell_filesystem_depth_is_independent_of_syntax_and_embedding_depth() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let temporary = FreshWorkingDirectory::new().unwrap();
    let mut path = fixture.path().to_path_buf();
    for _ in 0..80 {
        path.push("d");
        std::fs::create_dir(&path).unwrap();
    }
    std::fs::write(path.join("leaf.txt"), b"x").unwrap();
    let mut session = session(&fixture);
    session
        .context
        .set_env("TMP", Some(temporary.path().into()));
    let source = "gci -recurse -File -Name";
    let error = session
        .execute(source, &mut CapturedOutput::default())
        .unwrap_err();
    assert!(error.to_string().contains("depth"), "{error}");
    session.context.shell_filesystem_streaming = true;
    let actual = submit(&mut session, source);
    assert_eq!(actual.matches("leaf.txt").count(), 1);
    assert_eq!(actual.trim().split('\\').count(), 81);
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
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            source,
        ])
        .output()
        .unwrap();
    assert_eq!(expected.status.code(), Some(0), "{expected:?}");
    assert_eq!(actual.as_bytes(), expected.stdout);
    assert!(expected.stderr.is_empty());
    assert_eq!(submit(&mut session, "gci -Depth 64 -File -Name"), "");
    let capture = session
        .execute("$all=@(gci -recurse)", &mut CapturedOutput::default())
        .unwrap_err();
    assert!(capture.to_string().contains("depth"), "{capture}");
    assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
}
