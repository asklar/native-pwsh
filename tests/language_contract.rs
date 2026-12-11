// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

#[path = "../test-support/catalog.rs"]
#[allow(dead_code)]
mod catalog;

use catalog::{Backend, ExpectedRoute, Sandbox};
use native_pwsh::{CapturedOutput, Context, Limits};
use std::path::Path;
use std::sync::atomic::Ordering;

#[test]
fn language_cases_match_exact_oracle_and_native_routes() {
    let oracle = std::env::var_os("PWSH_TEST_ORACLE").expect("pin PWSH_TEST_ORACLE");
    let native = Path::new(env!("CARGO_BIN_EXE_native-pwsh"));
    let mut sandbox = Sandbox::new().unwrap();
    let mut failures = Vec::new();
    for case in catalog::cases()
        .iter()
        .filter(|case| case.feature == "language:v1")
    {
        let actual = sandbox.run(native, case, Backend::Native).unwrap();
        let expected = sandbox
            .run(Path::new(&oracle), case, Backend::Pwsh)
            .unwrap();
        if let Err(error) = catalog::compare(case, &actual, &expected) {
            failures.push(error);
            continue;
        }
        assert!(actual.stderr.is_empty(), "{}: {:?}", case.id, actual.stderr);
        if case.route == ExpectedRoute::Fallback {
            assert_eq!(
                actual.filesystem["work\\trace.txt"]["bytes"],
                serde_json::json!(b"once\r\n".as_slice()),
                "{}",
                case.id
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn whole_source_language_rejections_precede_any_effect() {
    let context = Context::current().unwrap();
    for source in [
        "function Invoke-Bad {if($false){Invoke-Bad}};'prefix' >> 'trace.txt'",
        "function Invoke-Unused {if($false){Get-Date}};'prefix' >> 'trace.txt'",
        "function Invoke-Outer {function Invoke-Inner {1}};'prefix' >> 'trace.txt'",
        "function Emit-Value {param($value) $value};'prefix' >> 'trace.txt';Emit-Value -unknown 1",
        "'prefix' >> 'trace.txt';if($false){while($true){Get-Date}}",
        "'prefix' >> 'trace.txt';$i=0;while($i -lt 2){$i='text'}",
        "'prefix' >> 'trace.txt';for($i=0;$i -lt 2;$i++){if($false){'a' -match '(?=a)'}}",
        "'prefix' >> 'trace.txt';$i=0;while($i -lt 2){$env:PATH='changed';$i++}",
        "'prefix' >> 'trace.txt';$x='é';foreach($i in @(1,2)){if($i -eq 1){break};$x='a'};$x -cmatch '.'",
        "'prefix' >> 'trace.txt';while($false);{'bad'}",
        "'prefix' >> 'trace.txt';do {};while($false)",
        "'prefix' >> 'trace.txt';for($i=0\n$i -lt 3\n$i++){}",
    ] {
        assert!(native_pwsh::plan(source, &context).is_err(), "{source}");
    }
}

#[test]
fn looping_work_is_quota_bounded_and_cancellable_without_replay() {
    for source in [
        "while($true){}",
        "for(;;){continue}",
        "do {} until($false)",
        "function Invoke-Loop {while($true){}};Invoke-Loop",
    ] {
        let mut context = Context::current().unwrap();
        context.limits = Limits {
            max_steps: 128,
            ..Limits::default()
        };
        let plan = native_pwsh::plan(source, &context).unwrap();
        let error =
            native_pwsh::execute(plan, &mut context, &mut CapturedOutput::default()).unwrap_err();
        assert!(error.message.contains("step limit"), "{source}: {error}");

        let mut context = Context::current().unwrap();
        let plan = native_pwsh::plan(source, &context).unwrap();
        context.cancelled.store(true, Ordering::Relaxed);
        let error =
            native_pwsh::execute(plan, &mut context, &mut CapturedOutput::default()).unwrap_err();
        assert!(error.message.contains("cancelled"), "{source}: {error}");
    }
}

#[test]
fn static_function_expansion_is_byte_bounded_before_execution() {
    let literal = "x".repeat(256 * 1024);
    let source = format!(
        "function Emit-Large {{ '{literal}' }}; 'prefix' >> 'trace.txt'; {}",
        "Emit-Large;".repeat(40)
    );
    let error = native_pwsh::plan(&source, &Context::current().unwrap())
        .err()
        .expect("reject repeated large function plans");
    assert!(error.reason.contains("byte limit"), "{error}");
}
