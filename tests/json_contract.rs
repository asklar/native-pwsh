// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

#[path = "../test-support/catalog.rs"]
mod catalog;

use catalog::{cases, compare, Backend, ExpectedRoute, Sandbox};
use std::path::Path;
use std::process::Command;

#[test]
fn json_catalog_matches_oracle_including_route_bytes_status_and_filesystem() {
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin PWSH_TEST_ORACLE");
    let native = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let identity = catalog::oracle_identity(Path::new(&oracle)).unwrap();
    assert!(!identity.is_null());
    let mut sandbox = Sandbox::new().unwrap();
    let context = native_pwsh::Context::current().unwrap();
    let mut failures = Vec::new();
    for case in cases().iter().filter(|case| case.id.starts_with("json-")) {
        if case.route == ExpectedRoute::Fallback {
            assert!(
                native_pwsh::plan(case.source, &context).is_err(),
                "{} must reject before effects",
                case.id
            );
        }

        let actual = sandbox.run(native, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        for observation in [&actual, &expected] {
            assert_eq!(
                observation.elapsed,
                observation.spawn + observation.containment + observation.run_after_resume
            );
        }
        if let Err(error) = compare(case, &actual, &expected) {
            failures.push(error);
        }
        if case.route == ExpectedRoute::Fallback {
            for observation in [&actual, &expected] {
                assert_eq!(
                    observation.filesystem["work\\trace.txt"]["bytes"],
                    serde_json::json!(b"once\r\n".as_slice()),
                    "{} must execute exactly once",
                    case.id
                );
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn runtime_json_errors_do_not_replay_and_unknown_consumers_reject_before_effects() {
    struct Owned(std::path::PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let owner = Owned(std::env::current_dir().unwrap().join(format!(
            ".json-runtime-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    std::fs::create_dir(&owner.0).unwrap();
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin PWSH_TEST_ORACLE");
    let source = "'once' >> 'trace.txt'; Get-Content 'input.json' -Raw | ConvertFrom-Json | ConvertTo-Json -Compress";
    for mode in ["native-only", "auto"] {
        for invalid in [
            r#"{"a":"#,
            r#"{"a":1,"A":2}"#,
            r#"{"":1}"#,
            &format!("{}0{}", "[".repeat(34), "]".repeat(34)),
        ] {
            let slot = owner.0.join("slot");
            std::fs::create_dir(&slot).unwrap();
            std::fs::write(slot.join("input.json"), invalid).unwrap();
            let context =
                native_pwsh::Context::from_snapshot(slot.clone(), std::env::vars_os().collect());
            assert!(
                native_pwsh::plan(source, &context).is_ok(),
                "runtime input must not be a preflight syntax/capability decision"
            );
            let output = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
                .current_dir(&slot)
                .env("TEMP", &slot)
                .env("TMP", &slot)
                .env("PSModuleAnalysisCachePath", slot.join("NUL"))
                .env("POWERSHELL_UPDATECHECK", "Off")
                .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
                .args(["--mode", mode, "--fallback-pwsh"])
                .arg(&oracle)
                .args(["-nop", "-noni", "-Command", source])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{mode}: {output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            assert!(!output.stderr.is_empty());
            assert!(!String::from_utf8_lossy(&output.stderr).contains("Unsupported"));
            assert_eq!(std::fs::read(slot.join("trace.txt")).unwrap(), b"once\r\n");
            std::fs::remove_dir_all(slot).unwrap();
        }
    }
    for source in [
                "'once' >> 'trace.txt'; $config=Get-Content 'input.json' -Raw | ConvertFrom-Json; $config.PSObject",
                "'once' >> 'trace.txt'; $config=Get-Content 'input.json' -Raw | ConvertFrom-Json; $config.TimeOfDay",
                "'once' >> 'trace.txt'; $config=Get-Content 'input.json' -Raw | ConvertFrom-Json; $config.ToBinary",
                "'once' >> 'trace.txt'; $config=Get-Content 'input.json' -Raw | ConvertFrom-Json; $config.get_Length",
                "'once' >> 'trace.txt'; $config=Get-Content 'input.json' -Raw | ConvertFrom-Json; $config[0]",
                "'once' >> 'trace.txt'; Get-Content 'input.json' -Raw | ConvertFrom-Json | ConvertTo-Json 3> 'warning.txt'",
                "'once' >> 'trace.txt'; Write-Output ('{\"z\":{\"a\":1}}' | ConvertFrom-Json | ConvertTo-Json -Depth 0 -Compress) | Select-Object -First 0",
                "'once' >> 'trace.txt'; Get-Content 'input.json' -Raw | ConvertFrom-Json -DateKind Bogus | ConvertTo-Json -Depth 32",
            ] {
                let slot = owner.0.join("slot");
                std::fs::create_dir(&slot).unwrap();
                std::fs::write(slot.join("input.json"), "{}").unwrap();
                let output = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
                    .current_dir(&slot)
                    .env("TEMP", &slot)
                    .env("TMP", &slot)
                    .env("PSModuleAnalysisCachePath", slot.join("NUL"))
                    .env("POWERSHELL_UPDATECHECK", "Off")
                    .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
                    .args(["--mode", "native-only", "-nop", "-noni", "-Command", source])
                    .output().unwrap();
                assert_eq!(output.status.code(), Some(65), "{output:?}");
                assert!(!slot.join("trace.txt").exists());
                std::fs::remove_dir_all(slot).unwrap();
            }
}
