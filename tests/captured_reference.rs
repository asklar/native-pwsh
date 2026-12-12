// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]
#![allow(dead_code)]

#[path = "../test-support/catalog.rs"]
mod catalog;

use catalog::{cases, compare, Backend, Case, ExpectedRoute, Observation, Sandbox};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

// Only reviewed, fixed synthetic catalog IDs are eligible. No diagnostics with
// absolute fixture paths, process IDs, clocks, or host-dependent directory tables.
const IDS: &[&str] = &[
    "write-output",
    "write-output-array",
    "comparison-and-arithmetic",
    "comparison-scalar-numeric-default",
    "membership-scalar-not-substring",
    "json-to-integer",
    "json-to-string",
    "json-to-boolean",
    "json-from-array",
    "json-from-null",
    "json-object-property",
    "json-roundtrip-order-nesting",
    "json-pretty-nesting",
    "json-runtime-variable-roundtrip",
    "set-content",
    "set-content-no-newline",
    "add-content",
    "source-lines-filter-first",
    "source-lines-redirect",
    "source-lines-empty",
    "streams-filter-map-first",
    "streams-first-downstream",
    "streams-callback-order",
    "stats-count-integer-type",
    "stats-fractional-average",
    "stats-fractional-literals",
];
const ARTIFACT: &str = "test-support/captured-references.json";

fn fingerprint() -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    // Canonicalize source checkout newlines only (core.autocrlf); observations
    // and semantic file bytes below are never normalized.
    for source in [
        include_str!("../test-support/catalog.rs"),
        include_str!("captured_reference.rs"),
    ] {
        for byte in source.replace("\r\n", "\n").bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("fnv1a64:{hash:016x}")
}

fn profile() -> Value {
    json!({
        "os": "windows", "arch": "x86_64", "culture": "en-US",
        "uiCulture": "en-US", "framework": ".NET 11.0.1",
        "rendering": "redirected-stdout-stderr", "nativeWidth": 80, "oracleWidth": 120,
        "oracleOutputRendering": "PlainText", "TERM": "dumb", "NO_COLOR": "1",
        "globalization": "ICU", "lineEndings": "CRLF"
    })
}

fn require_host() {
    assert_eq!(
        std::env::consts::ARCH,
        "x86_64",
        "capture profile requires x64"
    );
    for (name, value) in [("TERM", "dumb"), ("NO_COLOR", "1")] {
        assert_eq!(
            std::env::var(name).as_deref(),
            Ok(value),
            "use tools\\test-fast.cjs"
        );
    }
    for name in [
        "DOTNET_SYSTEM_GLOBALIZATION_USENLS",
        "DOTNET_SYSTEM_GLOBALIZATION_INVARIANT",
    ] {
        assert!(
            !std::env::var(name)
                .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true")),
            "capture profile requires ICU"
        );
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultLocaleName(name: *mut u16, count: i32) -> i32;
        fn GetUserDefaultUILanguage() -> u16;
    }
    let mut name = [0_u16; 85];
    let count = unsafe { GetUserDefaultLocaleName(name.as_mut_ptr(), name.len() as i32) };
    assert!(count > 0, "cannot verify required host culture");
    assert_eq!(
        String::from_utf16_lossy(&name[..count as usize - 1]),
        "en-US"
    );
    assert_eq!(
        unsafe { GetUserDefaultUILanguage() },
        0x0409,
        "en-US UI required"
    );
}

fn selected() -> Vec<&'static Case> {
    IDS.iter()
        .map(|id| {
            let matches: Vec<_> = cases().iter().filter(|case| case.id == *id).collect();
            assert_eq!(matches.len(), 1, "fixed catalog ID drift: {id}");
            assert_eq!(matches[0].route, ExpectedRoute::Native, "{id}");
            matches[0]
        })
        .collect()
}

fn observation(value: &Value) -> Result<Observation, String> {
    fn bytes(value: &Value) -> Result<Vec<u8>, String> {
        serde_json::from_value(value.clone()).map_err(|error| error.to_string())
    }
    let exit_code: i32 =
        serde_json::from_value(value["exitCode"].clone()).map_err(|error| error.to_string())?;
    if exit_code != 0 || !value["filesystem"].is_object() {
        return Err("failed/incomplete capture".into());
    }
    let stdout = bytes(&value["stdout"])?;
    let stderr = bytes(&value["stderr"])?;
    if !stderr.is_empty() || value["route"] != "native-only" {
        return Err("failed capture or changed native-only route".into());
    }
    Ok(Observation {
        stdout,
        stderr,
        exit_code: Some(exit_code),
        elapsed: Duration::ZERO,
        spawn: Duration::ZERO,
        containment: Duration::ZERO,
        run_after_resume: Duration::ZERO,
        filesystem: value["filesystem"].clone(),
    })
}

fn validate(value: &Value) -> Result<(), String> {
    if value["schema"] != 1
        || value["oracle"] != json!({"product":"PowerShell","version":"7.7.1"})
        || value["profile"] != profile()
        || value["sourceFingerprint"] != fingerprint()
    {
        return Err(
            "stale capture metadata/source fingerprint; explicit reviewed refresh required".into(),
        );
    }
    let records = value["cases"].as_array().ok_or("missing captures")?;
    if records.len() != IDS.len() {
        return Err("missing/extra capture IDs".into());
    }
    for (record, case) in records.iter().zip(selected()) {
        if record["id"] != case.id || record["feature"] != case.feature {
            return Err("fixed capture ID/feature drift".into());
        }
        let expected = observation(record)?;
        if expected.stdout.is_empty() && case.id != "json-from-null" {
            return Err("missing captured output".into());
        }
        if expected.filesystem.get("parent.txt").is_none()
            || expected.filesystem.get("work\\alpha.txt").is_none()
        {
            return Err("incomplete semantic snapshot".into());
        }
    }
    Ok(())
}

fn read_artifact() -> Value {
    serde_json::from_slice(
        &std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(ARTIFACT))
            .expect("missing committed captures; fast tests never regenerate"),
    )
    .unwrap()
}

#[test]
fn captured_native_cases_match_exact_references_without_oracle() {
    require_host();
    let value = read_artifact();
    validate(&value).unwrap();
    let mut sandbox = Sandbox::without_oracle().unwrap();
    for (case, record) in selected()
        .into_iter()
        .zip(value["cases"].as_array().unwrap())
    {
        let actual = sandbox
            .run(
                Path::new(env!("CARGO_BIN_EXE_native-pwsh")),
                case,
                Backend::Native,
            )
            .unwrap();
        compare(case, &actual, &observation(record).unwrap()).unwrap();
    }
    println!(
        "{} native-only cases; oracle resolution/probing disabled",
        IDS.len()
    );
}

#[test]
fn captured_stale_incomplete_failed_and_wrong_route_are_rejected() {
    let original = read_artifact();
    validate(&original).unwrap();
    for (key, value) in [
        ("sourceFingerprint", json!("stale")),
        ("profile", json!({})),
        ("oracle", json!({"version":"7.7.2"})),
        ("cases", json!([])),
    ] {
        let mut invalid = original.clone();
        invalid[key] = value;
        assert!(validate(&invalid).is_err(), "{key}");
    }
    for (key, value) in [
        ("stdout", Value::Null),
        ("stdout", json!([])),
        ("filesystem", json!({})),
        ("exitCode", json!(1)),
        ("stderr", json!([101])),
        ("route", json!("fallback")),
        ("id", json!("private-script")),
    ] {
        let mut invalid = original.clone();
        invalid["cases"][0][key] = value;
        assert!(validate(&invalid).is_err(), "{key}");
    }
}

#[test]
fn captured_exact_comparison_does_not_normalize_bytes_status_or_attributes() {
    let value = read_artifact();
    let case = selected()[0];
    let record = &value["cases"][0];
    let expected = observation(record).unwrap();
    for mutation in 0..6 {
        let mut actual = observation(record).unwrap();
        match mutation {
            0 => actual.stdout.push(b' '),
            1 => actual.stderr.push(b'\r'),
            2 => actual.exit_code = Some(65),
            3 => actual.filesystem["work\\alpha.txt"]["attributes"] = json!(999),
            4 => actual.filesystem["work\\alpha.txt"]["bytes"] = json!([32]),
            _ => {
                actual
                    .filesystem
                    .as_object_mut()
                    .unwrap()
                    .remove("work\\alpha.txt");
            }
        }
        assert!(compare(case, &actual, &expected).is_err());
    }
}

#[test]
fn captured_oracle_free_fixture_refuses_live_or_fallback_execution() {
    let mut sandbox = Sandbox::without_oracle().unwrap();
    let absent = Path::new(r"C:\native-pwsh-deliberately-absent\pwsh.exe");
    let error = sandbox
        .run(absent, selected()[0], Backend::Pwsh)
        .unwrap_err();
    assert!(error.to_string().contains("oracle-free"));
    let fallback = cases()
        .iter()
        .find(|case| case.route == ExpectedRoute::Fallback)
        .unwrap();
    assert!(sandbox
        .run(absent, fallback, Backend::Native)
        .unwrap_err()
        .to_string()
        .contains("oracle-free"));
}

#[test]
#[ignore = "explicit tools\\capture-references.cjs --overwrite only"]
fn captured_refresh() {
    require_host();
    assert_eq!(
        std::env::var("NATIVE_PWSH_CAPTURE_OVERWRITE").as_deref(),
        Ok("reviewed-fixed-synthetic-v1")
    );
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join(ARTIFACT);
    if target.exists() {
        validate(&read_artifact()).unwrap();
    }
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("explicit pinned real pwsh required");
    assert!(Path::new(&oracle).is_absolute());
    let identity = catalog::oracle_identity(Path::new(&oracle)).unwrap();
    assert_eq!(identity["Version"], "7.7.1");
    assert_eq!(identity["Framework"], ".NET 11.0.1");
    assert_eq!(identity["Culture"], "en-US");
    let mut sandbox = Sandbox::new().unwrap();
    let mut records = Vec::new();
    for case in selected() {
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        assert_eq!(expected.exit_code, Some(0), "{}: failed reference", case.id);
        assert!(
            expected.stderr.is_empty(),
            "{}: unexpected diagnostic",
            case.id
        );
        let native = sandbox
            .run(
                Path::new(env!("CARGO_BIN_EXE_native-pwsh")),
                case,
                Backend::Native,
            )
            .unwrap();
        compare(case, &native, &expected).unwrap();
        records.push(json!({
            "id":case.id, "feature":case.feature, "route":"native-only",
            "stdout":expected.stdout, "stderr":expected.stderr,
            "exitCode":expected.exit_code, "filesystem":expected.filesystem
        }));
    }
    let artifact = json!({
        "schema":1, "oracle":{"product":"PowerShell","version":"7.7.1"},
        "profile":profile(), "sourceFingerprint":fingerprint(), "cases":records
    });
    validate(&artifact).unwrap();
    // Nothing is written until the complete capture and native verification pass.
    let mut bytes = serde_json::to_vec_pretty(&artifact).unwrap();
    bytes.push(b'\n');
    std::fs::write(target, bytes).unwrap();
    println!(
        "Captured {} fixed synthetic cases from pinned pwsh 7.7.1",
        IDS.len()
    );
}
