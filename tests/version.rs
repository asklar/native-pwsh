// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod support;

use std::process::{Command, Output};
use support::FreshWorkingDirectory;

fn invoke(workspace: &FreshWorkingDirectory, arguments: &[&str]) -> Output {
    let mut command = Command::new(
        workspace
            .path()
            .join("native-pwsh".to_owned() + std::env::consts::EXE_SUFFIX),
    );
    command
        .env_clear()
        .env("PATH", workspace.path())
        .env("TEMP", workspace.path())
        .env("TMP", workspace.path())
        .env("NATIVE_PWSH_PHASE_TIMINGS", "1")
        .current_dir(workspace.path())
        .args(arguments);
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.output().unwrap()
}

#[test]
fn isolated_binary_prints_own_version_without_editor_fallback_or_source_execution() {
    let workspace = FreshWorkingDirectory::new().unwrap();
    let executable = workspace
        .path()
        .join("native-pwsh".to_owned() + std::env::consts::EXE_SUFFIX);
    std::fs::copy(env!("CARGO_BIN_EXE_native-pwsh"), &executable).unwrap();
    assert_eq!(std::fs::read_dir(workspace.path()).unwrap().count(), 1);
    let expected = format!("native-pwsh {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["-Version", "--version", "-vErSiOn", "--VERSION"] {
        let output = invoke(&workspace, &[flag]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(output.stderr.is_empty(), "{output:?}");
    }
    for arguments in [
        vec!["-Version", "-c", "'bad' > source-ran.txt"],
        vec!["-nop", "-Version"],
        vec!["--explain", "--version"],
        vec!["--mode", "native-only", "-Version"],
        vec!["--version", "--fallback-pwsh", "missing.exe"],
    ] {
        let output = invoke(&workspace, &arguments);
        assert_eq!(output.status.code(), Some(64), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("must be used alone"));
    }
    let output = invoke(
        &workspace,
        &[
            "--mode",
            "native-only",
            "-nop",
            "-c",
            "Write-Output",
            "'-Version'",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        "-Version"
    );
    assert!(!workspace.path().join("source-ran.txt").exists());
}
