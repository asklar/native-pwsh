// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use std::collections::BTreeMap;

pub fn spec(name: &str) -> Option<CommandSpec> {
    use ParameterKind::{Switch, Value};
    match name {
        "set-item" => Some(CommandSpec {
            parameters: &[
                ("path", Value),
                ("literalpath", Value),
                ("value", Value),
                ("force", Switch),
                ("passthru", Switch),
            ],
            max_positionals: 2,
        }),
        "clear-item" => Some(CommandSpec {
            parameters: &[("path", Value), ("literalpath", Value), ("force", Switch)],
            max_positionals: 1,
        }),
        _ => None,
    }
}

pub(crate) fn path_name(path: &str) -> Option<&str> {
    path.get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("env:"))?;
    Some(path[4..].trim_start_matches(['\\', '/']))
}

fn source(args: &BoundArgs) -> Option<&Value> {
    args.get("literalpath")
        .or_else(|| args.get("path"))
        .or_else(|| args.positional.first())
}

fn paths(args: &BoundArgs) -> Result<Vec<&str>, EngineError> {
    if args.get("path").is_some() && args.get("literalpath").is_some()
        || (args.get("path").is_some() || args.get("literalpath").is_some())
            && !args.positional.is_empty()
    {
        return Err(EngineError::new(
            "environment path specified more than once",
        ));
    }
    let value = source(args).ok_or_else(|| EngineError::new("environment path is required"))?;
    let values = match value {
        Value::Array(values) => values.as_slice(),
        value => std::slice::from_ref(value),
    };
    if values.is_empty() {
        return Err(EngineError::new("environment path array is empty"));
    }
    values
        .iter()
        .map(|value| {
            let Value::String(path) = value else {
                return Err(EngineError::new("environment path must be a string"));
            };
            let name = path_name(path).ok_or_else(|| {
                EngineError::new("mixed environment and filesystem providers require pwsh")
            })?;
            if name.contains(['\\', '/', '=', '\0']) {
                return Err(EngineError::new(
                    "environment provider supports a single variable name",
                ));
            }
            Ok(name)
        })
        .collect()
}

pub(crate) fn handles(args: &BoundArgs) -> bool {
    match source(args) {
        Some(Value::String(path)) => path_name(path).is_some(),
        Some(Value::Array(values)) => values
            .iter()
            .any(|value| matches!(value, Value::String(path) if path_name(path).is_some())),
        _ => false,
    }
}

pub(crate) fn mutates(name: &str) -> bool {
    matches!(name, "set-item" | "new-item" | "clear-item" | "remove-item")
}

pub(crate) fn validate(name: &str, args: &BoundArgs, context: &Context) -> Result<(), EngineError> {
    let paths = paths(args)?;
    if paths.len() > context.limits.max_values || paths.len() > context.limits.max_steps {
        return Err(EngineError::new("environment path count limit exceeded"));
    }
    let names = context.environment.keys().try_fold(0usize, |total, name| {
        total
            .checked_add(name.len())
            .ok_or_else(|| EngineError::new("environment name size overflow"))
    })?;
    let work = paths.iter().try_fold(0usize, |total, path| {
        total
            .checked_add((path.len().saturating_add(1)).saturating_mul(names.saturating_add(1)))
            .filter(|total| *total <= context.limits.max_steps)
            .ok_or_else(|| EngineError::new("environment matching step limit exceeded"))
    })?;
    let _ = work;
    let allowed: &[&str] = match name {
        "get-childitem" => &["path", "literalpath", "name", "force", "recurse"],
        "get-item" => &["path", "literalpath", "force"],
        "test-path" => &["path", "literalpath", "pathtype"],
        "set-item" => &["path", "literalpath", "value", "force", "passthru"],
        "new-item" => &["path", "value", "force"],
        "clear-item" => &["path", "literalpath", "force"],
        "remove-item" => &["path", "literalpath", "force", "recurse"],
        _ => {
            return Err(EngineError::new(
                "command is not supported by the native environment provider",
            ))
        }
    };
    if args
        .named
        .keys()
        .any(|name| !allowed.contains(&name.as_str()))
        || args.positional.len() > if name == "set-item" { 2 } else { 1 }
    {
        return Err(EngineError::new(
            "unsupported environment provider parameter",
        ));
    }
    for key in ["name", "force", "recurse", "passthru"] {
        if args
            .get(key)
            .is_some_and(|value| !matches!(value, Value::Bool(_)))
        {
            return Err(EngineError::new("environment switch must be Boolean"));
        }
    }
    if let Some(kind) = args.get("pathtype") {
        if !matches!(kind, Value::String(kind) if ["any","leaf","container"].iter().any(|known| kind.eq_ignore_ascii_case(known)))
        {
            return Err(EngineError::new("unsupported environment PathType"));
        }
    }
    if name == "get-item" && paths.iter().any(|path| path.is_empty()) {
        return Err(EngineError::new(
            "Get-Item on the Env: root collection is not qualified; use Get-ChildItem Env:",
        ));
    }
    if mutates(name) {
        if paths.iter().any(|path| path.is_empty()) {
            return Err(EngineError::new(
                "cannot mutate the environment provider root",
            ));
        }
        if name == "new-item" && matches!(args.get("value"), None | Some(Value::Null)) {
            return Err(EngineError::new(
                "New-Item on Env: requires an explicit non-null value",
            ));
        }
        if name == "new-item"
            && paths
                .iter()
                .any(|path| super::filesystem::has_provider_wildcards(path))
        {
            return Err(EngineError::new(
                "wildcard New-Item environment paths require pwsh",
            ));
        }
    }
    if let Some(value) = args.get("value").or_else(|| args.positional.get(1)) {
        if !matches!(
            value,
            Value::String(_) | Value::Null | Value::Int32(_) | Value::Int(_) | Value::Bool(_)
        ) {
            return Err(EngineError::new(
                "environment values require strings or primitive scalars",
            ));
        }
        if !matches!(value, Value::Null) && value.text()?.contains('\0') {
            return Err(EngineError::new("environment value contains NUL"));
        }
    } else if name == "set-item" {
        return Err(EngineError::new(
            "Set-Item requires an explicit environment value",
        ));
    }
    Ok(())
}

fn entry(name: &str, value: &str) -> Value {
    Value::Object(NativeObject::new(
        ObjectKind::Environment,
        BTreeMap::from([
            ("Name".into(), Value::String(name.into())),
            ("Value".into(), Value::String(value.into())),
        ]),
    ))
}

pub fn execute(
    name: &str,
    args: &BoundArgs,
    context: &mut Context,
) -> Result<CommandOutput, EngineError> {
    validate(name, args, context)?;
    let paths = paths(args)?;
    let mut output = CommandOutput::default();
    let mut budget = 0usize;
    for pattern in paths {
        context.check_cancelled()?;
        let literal = args.get("literalpath").is_some();
        let wildcard = !literal && super::filesystem::has_provider_wildcards(pattern);
        let root = pattern.is_empty();
        let mut keys = Vec::new();
        for key in context.environment.keys() {
            context.check_cancelled()?;
            let key = key
                .to_str()
                .ok_or_else(|| EngineError::new("environment name is not Unicode"))?;
            let matched = root
                || if wildcard {
                    super::filesystem::provider_matches(pattern, key, context)?
                } else if cfg!(windows) {
                    property_name_eq(pattern, key)
                } else {
                    pattern == key
                };
            if matched {
                budget = budget
                    .checked_add(key.len() + std::mem::size_of::<Value>())
                    .filter(|bytes| *bytes <= context.limits.max_output_bytes)
                    .ok_or_else(|| {
                        EngineError::new("environment enumeration byte limit exceeded")
                    })?;
                keys.push(key.to_owned());
            }
        }
        if keys.len() > context.limits.max_values {
            return Err(EngineError::new(
                "environment enumeration count limit exceeded",
            ));
        }
        if !wildcard && !root && keys.len() > 1 {
            return Err(EngineError::new("ambiguous environment variable case"));
        }
        if name == "test-path" {
            let exists = root || !keys.is_empty();
            let kind = args.get("pathtype").and_then(|value| {
                if let Value::String(value) = value {
                    Some(value.as_str())
                } else {
                    None
                }
            });
            let matches_kind = match kind.map(str::to_ascii_lowercase).as_deref() {
                Some("container") => root,
                Some("leaf") => !root,
                _ => true,
            };
            output.values.push(Value::Bool(exists && matches_kind));
            continue;
        }
        if name == "new-item" {
            if !keys.is_empty() && !args.flag("force") {
                output.error_records.push(NativeErrorRecord::new(
                    "New-Item",
                    format!("The item at path '{pattern}' already exists."),
                ));
                continue;
            }
            keys = vec![pattern.to_owned()];
        } else if name == "set-item" && !wildcard && !root {
            keys = vec![pattern.to_owned()];
        } else if keys.is_empty() && !wildcard && !root {
            let path = if name == "get-childitem" {
                pattern.to_owned()
            } else {
                format!("Env:\\{pattern}")
            };
            output.error_records.push(NativeErrorRecord::new(
                super::display_name(name),
                format!("Cannot find path '{path}' because it does not exist."),
            ));
        }
        if root || wildcard {
            let ordering = super::filesystem::ordering_keys(&keys, context)?;
            let mut indices: Vec<_> = (0..keys.len()).collect();
            indices.sort_by(|left, right| ordering[*left].cmp(&ordering[*right]));
            keys = indices
                .into_iter()
                .map(|index| keys[index].clone())
                .collect();
        }
        for key in keys {
            context.check_cancelled()?;
            match name {
                "get-childitem" | "get-item" => {
                    let shown = key.as_str();
                    let value = context
                        .env(&key)
                        .and_then(|value| value.to_str())
                        .ok_or_else(|| EngineError::new("environment value is not Unicode"))?;
                    budget = budget
                        .checked_add(value.len() + key.len() + 256)
                        .filter(|bytes| *bytes <= context.limits.max_output_bytes)
                        .ok_or_else(|| {
                            EngineError::new("environment output byte limit exceeded")
                        })?;
                    output.values.push(if args.flag("name") {
                        Value::String(shown.into())
                    } else {
                        entry(shown, value)
                    });
                }
                "remove-item" | "clear-item" => context.set_env(&key, None),
                "set-item" | "new-item" => {
                    let value = args.get("value").or_else(|| args.positional.get(1));
                    let value = match value {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(value.text()?),
                    };
                    context.set_env(&key, value.as_ref().map(Into::into));
                    if (name == "new-item" || args.flag("passthru")) && value.is_some() {
                        output.values.push(entry(&key, value.as_deref().unwrap()));
                    }
                }
                _ => unreachable!(),
            }
            if output.values.len() > context.limits.max_values {
                return Err(EngineError::new("environment output count limit exceeded"));
            }
        }
    }
    Ok(output)
}
