// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

#[path = "../test-support/catalog.rs"]
mod catalog;

use catalog::{cases, compare, Backend, ExpectedRoute, Sandbox};
use std::path::Path;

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
