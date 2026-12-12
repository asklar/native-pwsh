// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Deliberately bounded regex/closed-model predicates, not a .NET regex emulator.
//! regex::bytes avoids unqualified Unicode folding. Operators retain ASCII input;
//! Select-String separately qualifies Unicode literal/positive-ASCII spans and
//! case-invariant CJK tokens. Ignore-case pins the existing en-US ICU profile.
//! See https://docs.rs/regex/1/regex/bytes/struct.RegexBuilder.html and
//! https://learn.microsoft.com/dotnet/standard/base-types/grouping-constructs-in-regular-expressions.

use crate::model::*;
use regex::bytes::{Regex, RegexBuilder};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn is_regex(operator: BinaryOp) -> bool {
    matches!(
        operator,
        BinaryOp::Match | BinaryOp::NotMatch | BinaryOp::CMatch | BinaryOp::CNotMatch
    )
}

pub(crate) fn insensitive(operator: BinaryOp) -> bool {
    matches!(operator, BinaryOp::Match | BinaryOp::NotMatch)
}

fn excluded() -> EngineError {
    EngineError::new("regex requires the qualified bounded pattern/input domain")
}

pub(crate) fn compile(pattern: &str, operator: BinaryOp) -> Result<Regex, EngineError> {
    if pattern.len() > 1024 {
        return Err(excluded());
    }
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii() {
            let character = pattern[i..].chars().next().ok_or_else(excluded)?;
            if !literal_cjk(character) {
                return Err(excluded());
            }
            i += character.len_utf8();
            continue;
        }
        match bytes[i] {
            b'\\' => {
                i += 1;
                if !bytes
                    .get(i)
                    .is_some_and(|byte| b"dDwWsS\\.^$|?*+()[]{}-".contains(byte))
                {
                    return Err(excluded());
                }
            }
            b'[' => {
                i += 1;
                if bytes.get(i) == Some(&b'^') {
                    i += 1;
                }
                let begin = i;
                while bytes.get(i).is_some_and(|byte| *byte != b']') {
                    if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
                        return Err(excluded());
                    }
                    if !bytes[i].is_ascii_alphanumeric() && !b" _-".contains(&bytes[i]) {
                        return Err(excluded());
                    }
                    i += 1;
                }
                if i == begin || bytes.get(i) != Some(&b']') {
                    return Err(excluded());
                }
            }
            b'(' if bytes.get(i + 1) == Some(&b'?') => {
                if bytes.get(i + 2) == Some(&b':') {
                    i += 2;
                } else if bytes.get(i + 2) == Some(&b'<') {
                    i += 3;
                    let begin = i;
                    while bytes.get(i).is_some_and(u8::is_ascii_alphanumeric) {
                        i += 1;
                    }
                    if i == begin
                        || !bytes[begin].is_ascii_alphabetic()
                        || bytes.get(i) != Some(&b'>')
                    {
                        return Err(excluded());
                    }
                } else {
                    return Err(excluded());
                }
            }
            // Repeated groups have different capture retention in the engines.
            b')' if bytes.get(i + 1).is_some_and(|byte| b"*+{".contains(byte)) => {
                return Err(excluded());
            }
            b'?' if i > 0 && b"?*+}".contains(&bytes[i - 1]) => {
                return Err(excluded());
            }
            b'*' | b'+' if i > 0 && b"?*+}".contains(&bytes[i - 1]) => {
                return Err(excluded());
            }
            b'?' | b'*' | b'+' if i == 0 || b"^$|(".contains(&bytes[i - 1]) => {
                return Err(excluded());
            }
            b'{' => {
                if i == 0 || b"^$|(?*+}".contains(&bytes[i - 1]) {
                    return Err(excluded());
                }
                i += 1;
                let begin = i;
                while bytes
                    .get(i)
                    .is_some_and(|byte| byte.is_ascii_digit() || *byte == b',')
                {
                    i += 1;
                }
                if i == begin || bytes.get(i) != Some(&b'}') {
                    return Err(excluded());
                }
            }
            byte if !(0x20..=0x7e).contains(&byte) => return Err(excluded()),
            _ => {}
        }
        i += 1;
    }
    let regex = RegexBuilder::new(pattern)
        .unicode(false)
        .case_insensitive(insensitive(operator))
        .size_limit(1024 * 1024)
        .build()
        .map_err(|_| excluded())?;
    let mut names = BTreeSet::new();
    if regex.captures_len() > 33
        || regex
            .capture_names()
            .flatten()
            .any(|name| !names.insert(name.to_ascii_lowercase()))
    {
        return Err(excluded());
    }
    Ok(regex)
}

pub(crate) fn literal_cjk(character: char) -> bool {
    matches!(character, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
}

pub(crate) fn unicode_span_pattern(pattern: &str) -> bool {
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        match character {
            '.' => return false,
            '\\' => {
                if characters
                    .next()
                    .is_none_or(|character| "dDwWsS".contains(character))
                {
                    return false;
                }
            }
            '[' => {
                let mut first = true;
                for character in characters.by_ref() {
                    if first && character == '^' {
                        return false;
                    }
                    first = false;
                    if character == ']' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    true
}

fn input_text(value: &Value) -> Result<String, EngineError> {
    let text = match value {
        Value::Null
        | Value::Bool(_)
        | Value::Int32(_)
        | Value::Int(_)
        | Value::UInt64(_)
        | Value::String(_) => value.text()?,
        _ => return Err(excluded()),
    };
    if text.len() > 16 * 1024 || !text.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return Err(excluded());
    }
    Ok(text)
}

/// Returns a replacement $Matches only for a successful scalar match, including
/// -notmatch. Collection results retain original elements and never change it.
pub(crate) fn regex(
    left: &Value,
    operator: BinaryOp,
    pattern: &Value,
) -> Result<(Value, Option<Value>), EngineError> {
    let Value::String(pattern) = pattern else {
        return Err(excluded());
    };
    let regex = compile(pattern, operator)?;
    let negate = matches!(operator, BinaryOp::NotMatch | BinaryOp::CNotMatch);
    if let Value::Array(values) = left {
        let mut selected = Vec::new();
        for value in values {
            if regex.is_match(input_text(value)?.as_bytes()) != negate {
                selected.push(value.clone());
            }
        }
        return Ok((Value::Array(selected), None));
    }
    let text = input_text(left)?;
    let Some(captures) = regex.captures(text.as_bytes()) else {
        return Ok((Value::Bool(negate), None));
    };
    let mut fields = BTreeMap::new();
    let mut number = 0;
    let mut bytes = 0usize;
    for (index, name) in regex.capture_names().enumerate() {
        let key = if let Some(name) = name {
            name.to_owned()
        } else {
            let key = number.to_string();
            number += 1;
            key
        };
        if let Some(value) = captures.get(index) {
            bytes = bytes
                .checked_add(key.len() + value.len() + 64)
                .filter(|bytes| *bytes <= 16 * 1024)
                .ok_or_else(excluded)?;
            // Both the input and every admitted capture are ASCII.
            fields.insert(key, Value::String(text[value.range()].into()));
        }
    }
    Ok((
        Value::Bool(!negate),
        Some(Value::Object(NativeObject::new(
            ObjectKind::RegexCaptures,
            fields,
        ))),
    ))
}

pub(crate) fn capture_index(value: &NativeObject, key: &Value) -> Result<Value, EngineError> {
    let key = match key {
        Value::Int32(key) => key.to_string(),
        Value::Int(_) | Value::UInt64(_) => return Ok(Value::Null),
        Value::String(key) if !key.is_ascii() => return Err(excluded()),
        Value::String(key) if !key.bytes().all(|byte| byte.is_ascii_digit()) => key.clone(),
        Value::String(_) => return Ok(Value::Null),
        _ => {
            return Err(EngineError::new(
                "capture keys require literal integers or ASCII names",
            ))
        }
    };
    Ok(value
        .fields
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(&key))
        .map(|(_, value)| value.clone())
        .unwrap_or(Value::Null))
}

pub(crate) fn type_test(
    left: &Value,
    operator: BinaryOp,
    right: &Value,
) -> Result<Value, EngineError> {
    let Value::String(name) = right else {
        return Err(EngineError::new("type name must be statically recognized"));
    };
    let name = name.to_ascii_lowercase();
    let kind = match name.as_str() {
        "object" | "system.object" => 0,
        "string" | "system.string" => 1,
        "bool" | "boolean" | "system.boolean" => 2,
        "array" | "system.array" | "object[]" | "system.object[]" => 3,
        "hashtable" | "system.collections.hashtable" => 4,
        "long" | "int64" | "system.int64" => 5,
        "int" | "int32" | "system.int32" => 6,
        "pscustomobject" | "system.management.automation.pscustomobject" => 7,
        "scriptblock" | "system.management.automation.scriptblock" => 8,
        "double" | "system.double" => 9,
        "bigint" | "system.numerics.biginteger" => 10,
        "datetime" | "system.datetime" => 11,
        "datetimeoffset" | "system.datetimeoffset" => 12,
        "ulong" | "uint64" | "system.uint64" => 13,
        "system.collections.dictionaryentry" => 14,
        "version" | "system.version" => 15,
        "system.operatingsystem" => 16,
        "system.diagnostics.process" => 17,
        "system.diagnostics.processstartinfo" => 18,
        _ => return Err(EngineError::new("type is outside the closed native model")),
    };
    if matches!(left, Value::NoOutput)
        || (kind == 7
            && matches!(
                left,
                Value::Float(_) | Value::BigInt(_) | Value::DateTime(_)
            ))
        || (kind == 7
            && matches!(left, Value::Object(_) | Value::ErrorRecord(_))
            && !matches!(
                left,
                Value::Object(NativeObject {
                    kind: ObjectKind::Selected | ObjectKind::OrderedHashtable,
                    display: Some(ObjectDisplay::Json { .. }),
                    ..
                })
            ))
    {
        return Err(EngineError::new(
            "type provenance is outside the closed native model",
        ));
    }
    let matched = !matches!(left, Value::Null)
        && match kind {
            0 => true,
            1 => matches!(left, Value::String(_)),
            2 => matches!(left, Value::Bool(_)),
            3 => matches!(left, Value::Array(_)),
            4 => matches!(
                left,
                Value::Record(_)
                    | Value::Object(NativeObject {
                        kind: ObjectKind::RegexCaptures | ObjectKind::OrderedHashtable,
                        ..
                    })
            ),
            5 => matches!(left, Value::Int(_)),
            6 => matches!(left, Value::Int32(_)),
            7 => {
                matches!(
                    left,
                    Value::Object(NativeObject {
                        kind: ObjectKind::Selected,
                        display: Some(ObjectDisplay::Json { .. }),
                        ..
                    })
                ) || matches!(
                    left,
                    Value::Object(NativeObject {
                        kind: ObjectKind::OrderedHashtable,
                        psobject_wrapped: true,
                        ..
                    })
                )
            }
            8 => matches!(left, Value::Block(_)),
            9 => matches!(left, Value::Float(_)),
            10 => matches!(left, Value::BigInt(_)),
            11 => matches!(
                left,
                Value::DateTime(NativeDateTime {
                    kind: DateTimeKind::Unspecified | DateTimeKind::Utc | DateTimeKind::Local(_),
                    ..
                })
            ),
            12 => matches!(
                left,
                Value::DateTime(NativeDateTime {
                    kind: DateTimeKind::Offset(_),
                    ..
                })
            ),
            13 => matches!(left, Value::UInt64(_)),
            14 => matches!(left, Value::Object(object) if object.kind == ObjectKind::Environment),
            15 => {
                matches!(left, Value::Object(object) if object.kind == ObjectKind::Api(ApiType::Version))
            }
            16 => {
                matches!(left, Value::Object(object) if object.kind == ObjectKind::Api(ApiType::OperatingSystem))
            }
            17 => {
                matches!(left, Value::Object(object) if matches!(object.kind, ObjectKind::Api(ApiType::Process | ApiType::ChildProcess)))
            }
            18 => {
                matches!(left, Value::Object(object) if object.kind == ObjectKind::Api(ApiType::ProcessStartInfo))
            }
            _ => unreachable!(),
        };
    Ok(Value::Bool(matched != (operator == BinaryOp::IsNot)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(value: &str) -> Value {
        Value::String(value.into())
    }

    #[test]
    fn regex_retains_collection_values_and_only_scalar_success_replaces_captures() {
        let input = Value::Array(vec![Value::Int(22), Value::Bool(true), Value::Null]);
        let (output, captures) = regex(&input, BinaryOp::Match, &pattern("2|true")).unwrap();
        assert_eq!(
            output,
            Value::Array(vec![Value::Int(22), Value::Bool(true)])
        );
        assert!(captures.is_none());
        for operator in [BinaryOp::Match, BinaryOp::NotMatch] {
            assert!(regex(&pattern("no"), operator, &pattern("yes"))
                .unwrap()
                .1
                .is_none());
            assert!(regex(&pattern("yes"), operator, &pattern("yes"))
                .unwrap()
                .1
                .is_some());
        }
    }

    #[test]
    fn captures_use_dotnet_unnamed_numbering_and_typed_hashtable_keys() {
        let (_, Some(Value::Object(captures))) = regex(
            &pattern("ab"),
            BinaryOp::CMatch,
            &pattern("(?<Name>a)(b)(c)?"),
        )
        .unwrap() else {
            panic!("expected captures")
        };
        assert_eq!(
            capture_index(&captures, &Value::Int32(1)).unwrap(),
            pattern("b")
        );
        assert_eq!(
            capture_index(&captures, &pattern("name")).unwrap(),
            pattern("a")
        );
        assert_eq!(
            capture_index(&captures, &pattern("0")).unwrap(),
            Value::Null
        );
        assert_eq!(
            capture_index(&captures, &Value::Int32(2)).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn preflight_excludes_engine_differences_instead_of_guessing() {
        for source in [
            r"(a)\1",
            r"(?=a)a",
            r"(?i)a",
            r"\p{L}",
            "(a(b)?)+",
            "(?<a>a)(?<A>b)",
            "[a-z--b]",
            "^*",
            "a++",
            "(a){2}",
            "(?<1>a)",
            "(?<word>a)(?<word>b)",
        ] {
            assert!(
                regex(&pattern("ab"), BinaryOp::Match, &pattern(source)).is_err(),
                "{source}"
            );
        }
        for text in ["ſ", "é", "😀", "a\n", "a\r"] {
            assert!(regex(&pattern(text), BinaryOp::CMatch, &pattern(".")).is_err());
        }
        assert!(regex(
            &pattern(&"a".repeat(9000)),
            BinaryOp::Match,
            &pattern("(a+)")
        )
        .is_err());
    }

    #[test]
    fn closed_types_do_not_invent_clr_identity_or_integer_provenance() {
        assert_eq!(
            type_test(&Value::Int(1), BinaryOp::Is, &pattern("int")).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            type_test(&Value::Int(1), BinaryOp::Is, &pattern("long")).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            type_test(&Value::Int32(1), BinaryOp::Is, &pattern("int")).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            type_test(&Value::Int32(1), BinaryOp::Is, &pattern("long")).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            type_test(&Value::Int(2147483648), BinaryOp::Is, &pattern("long")).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            type_test(&Value::Int(2147483648), BinaryOp::Is, &pattern("int")).unwrap(),
            Value::Bool(false)
        );
        let record = Value::Record(BTreeMap::new());
        assert_eq!(
            type_test(&record, BinaryOp::Is, &pattern("hashtable")).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            type_test(&record, BinaryOp::Is, &pattern("pscustomobject")).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            type_test(&record, BinaryOp::Is, &pattern("datetime")).unwrap(),
            Value::Bool(false)
        );
        assert!(type_test(&Value::Float(1.0), BinaryOp::Is, &pattern("pscustomobject")).is_err());
    }
}
