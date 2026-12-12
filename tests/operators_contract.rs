// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

mod support;

use std::process::{Command, Output};

fn native(source: &str, mode: &str, fixture: &support::FreshWorkingDirectory) -> Output {
    Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .env("TEMP", fixture.path())
        .env("TMP", fixture.path())
        .arg("--fallback-pwsh")
        .arg(std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle"))
        .args(["--mode", mode, "-nop", "-noni", "-Command", source])
        .output()
        .unwrap()
}

#[test]
fn nested_dead_and_state_dependent_operators_reject_before_effects() {
    for tail in [
        "if ($false) { 'a' -match '(?=a)' }",
        "@('a') | Where-Object { if ($false) { $_ -match '(?i)a' }; $true }",
        "& { 'a' -is [decimal] }",
        "'a' -match 'b'; $Matches[0]",
        "$false -and ('a' -match 'a'); $Matches[0]",
        "foreach ($x in @()) { 'a' -match 'a' }; $Matches[0]",
        "& { 'a' -match 'a' }; $Matches[0]",
        "@('a') | Where-Object { $false } | Where-Object { $_ -match 'a' }; $Matches[0]",
        "'[' -match '.'; 'a' -match $Matches[0]",
        "$x='é'; $x -cmatch $($x='a'; '.')",
        "1 -is [decimal]",
        "'a' -match 'a'; $Matches.Keys",
        "'a' -match 'a'; $Matches",
        "'a' -match 'a' | Select-Object -First 1",
        "@('first','second') | ForEach-Object { if ($_ -eq 'second') { $Matches[0] }; return; 'a' -match 'a' }",
        "@() | Where-Object Name -Match '(?=a)'",
        "@() | Where-Object Name -Is [decimal]",
        "@() -match '(?=a)'",
        "Set-Content -LiteralPath 'new.txt' -Value $Matches[0] -NoNewline:('a' -match 'a')",
    ] {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let source = format!("'once' >> 'trace.txt'; {tail}");
        let result = native(&source, "native-only", &fixture);
        assert_eq!(result.status.code(), Some(65), "{tail}: {:?}", result);
        assert!(result.stdout.is_empty(), "{tail}");
        assert!(!fixture.path().join("trace.txt").exists(), "{tail}");
    }
}

#[test]
fn supported_version_predicates_are_native_in_nested_and_empty_pipelines() {
    for (source, expected) in [
        ("& { 'a' -is [version] }", b"False\r\n".as_slice()),
        ("@() | Where-Object Name -Is [version]", b"".as_slice()),
    ] {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let result = native(source, "native-only", &fixture);
        assert_eq!(result.status.code(), Some(0), "{source}: {result:?}");
        assert_eq!(result.stdout, expected, "{source}");
        assert!(result.stderr.is_empty(), "{source}");
    }
}

#[test]
fn insensitive_regex_requires_the_qualified_globalization_profile() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let mut context =
        native_pwsh::Context::from_snapshot(fixture.path().into(), std::env::vars_os().collect());
    context.set_env("DOTNET_SYSTEM_GLOBALIZATION_USENLS", Some("1".into()));
    assert!(native_pwsh::plan("'prefix'; 'a' -match 'A'", &context).is_err());
    assert!(native_pwsh::plan("@() | Where-Object Name -Match 'a'", &context).is_err());
    assert!(native_pwsh::plan("'a' -cmatch 'A'", &context).is_ok());
}

#[test]
fn regex_runtime_resource_failure_is_not_replayed_by_auto_fallback() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let source = format!(
        "'once' >> 'trace.txt'; '{}' -cmatch '{}'",
        "a".repeat(2000),
        "a".repeat(600)
    );
    let result = native(&source, "auto", &fixture);
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stderr).contains("regex step limit exceeded"));
    assert!(result.stdout.is_empty());
    assert_eq!(
        std::fs::read(fixture.path().join("trace.txt")).unwrap(),
        b"once\r\n"
    );
}

#[test]
fn real_dotnet_differences_explain_the_excluded_regex_domains() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let source = "\"a`n\" -cmatch 'a$'; '😀' -cmatch '^..$'; 'é' -cmatch '^\\w$'; [System.Globalization.CultureInfo]::CurrentCulture='tr-TR'; 'I' -match 'i'";
    let result = Command::new(oracle)
        .current_dir(fixture.path())
        .env("TEMP", fixture.path())
        .env("TMP", fixture.path())
        .env("PSModuleAnalysisCachePath", "NUL")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            source,
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty(), "{result:?}");
    assert_eq!(result.stdout, b"True\r\nTrue\r\nTrue\r\nFalse\r\n");
    assert!(!regex::Regex::new("a$").unwrap().is_match("a\n"));
    assert!(!regex::Regex::new("^..$").unwrap().is_match("😀"));
    assert!(!regex::bytes::RegexBuilder::new(r"^\w$")
        .unicode(false)
        .build()
        .unwrap()
        .is_match("é".as_bytes()));
    assert!(regex::bytes::RegexBuilder::new("i")
        .unicode(false)
        .case_insensitive(true)
        .build()
        .unwrap()
        .is_match(b"I"));
    let rejected = native(source, "native-only", &fixture);
    assert_eq!(rejected.status.code(), Some(65));
    assert!(rejected.stdout.is_empty());
}

#[test]
fn admitted_ascii_patterns_and_capture_state_match_real_powershell() {
    let patterns = [
        "",
        "^$",
        "a*",
        "a+",
        "a?",
        "a{0,2}",
        "a{2,3}",
        "[a-z]+",
        "[^a]",
        r"\d",
        r"\D",
        r"\w",
        r"\W",
        r"\s",
        r"\S",
        "(a)?b",
        "(?<Name>a)(b)(c)?",
        "(a)(?<Name>b)(c)",
        "(?:a|b)c",
        r"a\.b",
    ];
    let patterns = patterns.map(|pattern| format!("'{pattern}'")).join(",");
    let source = format!(
        "'seed' -cmatch '(seed)'; foreach ($p in {patterns}) {{ foreach ($text in '','a','A','b','ab','abc','aaa','a.b','1','_',' ') {{ $text -cmatch $p; $Matches[0]; $Matches[1]; $Matches[2]; $Matches['Name']; $Matches.Count; $text -notmatch $p; $Matches[0]; $Matches.Count }} }}"
    );
    let native_fixture = support::FreshWorkingDirectory::new().unwrap();
    let result = native(&source, "native-only", &native_fixture);
    assert!(result.status.success(), "{result:?}");
    let oracle_fixture = support::FreshWorkingDirectory::new().unwrap();
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let expected = Command::new(oracle)
        .current_dir(oracle_fixture.path())
        .env("TEMP", oracle_fixture.path())
        .env("TMP", oracle_fixture.path())
        .env("PSModuleAnalysisCachePath", "NUL")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &source,
        ])
        .output()
        .unwrap();
    assert!(expected.status.success(), "{expected:?}");
    assert_eq!(result.stderr, expected.stderr);
    assert_eq!(result.stdout, expected.stdout);
}
