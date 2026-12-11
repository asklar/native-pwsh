// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::process::{Command, Output};

mod support;

fn reference(source: &str) -> Output {
    let fixture = support::FreshWorkingDirectory::new().expect("fresh oracle fixture");
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").unwrap_or_else(|| "pwsh".into());
    Command::new(oracle)
        .current_dir(fixture.path())
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            source,
        ])
        .output()
        .expect("PowerShell 7 oracle")
}

fn engine(source: &str, mode: &str) -> Output {
    let fixture = support::FreshWorkingDirectory::new().expect("fresh native fixture");
    Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .args(["--mode", mode, "-nop", "-noni", "-Command", source])
        .output()
        .expect("native engine")
}

#[test]
fn unsupported_adapters_and_code_unit_indexing_reject_before_output() {
    for source in [
        "Write-Output 'prefix'; $h = @{ a = 1 }; $h.Keys",
        "Write-Output 'prefix'; '\u{1f600}'[0]",
    ] {
        let rejected = engine(source, "native-only");
        assert_eq!(rejected.status.code(), Some(65), "{source}");
        assert!(rejected.stdout.is_empty(), "{source}");
        let actual = engine(source, "auto");
        let expected = reference(source);
        assert_eq!(actual.status.code(), expected.status.code(), "{source}");
        assert_eq!(actual.stdout, expected.stdout, "{source}");
        assert_eq!(actual.stderr, expected.stderr, "{source}");
    }
}

#[test]
fn duplicate_hashtable_keys_cannot_execute_an_initial_prefix() {
    let source = "Write-Output 'prefix'; $h = @{ a = 1; A = 2 }; $h.a";
    let rejected = engine(source, "native-only");
    assert_eq!(rejected.status.code(), Some(65));
    assert!(rejected.stdout.is_empty());
    let actual = engine(source, "auto");
    let expected = reference(source);
    assert_eq!(actual.status.code(), expected.status.code());
    assert_eq!(actual.stdout, expected.stdout);
}
