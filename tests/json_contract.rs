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
        .expect("a PowerShell 7 oracle must be installed or PWSH_TEST_ORACLE supplied")
}

fn engine(source: &str, mode: &str) -> Output {
    let fixture = support::FreshWorkingDirectory::new().expect("fresh native fixture");
    Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
        .current_dir(fixture.path())
        .args(["--mode", mode, "--command", source])
        .output()
        .expect("start the native engine")
}

#[test]
fn scalar_json_is_native_and_matches_the_oracle() {
    for source in [
        "ConvertTo-Json -InputObject 7 -Compress",
        "ConvertTo-Json -InputObject 'hello' -Compress",
        "ConvertTo-Json -InputObject $true -Compress",
        "ConvertFrom-Json -InputObject '[null,true,7]'",
        "ConvertFrom-Json -InputObject 'null'",
    ] {
        let expected = reference(source);
        assert!(expected.status.success(), "oracle: {source}");
        let actual = engine(source, "native-only");
        assert!(
            actual.status.success(),
            "native routing failed for {source}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected.stdout, "{source}");
        assert_eq!(actual.stderr, expected.stderr, "{source}");
    }
}

#[test]
fn object_adaptation_is_rejected_then_delegated_before_execution() {
    let source = r#"ConvertFrom-Json -InputObject '{"Name":"value"}'"#;
    let rejected = engine(source, "native-only");
    assert_eq!(rejected.status.code(), Some(65));
    assert!(rejected.stdout.is_empty());
    let actual = engine(source, "auto");
    let expected = reference(source);
    assert_eq!(actual.status.code(), expected.status.code());
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
}
