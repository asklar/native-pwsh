// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture {
    root: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("native-pwsh-basic-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(work.join("subdir")).unwrap();
        std::fs::write(root.join("parent.txt"), b"parent").unwrap();
        std::fs::write(work.join("alpha.txt"), b"alpha").unwrap();
        std::fs::write(work.join("subdir").join("nested.txt"), b"nested").unwrap();
        Self { root, work }
    }

    fn run(&self, source: &str, explain: bool) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_native-pwsh"));
        command
            .current_dir(&self.work)
            .args(["--mode", "native-only"]);
        if explain {
            command.arg("--explain");
        }
        command
            .args(["-nop", "-noni", "-Command", source])
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.work.join("subdir").join("nested.txt"));
        let _ = std::fs::remove_file(self.work.join("alpha.txt"));
        let _ = std::fs::remove_file(self.root.join("parent.txt"));
        let _ = std::fs::remove_dir(self.work.join("subdir"));
        let _ = std::fs::remove_dir(&self.work);
        let _ = std::fs::remove_dir(&self.root);
    }
}

#[test]
fn elementary_filesystem_command_spellings_are_native() {
    let fixture = Fixture::new();
    for (source, expected) in [
        ("gci", "alpha.txt"),
        ("Get-ChildItem", "alpha.txt"),
        ("get-childitem .", "alpha.txt"),
        ("gci .", "alpha.txt"),
        ("Get-ChildItem -Path .", "alpha.txt"),
        ("Get-ChildItem -LiteralPath .", "alpha.txt"),
        ("gci '.'", "alpha.txt"),
        (r"gci .\", "alpha.txt"),
        (r"gci .\subdir", "nested.txt"),
        ("gci ..", "parent.txt"),
        ("gci '..'", "parent.txt"),
    ] {
        let explained = fixture.run(source, true);
        assert!(
            explained.status.success(),
            "explain {source}: stdout={} stderr={}",
            String::from_utf8_lossy(&explained.stdout),
            String::from_utf8_lossy(&explained.stderr)
        );
        let decision: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
        assert_eq!(decision["mode"], "native", "{source}: {decision}");
        let actual = fixture.run(source, false);
        assert!(
            actual.status.success(),
            "{source}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert!(actual.stderr.is_empty(), "{source}");
        assert!(
            String::from_utf8(actual.stdout).unwrap().contains(expected),
            "{source}"
        );
    }
}

#[test]
fn path_arguments_do_not_enable_dot_sourcing() {
    let fixture = Fixture::new();
    for source in [". .\\alpha.txt", "gci .; . .\\alpha.txt"] {
        let actual = fixture.run(source, false);
        assert_eq!(actual.status.code(), Some(65), "{source}");
        assert!(actual.stdout.is_empty(), "{source}");
    }
}
