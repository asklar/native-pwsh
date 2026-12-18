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
mod script_files;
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
    let mut snapshot = context.clone();
    snapshot.cwd = intrinsics::filesystem::initial_location(context)
        .map_err(|error| Unsupported::new(format!("initial location: {error}")))?;
    let script = language::lower_files(frontend::parse_unbound(source)?, &snapshot)?;
    frontend::validate(&script, &snapshot)?;
    Ok(NativePlan {
        script,
        initial_cwd: snapshot.cwd,
    })
}

pub fn plan_file(
    path: &str,
    arguments: &[std::ffi::OsString],
    context: &Context,
) -> Result<NativePlan, Unsupported> {
    let argument_bytes = arguments
        .iter()
        .try_fold(path.len(), |bytes, value| {
            bytes
                .checked_add(value.len())
                .filter(|bytes| *bytes <= context.limits.max_source_bytes)
        })
        .ok_or_else(|| Unsupported::new("script invocation argument byte limit exceeded"))?;
    if argument_bytes > context.limits.max_source_bytes {
        return Err(Unsupported::new(
            "script invocation argument byte limit exceeded",
        ));
    }
    let mut args = Vec::new();
    for argument in arguments {
        let value = argument
            .to_str()
            .ok_or_else(|| Unsupported::new("non-Unicode script argument"))?;
        if let Some(name) = value.strip_prefix('-') {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(Unsupported::new(
                    "script file argument form requires fallback",
                ));
            }
            args.push(Argument::Named(name.into(), None));
        } else {
            args.push(Argument::Positional(Expr::Literal(Value::String(
                value.into(),
            ))));
        }
    }
    let mut snapshot = context.clone();
    snapshot.cwd = intrinsics::filesystem::initial_location(context)
        .map_err(|error| Unsupported::new(format!("initial location: {error}")))?;
    let mut script = language::lower_files(
        Script {
            statements: vec![Statement::Pipeline(Pipeline {
                stages: vec![Stage::Command(Command {
                    name: if std::path::Path::new(path).is_absolute() || path.contains(['/', '\\'])
                    {
                        path.into()
                    } else {
                        format!(".{}{path}", std::path::MAIN_SEPARATOR)
                    },
                    arguments: args,
                })],
                redirections: Vec::new(),
            })],
        },
        &snapshot,
    )?;
    match script.statements.as_mut_slice() {
        [Statement::Pipeline(Pipeline { stages, .. })] => match stages.as_mut_slice() {
            [Stage::ScriptFile { entry, .. }] => *entry = true,
            _ => return Err(Unsupported::new("-File requires a .ps1 script")),
        },
        _ => return Err(Unsupported::new("-File requires a .ps1 script")),
    }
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
