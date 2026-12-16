// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

pub(crate) mod eval;
pub(crate) mod formatter;
pub(crate) mod frontend;
pub(crate) mod intrinsics;
mod language;
pub mod model;
mod native_api;
pub(crate) mod operators;
pub mod process;
mod session;
pub(crate) mod sinks;
mod startup;

pub use model::*;
pub use session::{Session, SessionCompletion, SessionError};

pub struct NativePlan {
    script: Script,
    initial_cwd: std::path::PathBuf,
}

pub fn plan(source: &str, context: &Context) -> Result<NativePlan, Unsupported> {
    if source.len() > context.limits.max_source_bytes {
        return Err(Unsupported::new("source limit exceeded"));
    }
    let script = frontend::parse(source)?;
    let mut snapshot = context.clone();
    snapshot.cwd = intrinsics::filesystem::initial_location(context)
        .map_err(|error| Unsupported::new(format!("initial location: {error}")))?;
    frontend::validate(&script, &snapshot)?;
    Ok(NativePlan {
        script,
        initial_cwd: snapshot.cwd,
    })
}

pub fn execute(
    plan: NativePlan,
    context: &mut Context,
    output: &mut dyn Output,
) -> Result<Completion, EngineError> {
    context.cwd = plan.initial_cwd;
    eval::execute(&plan.script, context, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_real_variable_source() {
        let mut context = Context::current().unwrap();
        let plan = plan("$x = 'ready'; $x", &context).unwrap();
        let mut output = CapturedOutput::default();
        assert_eq!(
            execute(plan, &mut context, &mut output).unwrap().exit_code,
            0
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "ready");
    }

    #[test]
    fn rejects_later_unsupported_source_before_execution() {
        let context = Context::current().unwrap();
        assert!(plan("$x = 'ready'; $x; [Unsupported.Type]::Call()", &context).is_err());
    }
}
