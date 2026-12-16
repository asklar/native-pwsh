// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]
mod support;

use native_pwsh::{CapturedOutput, Context, Session};
use std::process::{Command, Output};
use support::FreshWorkingDirectory;

fn native(fixture: &FreshWorkingDirectory, source: &str, explain: bool) -> (u32, Output) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_native-pwsh"));
    command
        .current_dir(fixture.path())
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .args([
            "--mode",
            "native-only",
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
        ]);
    if explain {
        command.arg("--explain");
    }
    let child = command
        .args(["-Command", source])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    (pid, child.wait_with_output().unwrap())
}

fn successful(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn provider_path(path: &std::path::Path) -> String {
    // TEMP can use an 8.3 alias; the provider reports the resolved long path.
    let path = path.canonicalize().unwrap();
    let path = path.to_str().unwrap();
    path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
}

#[test]
fn exact_startup_shapes_have_truthful_process_version_count_identity_and_location() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let listed = fixture.path().join("fixture [sample]'s");
    std::fs::create_dir(&listed).unwrap();
    for name in ["one.txt", "two.txt", "three.txt"] {
        std::fs::write(listed.join(name), b"fixture").unwrap();
    }
    std::fs::create_dir(listed.join("not-a-file")).unwrap();
    let path = listed.to_str().unwrap().replace('\'', "''");
    let mut identities = std::collections::BTreeSet::new();
    for (count, value) in [
        (0, "0".to_owned()),
        (
            3,
            format!("@(Get-ChildItem -LiteralPath '{path}' -File -ErrorAction Stop).Count"),
        ),
    ] {
        for console in [false, true] {
            let expression = if console {
                "[Console]::WriteLine(('TOKEN|{0}|{1}|{2}' -f $PID, $PSVersionTable.PSVersion, $count))"
            } else {
                "'TOKEN|{0}|{1}|{2}|{3}|{4}' -f $PID, $PSVersionTable.PSVersion, $count, [runspace]::DefaultRunspace.InstanceId, $ExecutionContext.SessionState.Path.CurrentLocation.ProviderPath"
            };
            let source =
                format!("$ErrorActionPreference='Stop'; & {{ $count = {value}; {expression} }}");
            let explained = native(&fixture, &source, true).1;
            assert!(explained.status.success(), "{source}: {explained:?}");
            let explanation: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
            assert_eq!(explanation["mode"], "native", "{explanation}");
            assert_eq!(
                explanation["package_version"],
                env!("CARGO_PKG_VERSION"),
                "{explanation}"
            );
            let (pid, output) = native(&fixture, &source, false);
            let text = successful(output);
            let fields: Vec<_> = text.trim_end_matches(['\r', '\n']).split('|').collect();
            assert_eq!(fields[0], "TOKEN");
            assert_eq!(fields[1], pid.to_string());
            assert_eq!(fields[2], env!("CARGO_PKG_VERSION"));
            assert_eq!(fields[3], count.to_string());
            if !console {
                assert_eq!(fields.len(), 6);
                assert!(uuid(fields[4]), "{text}");
                assert!(identities.insert(fields[4].to_owned()), "{text}");
                assert_eq!(fields[5], provider_path(fixture.path()));
            } else {
                assert_eq!(fields.len(), 4);
            }
        }
    }
}

#[test]
fn default_runspace_facade_is_process_local_stable_and_read_only() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let source = "[runspace]::DefaultRunspace.InstanceId; [runspace]::DefaultRunspace.InstanceId";
    let first = successful(native(&fixture, source, false).1);
    let ids: Vec<_> = first.lines().collect();
    assert_eq!(ids.len(), 2);
    assert!(uuid(ids[0]));
    assert_eq!(ids[0], ids[1]);
    let second = successful(native(&fixture, source, false).1);
    assert_ne!(ids[0], second.lines().next().unwrap());
    let mut first_session = Session::new(Context::from_snapshot(
        fixture.path().into(),
        std::env::vars_os().collect(),
    ));
    let mut second_session = Session::new(Context::from_snapshot(
        fixture.path().into(),
        std::env::vars_os().collect(),
    ));
    let mut a = CapturedOutput::default();
    let mut b = CapturedOutput::default();
    first_session.execute(source, &mut a).unwrap();
    second_session.execute(source, &mut b).unwrap();
    assert_eq!(a.stdout, b.stdout);
}

#[test]
fn current_location_is_a_snapshot_but_new_access_follows_native_location_changes() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    std::fs::create_dir(fixture.path().join("child")).unwrap();
    let source = "$location=$ExecutionContext.SessionState.Path.CurrentLocation; Set-Location -LiteralPath 'child'; $location.ProviderPath; $ExecutionContext.SessionState.Path.CurrentLocation.ProviderPath";
    let output = successful(native(&fixture, source, false).1);
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(
        lines,
        [
            provider_path(fixture.path()),
            provider_path(&fixture.path().join("child")),
        ]
    );
}

#[test]
fn bounded_format_and_console_string_overload_match_powershell() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").unwrap_or_else(|| "pwsh".into());
    for source in [
        "'a{1}|{0}|{1}' -f 42, 'text'",
        "'{{{0}}}|{{}}|{1}|{2}' -f 'x', $null, $true",
        "'{0}|{1}' -f (1 + 2), -4",
        "'{0}|{1}' -f @('x','y')",
        "[Console]::WriteLine(('x|{0}|{1}' -f 42, 'tail')); 'after'",
        "[System.Console]::WriteLine('literal')",
        "[Console]::WriteLine(('host|{0}' -f 1)) > 'console.txt'; Get-Content -LiteralPath 'console.txt'; 'after'",
        "cmd.exe /d /c echo -f -F",
        "$ErrorActionPreference='Stop'; & { 'before'; Write-Error 'failure'; 'after' }",
        "$ErrorActionPreference='Stop'; & { Write-Error 'failure' -ErrorAction Continue; 'after' }",
        "$ErrorActionPreference='Stop'; Get-Content -LiteralPath 'missing.txt'; 'after'",
    ] {
        let expected = Command::new(&oracle)
            .current_dir(fixture.path())
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                source,
            ])
            .output()
            .unwrap();
        let actual = native(&fixture, source, false).1;
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{source}: {actual:?}"
        );
        assert_eq!(actual.stdout, expected.stdout, "{source}");
        if expected.stderr.is_empty() {
            assert!(actual.stderr.is_empty(), "{source}: {actual:?}");
        } else {
            assert!(!actual.stderr.is_empty(), "{source}");
        }
    }
}

#[test]
fn unsupported_startup_extensions_reject_whole_invocation_before_effects() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    for tail in [
        "'{0:D4}' -f 7", "'{0,4}' -f 7", "'{1}' -f 7", "'{' -f 7",
        "'{0}' -f @{a=1}", "'{0}' -f 1.5",
        "'{0}' -f ,@('x','y')",
        "[Console]::WriteLine(1)", "[Console]::WriteLine('{0}',1)",
        "[runspace]::CreateRunspace()", "[runspace]::DefaultRunspace.Open()",
        "[runspace]::DefaultRunspace.InstanceId='bad'",
        "$PID=7", "$PSVersionTable=@{}", "$ExecutionContext=$null",
        "$PSVersionTable.PSEdition", "$ExecutionContext.SessionState.InvokeCommand",
        "$ErrorActionPreference='Ignore'",
        "foreach($ErrorActionPreference in @('Ignore')) { 'bad' }",
        "Get-ChildItem -LiteralPath '.' -File -ErrorAction Continue",
        "$texts=@($PSVersionTable.PSVersion,$PSVersionTable.PSVersion); [Console]::WriteLine($texts)",
        "$texts=@($PSVersionTable.PSVersion,$PSVersionTable.PSVersion); '{0}' -f $texts",
        "if($false){ [runspace]::CreateRunspace() }",
    ] {
        let source = format!("'prefix'; 'bad' > 'touched.txt'; {tail}");
        let output = native(&fixture, &source, false).1;
        assert_eq!(output.status.code(), Some(65), "{tail}: {output:?}");
        assert!(output.stdout.is_empty(), "{tail}");
        assert!(!fixture.path().join("touched.txt").exists(), "{tail}");
    }
}

#[test]
fn disappearing_listing_fixture_fails_after_native_start_without_replay() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let listed = fixture.path().join("listed");
    std::fs::create_dir(&listed).unwrap();
    let mut context = Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    for (preference, action) in [
        ("$ErrorActionPreference='Stop';", ""),
        ("", "-ErrorAction Stop"),
    ] {
        let source = format!("{preference} 'started'; & {{ $count = @(Get-ChildItem -LiteralPath '{}' -File {action}).Count; 'unexpected' }}; 'after'",
            listed.to_str().unwrap().replace('\'', "''"));
        let plan = native_pwsh::plan(&source, &context).unwrap();
        std::fs::remove_dir(&listed).unwrap();
        let mut output = CapturedOutput::default();
        let result = native_pwsh::execute(plan, &mut context, &mut output);
        let failure = result.unwrap_err();
        assert!(failure.message.contains("Get-ChildItem"), "{failure}");
        assert!(
            !failure.message.contains("exit inside an expression"),
            "{failure}"
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "started");
        std::fs::create_dir(&listed).unwrap();
    }
}
