// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;

const TO_PARAMETERS: &[(&str, ParameterKind)] = &[
    ("inputobject", ParameterKind::Value),
    ("compress", ParameterKind::Switch),
    ("depth", ParameterKind::Value),
];
const FROM_PARAMETERS: &[(&str, ParameterKind)] = &[
    ("inputobject", ParameterKind::Value),
    ("noenumerate", ParameterKind::Switch),
];

pub fn spec(name: &str) -> Option<CommandSpec> {
    let parameters = match name {
        "convertto-json" => TO_PARAMETERS,
        "convertfrom-json" => FROM_PARAMETERS,
        _ => return None,
    };
    Some(CommandSpec {
        parameters,
        max_positionals: 1,
    })
}

fn constant(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Literal(value) => Some(value.clone()),
        Expr::Array(values) => values
            .iter()
            .map(constant)
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        _ => None,
    }
}

fn input_expression(command: &Command) -> Option<&Expr> {
    command.arguments.iter().find_map(|arg| match arg {
        Argument::Positional(expr) => Some(expr),
        Argument::Named(name, Some(expr)) if name.eq_ignore_ascii_case("inputobject") => Some(expr),
        _ => None,
    })
}

/// This prototype admits constant scalar/array JSON only; records, dates and
/// numeric promotion must not be discovered as unsupported after execution.
pub fn validate(command: &Command) -> Result<(), Unsupported> {
    let value = input_expression(command)
        .and_then(constant)
        .ok_or_else(|| Unsupported::new("JSON currently requires constant scalar/array input"))?;
    let name = crate::intrinsics::canonical(&command.name);
    if name == "convertto-json" {
        if command.arguments.iter().any(|arg| {
            matches!(arg,
                Argument::Named(name, value) if name.eq_ignore_ascii_case("depth")
                    && !matches!(value, Some(Expr::Literal(Value::Int(2..=100))))
            )
        }) {
            return Err(Unsupported::new(
                "JSON depth must be a constant between 2 and 100",
            ));
        }
        if !command.arguments.iter().any(|arg| {
            matches!(arg,
                Argument::Named(name, None | Some(Expr::Literal(Value::Bool(true))))
                    if name.eq_ignore_ascii_case("compress")
            )
        }) {
            return Err(Unsupported::new("JSON output currently requires -Compress"));
        }
        to_json(&value).map_err(|error| Unsupported::new(error.message))?;
        if nesting(&value) > 1 {
            return Err(Unsupported::new(
                "nested JSON collections require depth compatibility",
            ));
        }
    } else {
        let Value::String(text) = value else {
            return Err(Unsupported::new("JSON input must be a constant string"));
        };
        let parsed: serde_json::Value = serde_json::from_str(&text)
            .map_err(|_| Unsupported::new("delegate JSON parse errors to pwsh"))?;
        from_json(parsed).map_err(|error| Unsupported::new(error.message))?;
    }
    Ok(())
}

fn nesting(value: &Value) -> usize {
    if let Value::Array(values) = value {
        1 + values.iter().map(nesting).max().unwrap_or(0)
    } else {
        0
    }
}

pub fn execute(
    name: &str,
    arguments: &BoundArgs,
    _input: &[Value],
    _context: &mut Context,
) -> Result<CommandOutput, EngineError> {
    let value = arguments
        .get("inputobject")
        .or_else(|| arguments.positional.first())
        .ok_or_else(|| EngineError::new("JSON input is missing"))?;
    let values = if name == "convertto-json" {
        let value = to_json(value)?;
        let text =
            serde_json::to_string(&value).map_err(|error| EngineError::new(error.to_string()))?;
        vec![Value::String(text)]
    } else {
        let text = value.text()?;
        let value = serde_json::from_str(&text)
            .map_err(|error| EngineError::new(format!("Invalid JSON: {error}")))?;
        match from_json(value)? {
            Value::Array(values) if !arguments.flag("noenumerate") => values,
            value => vec![value],
        }
    };
    Ok(CommandOutput {
        values,
        ..Default::default()
    })
}

fn to_json(value: &Value) -> Result<serde_json::Value, EngineError> {
    match value {
        Value::Null => Ok(serde_json::Value::Null),
        Value::Bool(value) => Ok((*value).into()),
        Value::Int(value) => Ok((*value).into()),
        Value::String(value) => Ok(value.clone().into()),
        Value::Array(values) => values
            .iter()
            .map(to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        _ => Err(EngineError::new(
            "JSON records and object adaptation are not supported",
        )),
    }
}

fn from_json(value: serde_json::Value) -> Result<Value, EngineError> {
    match value {
        serde_json::Value::Null => Ok(Value::Null),
        serde_json::Value::Bool(value) => Ok(Value::Bool(value)),
        serde_json::Value::Number(value) => value
            .as_i64()
            .map(Value::Int)
            .ok_or_else(|| EngineError::new("JSON number requires unsupported numeric semantics")),
        serde_json::Value::String(value) => {
            let bytes = value.as_bytes();
            if bytes.len() >= 5 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[4] == b'-' {
                return Err(EngineError::new(
                    "JSON date-shaped strings require pwsh date handling",
                ));
            }
            Ok(Value::String(value))
        }
        serde_json::Value::Array(values) => values
            .into_iter()
            .map(from_json)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        serde_json::Value::Object(_) => Err(EngineError::new(
            "JSON object key/order semantics are not supported",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_objects_and_date_conversion_before_execution() {
        for text in [r#"{"a":1}"#, r#""2026-01-01T00:00:00Z""#] {
            let command = Command {
                name: "ConvertFrom-Json".into(),
                arguments: vec![Argument::Positional(Expr::Literal(Value::String(
                    text.into(),
                )))],
            };
            assert!(validate(&command).is_err());
        }
    }

    #[test]
    fn preserves_array_null_and_boolean_values() {
        let mut context = Context::current().unwrap();
        let args = BoundArgs {
            positional: vec![Value::String("[null,true,7]".into())],
            ..Default::default()
        };
        let result = execute("convertfrom-json", &args, &[], &mut context).unwrap();
        assert_eq!(
            result.values,
            vec![Value::Null, Value::Bool(true), Value::Int(7)]
        );
    }
}
