// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

#[path = "../test-support/catalog.rs"]
#[allow(dead_code)]
mod catalog;
mod support;

use catalog::{Backend, ExpectedRoute, Sandbox};
use std::path::Path;
use std::process::Command;

#[test]
fn fixed_grammar_boundaries_match_parser_cli_and_effects() {
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin PWSH_TEST_ORACLE");
    let native = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let mut sandbox = Sandbox::new().unwrap();
    let mut failures = Vec::new();
    for case in catalog::cases()
        .iter()
        .filter(|case| case.feature == "language:grammar-boundaries")
    {
        let fixture = support::FreshWorkingDirectory::new().unwrap();
        let syntax = Command::new(&oracle)
            .current_dir(fixture.path())
            .env("TEMP", fixture.path())
            .env("TMP", fixture.path())
            .env("PSModuleAnalysisCachePath", fixture.path().join("NUL"))
            .env("POWERSHELL_UPDATECHECK", "Off")
            .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
            .env("NATIVE_PWSH_GRAMMAR_SOURCE", case.source)
            .args([
                "-NoLogo",
                "-nop",
                "-noni",
                "-Command",
                "$tokens=$null;$errors=$null;$null=[System.Management.Automation.Language.Parser]::ParseInput($env:NATIVE_PWSH_GRAMMAR_SOURCE,[ref]$tokens,[ref]$errors);if($errors.Count){exit 1}",
            ])
            .output()
            .unwrap();
        let invalid = case.id.starts_with("grammar-invalid-");
        assert_eq!(
            syntax.status.code(),
            Some(i32::from(invalid)),
            "{}",
            case.id
        );
        assert!(syntax.stdout.is_empty(), "{}", case.id);
        assert!(syntax.stderr.is_empty(), "{}", case.id);

        let actual = sandbox.run(native, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        if let Err(error) = catalog::compare(case, &actual, &expected) {
            failures.push(error);
            continue;
        }
        if invalid {
            assert!(
                actual.filesystem.get("work\\trace.txt").is_none(),
                "{}",
                case.id
            );
            assert_eq!(actual.exit_code, Some(1), "{}", case.id);
            assert!(!actual.stderr.is_empty(), "{}", case.id);
        } else {
            assert_eq!(
                actual.filesystem["work\\trace.txt"]["bytes"],
                serde_json::json!(b"once\r\n".as_slice()),
                "{}",
                case.id
            );
            if case.route == ExpectedRoute::Native {
                assert_eq!(actual.exit_code, Some(0), "{}", case.id);
                assert!(actual.stderr.is_empty(), "{}", case.id);
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
