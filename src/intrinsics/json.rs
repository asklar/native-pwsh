// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;

const TO_PARAMETERS: &[(&str, ParameterKind)] = &[
    ("inputobject", ParameterKind::Value),
    ("compress", ParameterKind::Switch),
    ("depth", ParameterKind::Value),
];
const FROM_PARAMETERS: &[(&str, ParameterKind)] = &[
    ("inputobject", ParameterKind::Value),
    ("noenumerate", ParameterKind::Switch),
    ("depth", ParameterKind::Value),
];
const MAX_BYTES: usize = 256 * 1024;
const MAX_NODES: usize = 4096;

pub fn spec(name: &str) -> Option<CommandSpec> {
    Some(CommandSpec {
        parameters: match name {
            "convertto-json" => TO_PARAMETERS,
            "convertfrom-json" => FROM_PARAMETERS,
            _ => return None,
        },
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

/// Only closed, bounded inputs are admitted. The same pure conversion supplies
/// frontend value proofs; execution never uses a classifier process or fallback.
pub fn prove(command: &Command, input: Option<&Value>) -> Result<Vec<Value>, Unsupported> {
    let mut args = BoundArgs::default();
    let mut arguments = command.arguments.iter();
    while let Some(arg) = arguments.next() {
        match arg {
            Argument::Positional(expr) => args.positional.push(
                constant(expr)
                    .ok_or_else(|| Unsupported::new("JSON input must be statically proven"))?,
            ),
            Argument::Named(name, value) => {
                args.named.insert(
                    name.to_ascii_lowercase(),
                    match value {
                        Some(expr) => constant(expr).ok_or_else(|| {
                            Unsupported::new("JSON parameters must be statically proven")
                        })?,
                        None => {
                            let command_name = crate::intrinsics::canonical(&command.name);
                            let spec = spec(&command_name)
                                .ok_or_else(|| Unsupported::new("not a JSON command"))?;
                            if spec.parameters.iter().any(|(key, kind)| {
                                key.eq_ignore_ascii_case(name)
                                    && matches!(kind, ParameterKind::Value)
                            }) {
                                let Some(Argument::Positional(expr)) = arguments.next() else {
                                    return Err(Unsupported::new("missing JSON parameter value"));
                                };
                                constant(expr).ok_or_else(|| {
                                    Unsupported::new("JSON parameter must be statically proven")
                                })?
                            } else {
                                Value::Bool(true)
                            }
                        }
                    },
                );
            }
        }
    }
    let rows = match input {
        Some(Value::Array(values)) => values.as_slice(),
        Some(Value::NoOutput) | None => &[],
        Some(value) => std::slice::from_ref(value),
    };
    if input.is_some() && (args.get("inputobject").is_some() || !args.positional.is_empty()) {
        return Err(Unsupported::new(
            "JSON explicit InputObject with pipeline input requires pwsh binding",
        ));
    }
    if input.is_none() && args.get("inputobject").is_none() && args.positional.is_empty() {
        return Err(Unsupported::new("missing JSON InputObject"));
    }
    convert(
        &crate::intrinsics::canonical(&command.name),
        &args,
        rows,
        None,
    )
    .map_err(|error| Unsupported::new(error.message))
}

pub fn execute(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: &mut Context,
) -> Result<CommandOutput, EngineError> {
    Ok(CommandOutput {
        values: convert(name, args, input, Some(context))?,
        ..Default::default()
    })
}

fn error(message: &str) -> EngineError {
    EngineError::new(message)
}

fn depth(args: &BoundArgs, default: usize, maximum: i64) -> Result<usize, EngineError> {
    match args.get("depth") {
        None => Ok(default),
        Some(Value::Int(value)) if (0..=maximum).contains(value) => Ok(*value as usize),
        _ => Err(error("JSON depth must be a supported constant integer")),
    }
}

fn convert(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: Option<&Context>,
) -> Result<Vec<Value>, EngineError> {
    if let Some(context) = context {
        context.check_cancelled()?;
    }
    let explicit = args.get("inputobject").or_else(|| args.positional.first());
    if name == "convertto-json" {
        let value = match explicit {
            Some(value) => value.clone(),
            None => match input {
                [] => return Ok(Vec::new()),
                [value] => value.clone(),
                values => Value::Array(values.to_vec()),
            },
        };
        let mut nodes = 0;
        check(&value, 0, &mut nodes)?;
        let mut text = String::new();
        write_json(
            &value,
            0,
            depth(args, 2, 100)?,
            args.flag("compress"),
            &mut text,
            context,
        )?;
        Ok(vec![Value::String(text)])
    } else {
        let source = match explicit {
            Some(value) => std::slice::from_ref(value),
            None => input,
        };
        if source.is_empty() {
            return Ok(Vec::new());
        }
        // Multi-record strings may be separate JSON documents or one joined
        // document in PowerShell. Defer that binding policy, rather than guess.
        let [Value::String(text)] = source else {
            return Err(error("ConvertFrom-Json requires one proven string"));
        };
        if text.is_empty() || text.len() > MAX_BYTES {
            return Err(error("JSON empty input or input proof byte limit"));
        }
        let Parsed(value) = serde_json::from_str(text)
            .map_err(|_| error("JSON syntax, keys, dates or numbers require pwsh"))?;
        if let Some(context) = context {
            context.check_cancelled()?;
        }
        let mut nodes = 0;
        let actual_depth = check(&value, 0, &mut nodes)?;
        let requested_depth = depth(args, 1024, 1024)?;
        if requested_depth == 0 || actual_depth > requested_depth {
            return Err(error("JSON input exceeds requested depth"));
        }
        Ok(match value {
            Value::Array(values) if !args.flag("noenumerate") => values,
            value => vec![value],
        })
    }
}

fn check(value: &Value, level: usize, nodes: &mut usize) -> Result<usize, EngineError> {
    *nodes += 1;
    if level > 32 || *nodes > MAX_NODES {
        return Err(error("JSON nesting or node proof limit"));
    }
    let mut deepest = if matches!(value, Value::Array(_) | Value::Record(_) | Value::Object(_)) {
        level + 1
    } else {
        level
    };
    match value {
        Value::Array(values) => {
            for value in values {
                deepest = deepest.max(check(value, level + 1, nodes)?);
            }
        }
        Value::Record(fields) if fields.len() <= 1 => {
            for value in fields.values() {
                deepest = deepest.max(check(value, level + 1, nodes)?);
            }
        }
        Value::Object(object)
            if object.kind == ObjectKind::Selected
                && matches!(
                    object.display,
                    Some(ObjectDisplay::Json { .. } | ObjectDisplay::Selected { .. })
                ) =>
        {
            for value in object.fields.values() {
                deepest = deepest.max(check(value, level + 1, nodes)?);
            }
        }
        Value::Null | Value::Bool(_) | Value::Int(_) => {}
        Value::String(text) if text.len() <= MAX_BYTES => {}
        _ => {
            return Err(error(
                "JSON adaptation or unordered multi-key hashtable requires pwsh",
            ))
        }
    }
    Ok(deepest)
}

struct Parsed(Value);

impl<'de> Deserialize<'de> for Parsed {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JsonVisitor;
        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = Parsed;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("qualified JSON")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Parsed, E> {
                Ok(Parsed(Value::Null))
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Parsed, E> {
                Ok(Parsed(Value::Bool(value)))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Parsed, E> {
                Ok(Parsed(Value::Int(value)))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Parsed, E> {
                i64::try_from(value)
                    .map(|value| Parsed(Value::Int(value)))
                    .map_err(E::custom)
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Parsed, E> {
                let bytes = value.as_bytes();
                if (bytes.len() >= 5
                    && bytes[..4].iter().all(u8::is_ascii_digit)
                    && bytes[4] == b'-')
                    || value.starts_with("/Date(")
                {
                    return Err(E::custom("date-shaped string"));
                }
                Ok(Parsed(Value::String(value.into())))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Parsed, A::Error> {
                let mut values = Vec::new();
                while let Some(Parsed(value)) = seq.next_element()? {
                    if values.len() >= MAX_NODES {
                        return Err(de::Error::custom("node limit"));
                    }
                    values.push(value);
                }
                Ok(Parsed(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Parsed, A::Error> {
                let mut fields = BTreeMap::new();
                let mut property_order: Vec<String> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key.is_empty()
                        || !key.is_ascii()
                        || property_order.len() >= MAX_NODES
                        || property_order
                            .iter()
                            .any(|old| old.eq_ignore_ascii_case(&key))
                    {
                        return Err(de::Error::custom(
                            "empty, duplicate, non-ASCII or case-colliding key",
                        ));
                    }
                    let Parsed(value) = map.next_value()?;
                    property_order.push(key.clone());
                    fields.insert(key, value);
                }
                Ok(Parsed(Value::Object(
                    NativeObject::new(ObjectKind::Selected, fields)
                        .with_display(ObjectDisplay::Json { property_order }),
                )))
            }
        }
        deserializer.deserialize_any(JsonVisitor)
    }
}

fn quoted(text: &str) -> Result<String, EngineError> {
    serde_json::to_string(text)
        .map(|text| {
            text.replace('\u{85}', "\\u0085")
                .replace('\u{2028}', "\\u2028")
                .replace('\u{2029}', "\\u2029")
        })
        .map_err(|error| EngineError::new(error.to_string()))
}

fn write_json(
    value: &Value,
    level: usize,
    depth: usize,
    compress: bool,
    out: &mut String,
    context: Option<&Context>,
) -> Result<(), EngineError> {
    if let Some(context) = context {
        context.check_cancelled()?;
    }
    let fields;
    let items: Vec<(Option<&str>, &Value)> = match value {
        Value::Array(values) => values.iter().map(|value| (None, value)).collect(),
        Value::Record(values) => values
            .iter()
            .map(|(key, value)| (Some(key.as_str()), value))
            .collect(),
        Value::Object(object) => {
            let Some(
                ObjectDisplay::Json { property_order } | ObjectDisplay::Selected { property_order },
            ) = &object.display
            else {
                return Err(error("missing JSON property order"));
            };
            fields = property_order
                .iter()
                .map(|key| (Some(key.as_str()), &object.fields[key]))
                .collect::<Vec<_>>();
            fields
        }
        value => {
            out.push_str(&match value {
                Value::Null => "null".into(),
                Value::Bool(value) => value.to_string(),
                Value::Int(value) => value.to_string(),
                Value::String(value) => quoted(value)?,
                _ => return Err(error("unsupported JSON scalar")),
            });
            if out.len() > MAX_BYTES {
                return Err(error("JSON output proof byte limit"));
            }
            return Ok(());
        }
    };
    if level > depth {
        return Err(error("JSON depth truncation and warnings require pwsh"));
    }
    let array = matches!(value, Value::Array(_));
    out.push(if array { '[' } else { '{' });
    for (index, (key, value)) in items.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        if !compress {
            out.push_str(if cfg!(windows) { "\r\n" } else { "\n" });
            out.push_str(&"  ".repeat(level + 1));
        }
        if let Some(key) = key {
            out.push_str(&quoted(key)?);
            out.push(':');
            if !compress {
                out.push(' ');
            }
        }
        write_json(value, level + 1, depth, compress, out, context)?;
    }
    if !items.is_empty() && !compress {
        out.push_str(if cfg!(windows) { "\r\n" } else { "\n" });
        out.push_str(&"  ".repeat(level));
    }
    out.push(if array { ']' } else { '}' });
    if out.len() > MAX_BYTES {
        return Err(error("JSON output proof byte limit"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_command(text: &str) -> Command {
        Command {
            name: "convertfrom-json".into(),
            arguments: vec![Argument::Positional(Expr::Literal(Value::String(
                text.into(),
            )))],
        }
    }

    #[test]
    fn rejects_lossy_keys_numbers_and_dates_including_nested_values() {
        for text in [
            r#"{"a":1,"a":2}"#,
            r#"{"a":1,"A":2}"#,
            r#"{"":1}"#,
            r#"{"雪":1}"#,
            r#"[{"v":1.0}]"#,
            "1e2",
            "-0",
            "9223372036854775808",
            r#"{"d":"2026-01-01T00:00:00Z"}"#,
            r#""/Date(0)/""#,
            r#"{"broken":"#,
        ] {
            assert!(prove(&parse_command(text), None).is_err(), "{text}");
        }
    }

    #[test]
    fn preserves_property_order_and_distinguishes_objects_from_hashtables() {
        let values = prove(&parse_command(r#"{"z":7,"a":{"b":true}}"#), None).unwrap();
        let [Value::Object(object)] = values.as_slice() else {
            panic!("PSCustomObject required")
        };
        assert_eq!(
            object.display,
            Some(ObjectDisplay::Json {
                property_order: vec!["z".into(), "a".into()]
            })
        );
        let args = BoundArgs {
            positional: values,
            ..Default::default()
        };
        let result = convert("convertto-json", &args, &[], None).unwrap();
        assert!(
            matches!(&result[0], Value::String(text) if text.find("\"z\"") < text.find("\"a\""))
        );
    }

    #[test]
    fn input_and_output_proofs_enforce_resource_bounds() {
        let text = format!("[{}]", "0,".repeat(MAX_NODES) + "0");
        assert!(prove(&parse_command(&text), None).is_err());
        let text = format!("{}0{}", "[".repeat(34), "]".repeat(34));
        assert!(prove(&parse_command(&text), None).is_err());
        let text = format!("\"{}\"", "x".repeat(MAX_BYTES));
        assert!(prove(&parse_command(&text), None).is_err());
        let args = BoundArgs {
            positional: vec![Value::String("\0".repeat(MAX_BYTES / 2))],
            ..Default::default()
        };
        assert!(convert("convertto-json", &args, &[], None).is_err());
    }

    #[test]
    fn cancellation_and_missing_input_cannot_be_ignored() {
        let mut context = Context::current().unwrap();
        context
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(execute(
            "convertfrom-json",
            &BoundArgs {
                positional: vec![Value::String("7".into())],
                ..Default::default()
            },
            &[],
            &mut context
        )
        .is_err());
        assert!(prove(
            &Command {
                name: "convertto-json".into(),
                arguments: vec![]
            },
            None
        )
        .is_err());
        assert!(prove(
            &Command {
                name: "convertto-json".into(),
                arguments: vec![]
            },
            Some(&Value::Array(vec![]))
        )
        .unwrap()
        .is_empty());
    }
}
