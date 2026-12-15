// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn invoke(workspace: &Workspace, arguments: &[&str]) -> Output {
    let mut command = Command::new(
        workspace
            .0
            .join("native-pwsh".to_owned() + std::env::consts::EXE_SUFFIX),
    );
    command
        .env_clear()
        .env("PATH", &workspace.0)
        .env("TEMP", &workspace.0)
        .env("TMP", &workspace.0)
        .env("NATIVE_PWSH_PHASE_TIMINGS", "1")
        .current_dir(&workspace.0)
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
    let workspace = Workspace(
        std::env::current_dir()
            .unwrap()
            .join(format!("version-fixture-{}", std::process::id())),
    );
    std::fs::create_dir(&workspace.0).unwrap();
    let executable = workspace
        .0
        .join("native-pwsh".to_owned() + std::env::consts::EXE_SUFFIX);
    std::fs::copy(env!("CARGO_BIN_EXE_native-pwsh"), &executable).unwrap();
    assert_eq!(std::fs::read_dir(&workspace.0).unwrap().count(), 1);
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
    assert!(!workspace.0.join("source-ran.txt").exists());
}
