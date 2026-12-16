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
