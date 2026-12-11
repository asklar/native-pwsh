// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

#[path = "../test-support/catalog.rs"]
#[allow(dead_code)]
mod catalog;
mod support;

use catalog::{cases, compare, Backend, Sandbox};
use std::path::Path;
use std::process::Command;

#[test]
fn malformed_pipes_and_explicit_pipeline_binding_refuse_before_effects() {
    for source in [
        "'once' >> 'trace.txt'; Write-Output 'ready' |",
        "'once' >> 'trace.txt'; Write-Output 'ready' | # incomplete",
        "'once' >> 'trace.txt'; Write-Output 'ready' |; Select-Object -First 1",
        "'once' >> 'trace.txt'; Write-Output 'ready' |\n; Select-Object -First 1",
        "'once' >> 'trace.txt'; if ($false) { Write-Output 'ready' |; Select-Object -First 1 }",
        "'once' >> 'trace.txt'; 'ready' |\n Write-Output 'after'",
    ] {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_native-pwsh"))
            .current_dir(fixture.path())
            .args(["-mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(65), "{source}: {output:?}");
        assert!(output.stdout.is_empty(), "{source}");
        assert!(!fixture.path().join("trace.txt").exists(), "{source}");
    }
}

#[test]
fn pipe_grammar_matches_pwsh_in_auto_and_native_routes() {
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin the development oracle");
    let mut sandbox = Sandbox::new().unwrap();
    for case in cases()
        .iter()
        .filter(|case| case.feature == "language:pipeline-grammar")
    {
        let actual = sandbox
            .run(
                Path::new(env!("CARGO_BIN_EXE_native-pwsh")),
                case,
                Backend::Native,
            )
            .unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        compare(case, &actual, &expected).unwrap();
        if case.id.starts_with("pipe-empty-") {
            for observation in [&actual, &expected] {
                assert_eq!(observation.exit_code, Some(1), "{}", case.id);
                assert!(observation.stdout.is_empty(), "{}", case.id);
                assert!(
                    observation.filesystem.get("work\\trace.txt").is_none(),
                    "{}",
                    case.id
                );
            }
        } else {
            assert_eq!(
                actual.filesystem["work\\trace.txt"]["bytes"],
                serde_json::json!(b"once\r\n".as_slice()),
                "{}",
                case.id
            );
        }
    }
}
