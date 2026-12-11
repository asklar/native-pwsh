// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use chrono::{Datelike, Local, Offset, TimeZone, Timelike, Utc};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::fmt;

const TO_PARAMETERS: &[(&str, ParameterKind)] = &[
    ("inputobject", ParameterKind::Value),
    ("compress", ParameterKind::Switch),
    ("depth", ParameterKind::Value),
    ("asarray", ParameterKind::Switch),
    ("enumsasstrings", ParameterKind::Switch),
    ("escapehandling", ParameterKind::Value),
];
const FROM_PARAMETERS: &[(&str, ParameterKind)] = &[
    ("inputobject", ParameterKind::Value),
    ("noenumerate", ParameterKind::Switch),
    ("depth", ParameterKind::Value),
    ("ashashtable", ParameterKind::Switch),
    ("datekind", ParameterKind::Value),
];
const MAX_BYTES: usize = 256 * 1024;
const MAX_NODES: usize = 4096;

pub(crate) fn supports_runtime_member(name: &str) -> bool {
    // Unknown JSON receivers must not leak CLR methods, indexers, Enum or
    // TimeSpan objects through a data-only member proof.
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "psobject"
            | "psbase"
            | "psadapted"
            | "psextended"
            | "pstypenames"
            | "gettype"
            | "tostring"
            | "getenumerator"
            | "clone"
            | "containskey"
            | "containsvalue"
            | "equals"
            | "gethashcode"
            | "compareto"
            | "substring"
            | "replace"
            | "split"
            | "trim"
            | "toupper"
            | "tolower"
            | "startswith"
            | "endswith"
            | "indexof"
            | "add"
            | "remove"
            | "clear"
            | "chars"
            | "kind"
            | "dayofweek"
            | "timeofday"
            | "offset"
            | "syncroot"
            | "ispoweroftwo"
            | "totaloffsetminutes"
            | "item"
            | "comparer"
            | "equalitycomparer"
            | "psstandardmembers"
            | "adddays"
            | "addhours"
            | "addmicroseconds"
            | "addmilliseconds"
            | "addminutes"
            | "addmonths"
            | "address"
            | "addseconds"
            | "addticks"
            | "addyears"
            | "contains"
            | "copyto"
            | "deconstruct"
            | "enumeraterunes"
            | "equalsexact"
            | "get"
            | "getbitlength"
            | "getbytecount"
            | "getdatetimeformats"
            | "getlength"
            | "getlonglength"
            | "getlowerbound"
            | "getobjectdata"
            | "getpinnablereference"
            | "gettypecode"
            | "getupperbound"
            | "getvalue"
            | "indexofany"
            | "initialize"
            | "insert"
            | "isdaylightsavingtime"
            | "isnormalized"
            | "lastindexof"
            | "lastindexofany"
            | "normalize"
            | "ondeserialization"
            | "padleft"
            | "padright"
            | "replacelineendings"
            | "set"
            | "setvalue"
            | "subtract"
            | "tobinary"
            | "tobytearray"
            | "tochararray"
            | "tofiletime"
            | "tofiletimeutc"
            | "tolocaltime"
            | "tolongdatestring"
            | "tolongtimestring"
            | "tolowerinvariant"
            | "tolowerordinal"
            | "tooadate"
            | "tooffset"
            | "toshortdatestring"
            | "toshorttimestring"
            | "touniversaltime"
            | "tounixtimemilliseconds"
            | "tounixtimeseconds"
            | "toupperinvariant"
            | "toupperordinal"
            | "trimend"
            | "trimstart"
            | "trycopyto"
            | "tryformat"
            | "trywritebytes"
            | "get_chars"
            | "get_count"
            | "get_date"
            | "get_datetime"
            | "get_day"
            | "get_dayofweek"
            | "get_dayofyear"
            | "get_hour"
            | "get_iseven"
            | "get_isfixedsize"
            | "get_isone"
            | "get_ispoweroftwo"
            | "get_isreadonly"
            | "get_issynchronized"
            | "get_iszero"
            | "get_item"
            | "get_keys"
            | "get_kind"
            | "get_length"
            | "get_localdatetime"
            | "get_longlength"
            | "get_microsecond"
            | "get_millisecond"
            | "get_minute"
            | "get_month"
            | "get_nanosecond"
            | "get_offset"
            | "get_rank"
            | "get_second"
            | "get_sign"
            | "get_syncroot"
            | "get_ticks"
            | "get_timeofday"
            | "get_totaloffsetminutes"
            | "get_utcdatetime"
            | "get_utcticks"
            | "get_values"
            | "get_year"
            | "set_item"
    )
}

pub(crate) fn adapted_scalar_property(value: &Value, name: &str) -> Option<Value> {
    let name = name.to_ascii_lowercase();
    if let Value::Array(values) = value {
        return Some(match name.as_str() {
            "count" | "length" | "longlength" => Value::Int(values.len() as i64),
            "rank" => Value::Int(1),
            "isreadonly" | "issynchronized" => Value::Bool(false),
            "isfixedsize" => Value::Bool(true),
            _ => return None,
        });
    }
    if let Value::Object(object) = value {
        if object.kind == ObjectKind::OrderedHashtable {
            return Some(match name.as_str() {
                "count" => Value::Int(object.fields.len() as i64),
                "keys" | "values" => {
                    let Some(ObjectDisplay::Json { property_order }) = &object.display else {
                        return None;
                    };
                    Value::Array(
                        property_order
                            .iter()
                            .map(|key| {
                                if name == "keys" {
                                    Value::String(key.clone())
                                } else {
                                    object.fields[key].clone()
                                }
                            })
                            .collect(),
                    )
                }
                "isreadonly" | "isfixedsize" | "issynchronized" => Value::Bool(false),
                _ => return None,
            });
        }
    }
    if let Value::BigInt(text) = value {
        return Some(match name.as_str() {
            "sign" => Value::Int(if text == "0" {
                0
            } else if text.starts_with('-') {
                -1
            } else {
                1
            }),
            "iszero" => Value::Bool(text == "0"),
            "isone" => Value::Bool(text == "1"),
            "iseven" => Value::Bool(
                text.as_bytes()
                    .last()
                    .is_some_and(|byte| (byte - b'0').is_multiple_of(2)),
            ),
            _ => return None,
        });
    }
    let Value::DateTime(value) = value else {
        return None;
    };
    let wall = value.wall;
    let ticks = || {
        wall.and_utc().timestamp() * 10_000_000
            + i64::from(wall.nanosecond() / 100)
            + 621_355_968_000_000_000
    };
    Some(match name.as_str() {
        "year" => Value::Int(i64::from(wall.year())),
        "month" => Value::Int(i64::from(wall.month())),
        "day" => Value::Int(i64::from(wall.day())),
        "dayofyear" => Value::Int(i64::from(wall.ordinal())),
        "hour" => Value::Int(i64::from(wall.hour())),
        "minute" => Value::Int(i64::from(wall.minute())),
        "second" => Value::Int(i64::from(wall.second())),
        "millisecond" => Value::Int(i64::from(wall.nanosecond() / 1_000_000)),
        "microsecond" => Value::Int(i64::from(wall.nanosecond() / 1_000 % 1_000)),
        "nanosecond" => Value::Int(i64::from(wall.nanosecond() % 1_000)),
        "ticks" => Value::Int(ticks()),
        "date" => {
            let wall = wall.date().and_hms_opt(0, 0, 0)?;
            let kind = match value.kind {
                DateTimeKind::Offset(_) => DateTimeKind::Unspecified,
                DateTimeKind::Local(_) => DateTimeKind::Local(
                    Local
                        .from_local_datetime(&wall)
                        .latest()?
                        .offset()
                        .fix()
                        .local_minus_utc(),
                ),
                kind => kind,
            };
            Value::DateTime(NativeDateTime { wall, kind })
        }
        "datetime" if !matches!(value.kind, DateTimeKind::Offset(_)) => {
            Value::String(wall.format("%A, %B %-d, %Y %-I:%M:%S %p").to_string())
        }
        "datetime" if matches!(value.kind, DateTimeKind::Offset(_)) => {
            Value::DateTime(NativeDateTime {
                wall,
                kind: DateTimeKind::Unspecified,
            })
        }
        "utcticks" if matches!(value.kind, DateTimeKind::Offset(_)) => {
            let DateTimeKind::Offset(offset) = value.kind else {
                unreachable!()
            };
            Value::Int(ticks() - i64::from(offset) * 10_000_000)
        }
        "utcdatetime" | "localdatetime" if matches!(value.kind, DateTimeKind::Offset(_)) => {
            let DateTimeKind::Offset(offset) = value.kind else {
                unreachable!()
            };
            let utc = wall.checked_sub_signed(chrono::Duration::seconds(i64::from(offset)))?;
            if name == "utcdatetime" {
                Value::DateTime(NativeDateTime {
                    wall: utc,
                    kind: DateTimeKind::Utc,
                })
            } else {
                let local = Utc.from_utc_datetime(&utc).with_timezone(&Local);
                Value::DateTime(NativeDateTime {
                    wall: local.naive_local(),
                    kind: DateTimeKind::Local(local.offset().fix().local_minus_utc()),
                })
            }
        }
        _ => return None,
    })
}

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
    let mut truncated = false;
    let values = convert_inner(name, args, input, Some(context), &mut truncated)?;
    Ok(CommandOutput {
        values,
        warnings: if truncated {
            vec![format!(
                "Resulting JSON is truncated as serialization has exceeded the set depth of {}.",
                depth(args, 2, 100)?
            )]
        } else {
            Vec::new()
        },
        ..Default::default()
    })
}

fn error(message: &str) -> EngineError {
    EngineError::new(message)
}

fn depth(args: &BoundArgs, default: usize, maximum: i64) -> Result<usize, EngineError> {
    match args.get("depth") {
        None => Ok(default),
        Some(value)
            if value
                .as_integer()
                .is_some_and(|value| (0..=maximum).contains(&value)) =>
        {
            Ok(value.as_integer().unwrap() as usize)
        }
        _ => Err(error("JSON depth must be a supported constant integer")),
    }
}

fn date_kind(args: &BoundArgs) -> Result<&str, EngineError> {
    match args.get("datekind") {
        None => Ok("default"),
        Some(Value::String(kind))
            if ["default", "utc", "local", "offset", "string"]
                .iter()
                .any(|name| name.eq_ignore_ascii_case(kind)) =>
        {
            Ok(kind)
        }
        _ => Err(error("Invalid JSON DateKind")),
    }
}

fn convert(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: Option<&Context>,
) -> Result<Vec<Value>, EngineError> {
    convert_inner(name, args, input, context, &mut false)
}

fn convert_inner(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: Option<&Context>,
    truncated: &mut bool,
) -> Result<Vec<Value>, EngineError> {
    if let Some(context) = context {
        context.check_cancelled()?;
    }
    let explicit = args.get("inputobject").or_else(|| args.positional.first());
    if name == "convertto-json" {
        let escape = match args.get("escapehandling") {
            None => "default",
            Some(Value::String(value))
                if ["default", "escapenonascii", "escapehtml"]
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(value)) =>
            {
                value
            }
            _ => return Err(error("Invalid JSON EscapeHandling")),
        };
        let mut value = match explicit {
            Some(Value::NoOutput) => Value::Null,
            Some(value) => value.clone(),
            None => match input {
                [] => return Ok(Vec::new()),
                [value] => value.clone(),
                values => Value::Array(values.to_vec()),
            },
        };
        if args.flag("asarray") && (explicit.is_some() || input.len() <= 1) {
            value = Value::Array(vec![value]);
        }
        let mut nodes = 0;
        check(&value, 0, &mut nodes)?;
        let mut text = String::new();
        write_json(
            &value,
            0,
            &JsonOptions {
                depth: depth(args, 2, 100)?,
                compress: args.flag("compress"),
                escape,
                context,
            },
            &mut text,
            truncated,
        )?;
        Ok(vec![Value::String(text)])
    } else {
        if depth(args, 1024, 1024)? == 0 {
            return Err(error("JSON depth must be positive"));
        }
        date_kind(args)?;
        let source = match explicit {
            Some(value) => std::slice::from_ref(value),
            None => input,
        };
        if source.is_empty() {
            return Ok(Vec::new());
        }
        if source.len() > MAX_NODES {
            return Err(error("JSON input row limit"));
        }
        let mut bytes = 0usize;
        let texts = source
            .iter()
            .map(|value| {
                let text = match value {
                    Value::String(text) => std::borrow::Cow::Borrowed(text.as_str()),
                    Value::Bool(_)
                    | Value::Int32(_)
                    | Value::Int(_)
                    | Value::UInt64(_)
                    | Value::Float(_)
                    | Value::BigInt(_) => std::borrow::Cow::Owned(value.text()?),
                    _ => return Err(error("ConvertFrom-Json requires scalar string input")),
                };
                bytes = bytes
                    .checked_add(text.len())
                    .and_then(|bytes| bytes.checked_add(1))
                    .filter(|bytes| *bytes <= MAX_BYTES)
                    .ok_or_else(|| error("JSON input byte limit"))?;
                Ok(text)
            })
            .collect::<Result<Vec<_>, EngineError>>()?;
        let mut remaining = MAX_NODES;
        if texts.len() > 1 {
            let first = texts.iter().find(|text| !text.trim().is_empty());
            if first.is_some_and(|text| {
                serde_json::from_str::<&serde_json::value::RawValue>(text).is_ok()
            }) {
                let mut values = Vec::new();
                for text in texts {
                    values.extend(parse_input(&text, args, context, &mut remaining)?);
                    if values.len() > MAX_NODES {
                        return Err(error("JSON output node limit"));
                    }
                }
                Ok(values)
            } else {
                parse_input(
                    &texts
                        .iter()
                        .map(|text| text.as_ref())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    args,
                    context,
                    &mut remaining,
                )
            }
        } else {
            parse_input(&texts[0], args, context, &mut remaining)
        }
    }
}

fn parse_input(
    text: &str,
    args: &BoundArgs,
    context: Option<&Context>,
    remaining: &mut usize,
) -> Result<Vec<Value>, EngineError> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    if text.len() > MAX_BYTES {
        return Err(error("JSON input byte limit"));
    }
    let date_kind = date_kind(args)?;
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = Parsed {
        as_hashtable: args.flag("ashashtable"),
        date_kind,
        level: 0,
        remaining,
        context,
    }
    .deserialize(&mut deserializer)
    .map_err(|cause| EngineError::new(format!("Invalid JSON: {cause}")))?;
    deserializer
        .end()
        .map_err(|cause| EngineError::new(format!("Invalid JSON: {cause}")))?;
    if let Some(context) = context {
        context.check_cancelled()?;
    }
    let mut nodes = 0;
    let actual_depth = check(&value, 0, &mut nodes)?;
    let requested_depth = depth(args, 1024, 1024)?;
    if requested_depth == 0 || actual_depth > requested_depth {
        return Err(error("JSON input exceeds requested depth"));
    }
    let mut values = match value {
        Value::Array(values) if !args.flag("noenumerate") => values,
        value => vec![value],
    };
    for value in &mut values {
        if let Value::Object(object) = value {
            object.psobject_wrapped = true;
        }
    }
    Ok(values)
}

fn check(value: &Value, level: usize, nodes: &mut usize) -> Result<usize, EngineError> {
    *nodes += 1;
    if level > 32
        || (level == 32 && matches!(value, Value::Array(_) | Value::Record(_) | Value::Object(_)))
        || *nodes > MAX_NODES
    {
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
            if matches!(
                object.kind,
                ObjectKind::Selected | ObjectKind::OrderedHashtable
            ) && matches!(
                object.display,
                Some(ObjectDisplay::Json { .. } | ObjectDisplay::Selected { .. })
            ) =>
        {
            for value in object.fields.values() {
                deepest = deepest.max(check(value, level + 1, nodes)?);
            }
        }
        Value::Null
        | Value::Bool(_)
        | Value::Int(_)
        | Value::Int32(_)
        | Value::UInt64(_)
        | Value::Float(_)
        | Value::BigInt(_)
        | Value::DateTime(_) => {}
        Value::String(text) if text.len() <= MAX_BYTES => {}
        _ => {
            return Err(error(
                "JSON adaptation or unordered multi-key hashtable requires pwsh",
            ))
        }
    }
    Ok(deepest)
}

struct Parsed<'a> {
    as_hashtable: bool,
    date_kind: &'a str,
    level: usize,
    remaining: &'a mut usize,
    context: Option<&'a Context>,
}

impl Parsed<'_> {
    fn child(&mut self) -> Parsed<'_> {
        Parsed {
            as_hashtable: self.as_hashtable,
            date_kind: self.date_kind,
            level: self.level + 1,
            remaining: self.remaining,
            context: self.context,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Parsed<'_> {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        if self.level > 32 || *self.remaining == 0 {
            return Err(de::Error::custom("JSON nesting or node limit"));
        }
        *self.remaining -= 1;
        if let Some(context) = self.context {
            context.check_cancelled().map_err(de::Error::custom)?;
        }
        // Inspect the original number lexeme before serde can round an integer
        // outside u64 to f64. RawValue also keeps ordered maps out of Value's
        // default sorted-map representation.
        let raw = <&serde_json::value::RawValue>::deserialize(deserializer)?;
        let text = raw.get();
        if self.level == 32 && text.starts_with(['[', '{']) {
            return Err(de::Error::custom("JSON container nesting limit"));
        }
        if text.starts_with(|ch: char| ch == '-' || ch.is_ascii_digit()) {
            return if !text.contains(['.', 'e', 'E']) {
                Ok(text
                    .parse::<i64>()
                    .map(Value::Int)
                    .unwrap_or_else(|_| Value::BigInt(text.into())))
            } else {
                let value: f64 = text.parse().map_err(de::Error::custom)?;
                Ok(Value::Float(value))
            };
        }
        struct JsonVisitor<'a>(Parsed<'a>);
        impl<'de> Visitor<'de> for JsonVisitor<'_> {
            type Value = Value;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("qualified JSON")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
                Ok(Value::Bool(value))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
                Ok(Value::Int(value))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
                Ok(i64::try_from(value)
                    .map(Value::Int)
                    .unwrap_or_else(|_| Value::BigInt(value.to_string())))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
                if value.is_finite() {
                    Ok(Value::Float(value))
                } else {
                    Err(E::custom("non-finite JSON number"))
                }
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
                if !self.0.date_kind.eq_ignore_ascii_case("string") {
                    if let Some(value) = parse_date(value, self.0.date_kind) {
                        return Ok(Value::DateTime(value));
                    }
                }
                Ok(Value::String(value.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element_seed(self.0.child())? {
                    if values.len() >= MAX_NODES {
                        return Err(de::Error::custom("node limit"));
                    }
                    values.push(value);
                }
                Ok(Value::Array(values))
            }
            fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Value, A::Error> {
                let mut fields = BTreeMap::new();
                let mut property_order: Vec<String> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if property_order.len() >= MAX_NODES || (!self.0.as_hashtable && key.is_empty())
                    {
                        return Err(de::Error::custom(
                            "empty PSCustomObject key or property limit",
                        ));
                    }
                    if !self.0.as_hashtable
                        && property_order
                            .iter()
                            .any(|old| old != &key && property_name_eq(old, &key))
                    {
                        return Err(de::Error::custom("case-colliding PSCustomObject keys"));
                    }
                    let value = map.next_value_seed(self.0.child())?;
                    property_order.retain(|old| old != &key);
                    property_order.push(key.clone());
                    fields.insert(key, value);
                }
                Ok(Value::Object(
                    NativeObject::new(
                        if self.0.as_hashtable {
                            ObjectKind::OrderedHashtable
                        } else {
                            ObjectKind::Selected
                        },
                        fields,
                    )
                    .with_display(ObjectDisplay::Json { property_order }),
                ))
            }
        }
        serde_json::Deserializer::from_str(text)
            .deserialize_any(JsonVisitor(self))
            .map_err(de::Error::custom)
    }
}

fn parse_date(text: &str, requested: &str) -> Option<NativeDateTime> {
    use std::sync::OnceLock;
    static ISO: OnceLock<regex::Regex> = OnceLock::new();
    static MICROSOFT: OnceLock<regex::Regex> = OnceLock::new();
    let iso = ISO.get_or_init(|| regex::Regex::new(
        r"^([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(\.[0-9]{1,7})?(Z|[+-][0-9]{2}(?::?[0-9]{2})?)?$"
    ).expect("fixed ISO date pattern"));
    let microsoft = MICROSOFT.get_or_init(|| {
        regex::Regex::new(r"^/Date\((-?[0-9]+)([+-][0-9]{4})?\)/$")
            .expect("fixed Microsoft date pattern")
    });
    let requested = requested.to_ascii_lowercase();
    let (wall, source_kind) = if let Some(parts) = iso.captures(text) {
        let fraction = parts.get(2).map_or("", |part| part.as_str());
        let wall = if parts[1].ends_with("T24:00:00")
            && fraction.chars().all(|ch| ch == '.' || ch == '0')
        {
            chrono::NaiveDateTime::parse_from_str(
                &format!("{}T00:00:00", &parts[1][..10]),
                "%Y-%m-%dT%H:%M:%S",
            )
            .ok()?
            .checked_add_signed(chrono::Duration::days(1))?
        } else {
            chrono::NaiveDateTime::parse_from_str(
                &format!("{}{fraction}", &parts[1]),
                "%Y-%m-%dT%H:%M:%S%.f",
            )
            .ok()?
        };
        if !(1..=9999).contains(&wall.year()) || wall.nanosecond() >= 1_000_000_000 {
            return None;
        }
        let zone = parts.get(3).map(|part| part.as_str());
        (
            wall,
            match zone {
                None => DateTimeKind::Unspecified,
                Some("Z") => DateTimeKind::Utc,
                Some(zone) => DateTimeKind::Offset(parse_offset(zone)?),
            },
        )
    } else {
        let parts = microsoft.captures(text)?;
        let instant = chrono::DateTime::from_timestamp_millis(parts[1].parse().ok()?)?;
        if !(1..=9999).contains(&instant.year()) {
            return None;
        }
        if let Some(zone) = parts.get(2) {
            let offset = parse_offset(zone.as_str())?;
            if requested == "offset" {
                (
                    instant
                        .naive_utc()
                        .checked_add_signed(chrono::Duration::seconds(i64::from(offset)))?,
                    DateTimeKind::Offset(offset),
                )
            } else {
                let local = instant.with_timezone(&Local);
                (
                    local.naive_local(),
                    DateTimeKind::Local(local.offset().fix().local_minus_utc()),
                )
            }
        } else {
            (instant.naive_utc(), DateTimeKind::Utc)
        }
    };
    let local_offset = |wall: chrono::NaiveDateTime| {
        Local
            .from_local_datetime(&wall)
            .latest()
            .or_else(|| {
                wall.checked_sub_signed(chrono::Duration::days(1))
                    .and_then(|previous| Local.from_local_datetime(&previous).latest())
            })
            .map(|date| date.offset().fix().local_minus_utc())
    };
    let from_utc = |utc: chrono::NaiveDateTime| {
        let date = Utc.from_utc_datetime(&utc).with_timezone(&Local);
        NativeDateTime {
            wall: date.naive_local(),
            kind: DateTimeKind::Local(date.offset().fix().local_minus_utc()),
        }
    };
    let value = match source_kind {
        DateTimeKind::Unspecified => NativeDateTime {
            wall,
            kind: match requested.as_str() {
                "utc" => DateTimeKind::Utc,
                "local" => DateTimeKind::Local(local_offset(wall)?),
                "offset" => DateTimeKind::Offset(local_offset(wall)?),
                _ => DateTimeKind::Unspecified,
            },
        },
        DateTimeKind::Utc => match requested.as_str() {
            "local" => from_utc(wall),
            "offset" => NativeDateTime {
                wall,
                kind: DateTimeKind::Offset(0),
            },
            _ => NativeDateTime {
                wall,
                kind: DateTimeKind::Utc,
            },
        },
        DateTimeKind::Offset(offset) | DateTimeKind::Local(offset) => {
            let utc = wall.checked_sub_signed(chrono::Duration::seconds(i64::from(offset)))?;
            match requested.as_str() {
                "utc" => NativeDateTime {
                    wall: utc,
                    kind: DateTimeKind::Utc,
                },
                "offset" => NativeDateTime {
                    wall,
                    kind: DateTimeKind::Offset(offset),
                },
                _ => from_utc(utc),
            }
        }
    };
    (1..=9999).contains(&value.wall.year()).then_some(value)
}

fn parse_offset(zone: &str) -> Option<i32> {
    let digits = zone.get(1..)?.replace(':', "");
    let hours: i32 = digits.get(..2)?.parse().ok()?;
    let minutes: i32 = digits
        .get(2..)
        .filter(|part| !part.is_empty())
        .unwrap_or("0")
        .parse()
        .ok()?;
    if hours > 14 || minutes > 59 || (hours == 14 && minutes != 0) {
        return None;
    }
    Some((hours * 3600 + minutes * 60) * if zone.starts_with('-') { -1 } else { 1 })
}

fn date_text(value: &NativeDateTime) -> String {
    let mut text = value.wall.format("%Y-%m-%dT%H:%M:%S").to_string();
    if value.wall.nanosecond() != 0 {
        text.push('.');
        text.push_str(format!("{:09}", value.wall.nanosecond()).trim_end_matches('0'));
    }
    match value.kind {
        DateTimeKind::Unspecified => {}
        DateTimeKind::Utc => text.push('Z'),
        DateTimeKind::Local(offset) | DateTimeKind::Offset(offset) => {
            text.push_str(&format!(
                "{}{:02}:{:02}",
                if offset < 0 { '-' } else { '+' },
                offset.abs() / 3600,
                offset.abs() % 3600 / 60
            ));
        }
    }
    text
}

pub(crate) fn float_text(value: f64, json: bool) -> String {
    if !value.is_finite() {
        return if value.is_nan() {
            "NaN"
        } else if value.is_sign_negative() {
            "-∞"
        } else {
            "∞"
        }
        .into();
    }
    if value == 0.0 && !json {
        return if value.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let scientific = if json {
        format!("{value:e}")
    } else {
        format!("{value:.14e}")
    };
    let (mantissa, exponent) = scientific.split_once('e').expect("float exponent");
    let exponent: i32 = exponent.parse().expect("float exponent");
    let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
    if !(-4..if json { 17 } else { 15 }).contains(&exponent) {
        format!("{mantissa}E{exponent:+03}")
    } else {
        let mut text = if json {
            value.to_string()
        } else {
            scientific
                .parse::<f64>()
                .expect("formatted finite number")
                .to_string()
        };
        if json && !text.contains('.') {
            text.push_str(".0");
        }
        text
    }
}

fn quoted(text: &str, escape: &str) -> Result<String, EngineError> {
    let non_ascii = escape.eq_ignore_ascii_case("escapenonascii");
    let html = escape.eq_ignore_ascii_case("escapehtml");
    let mut output = String::from("\"");
    for ch in text.chars() {
        if (non_ascii && !ch.is_ascii())
            || (html && matches!(ch, '<' | '>' | '&' | '\'' | '"'))
            || matches!(ch, '\u{85}' | '\u{2028}' | '\u{2029}')
            || (ch < '\u{20}' && !matches!(ch, '\u{8}' | '\u{c}' | '\n' | '\r' | '\t'))
        {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                use std::fmt::Write;
                write!(output, "\\u{unit:04x}").expect("String formatting");
            }
        } else {
            match ch {
                '"' => output.push_str("\\\""),
                '\\' => output.push_str("\\\\"),
                '\u{8}' => output.push_str("\\b"),
                '\u{c}' => output.push_str("\\f"),
                '\n' => output.push_str("\\n"),
                '\r' => output.push_str("\\r"),
                '\t' => output.push_str("\\t"),
                _ => output.push(ch),
            }
        }
        if output.len() >= MAX_BYTES {
            return Err(error("JSON escaped string byte limit"));
        }
    }
    output.push('"');
    Ok(output)
}

struct JsonOptions<'a> {
    depth: usize,
    compress: bool,
    escape: &'a str,
    context: Option<&'a Context>,
}

fn write_json(
    value: &Value,
    level: usize,
    options: &JsonOptions<'_>,
    out: &mut String,
    truncated: &mut bool,
) -> Result<(), EngineError> {
    let JsonOptions {
        depth,
        compress,
        escape,
        context,
    } = options;
    if let Some(context) = context {
        context.check_cancelled()?;
    }
    if level > *depth && matches!(value, Value::Array(_) | Value::Record(_) | Value::Object(_)) {
        *truncated = true;
        let text = if let Value::Array(values) = value {
            values
                .iter()
                .map(crate::eval::selected_field_text)
                .collect::<Result<Vec<_>, _>>()?
                .join(" ")
        } else {
            crate::eval::ps_string(value)?
        };
        out.push_str(&quoted(&text, escape)?);
        if out.len() > MAX_BYTES {
            return Err(error("JSON output proof byte limit"));
        }
        return Ok(());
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
                Value::Int32(value) => value.to_string(),
                Value::UInt64(value) => value.to_string(),
                Value::Float(value) if !value.is_finite() => quoted(
                    if value.is_nan() {
                        "NaN"
                    } else if value.is_sign_negative() {
                        "-Infinity"
                    } else {
                        "Infinity"
                    },
                    escape,
                )?,
                Value::Float(value) => float_text(*value, true),
                Value::BigInt(value) => value.clone(),
                Value::DateTime(value) => quoted(&date_text(value), escape)?,
                Value::String(value) => quoted(value, escape)?,
                _ => return Err(error("unsupported JSON scalar")),
            });
            if out.len() > MAX_BYTES {
                return Err(error("JSON output proof byte limit"));
            }
            return Ok(());
        }
    };
    let array = matches!(value, Value::Array(_));
    out.push(if array { '[' } else { '{' });
    for (index, (key, value)) in items.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        if !*compress {
            out.push_str(if cfg!(windows) { "\r\n" } else { "\n" });
            out.push_str(&"  ".repeat(level + 1));
        }
        if let Some(key) = key {
            out.push_str(&quoted(key, escape)?);
            out.push(':');
            if !*compress {
                out.push(' ');
            }
        }
        write_json(value, level + 1, options, out, truncated)?;
    }
    if !items.is_empty() && !*compress {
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
    fn rejects_invalid_object_keys_and_syntax_before_effects() {
        for text in [
            r#"{"a":1,"A":2}"#,
            r#"{"":1}"#,
            r#"{"broken":"#,
            r#"{"ä":1,"Ä":2}"#,
        ] {
            assert!(prove(&parse_command(text), None).is_err(), "{text}");
        }
    }

    #[test]
    fn empty_input_does_not_skip_parameter_validation() {
        let mut command = parse_command("");
        assert!(prove(&command, None).unwrap().is_empty());
        command.arguments.push(Argument::Named(
            "datekind".into(),
            Some(Expr::Literal(Value::String("bogus".into()))),
        ));
        assert!(prove(&command, None).is_err());
        command.arguments.pop();
        command.arguments.push(Argument::Named(
            "depth".into(),
            Some(Expr::Literal(Value::Int(0))),
        ));
        assert!(prove(&command, None).is_err());
    }

    #[test]
    fn numeric_lexemes_and_dates_retain_their_domains() {
        let values = prove(
            &parse_command(r#"[1.0,-0,18446744073709551616,"2026-01-01T00:00:00Z"]"#),
            None,
        )
        .unwrap();
        assert!(
            matches!(values.as_slice(), [Value::Float(value), Value::Int(0), Value::BigInt(integer), Value::DateTime(NativeDateTime { kind: DateTimeKind::Utc, .. })] if *value == 1.0 && integer == "18446744073709551616")
        );
    }

    #[test]
    fn ordered_hashtables_preserve_case_empty_keys_and_last_duplicate_position() {
        let mut command = parse_command(r#"{"a":1,"A":2,"":3,"a":4}"#);
        command
            .arguments
            .push(Argument::Named("ashashtable".into(), None));
        let values = prove(&command, None).unwrap();
        let [Value::Object(object)] = values.as_slice() else {
            panic!("ordered dictionary required")
        };
        assert_eq!(object.kind, ObjectKind::OrderedHashtable);
        assert_eq!(object.fields["a"], Value::Int(4));
        assert_eq!(object.fields["A"], Value::Int(2));
        assert_eq!(
            object.display,
            Some(ObjectDisplay::Json {
                property_order: vec!["A".into(), "".into(), "a".into()]
            })
        );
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
        let text = format!("{}{}", "[".repeat(32), "]".repeat(32));
        assert!(prove(&parse_command(&text), None).is_ok());
        let text = format!("{}{}", "[".repeat(33), "]".repeat(33));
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
    fn truncation_warning_is_not_a_success_value() {
        let value = prove(&parse_command(r#"{"z":{"a":1}}"#), None)
            .unwrap()
            .remove(0);
        let args = BoundArgs {
            positional: vec![value],
            named: [
                ("depth".into(), Value::Int(0)),
                ("compress".into(), Value::Bool(true)),
            ]
            .into(),
        };
        let output = execute(
            "convertto-json",
            &args,
            &[],
            &mut Context::current().unwrap(),
        )
        .unwrap();
        assert_eq!(
            output.values,
            vec![Value::String(r#"{"z":"@{a=1}"}"#.into())]
        );
        assert_eq!(
            output.warnings,
            vec!["Resulting JSON is truncated as serialization has exceeded the set depth of 0."]
        );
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
