// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use crate::sinks::{bounded_extend, NEWLINE};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

pub fn spec(name: &str) -> Option<CommandSpec> {
    use ParameterKind::{Switch, Value};
    let (parameters, max_positionals): (&'static [(&'static str, ParameterKind)], usize) =
        match name.to_ascii_lowercase().as_str() {
            "get-content" => (
                &[
                    ("path", Value),
                    ("literalpath", Value),
                    ("raw", Switch),
                    ("totalcount", Value),
                    ("encoding", Value),
                ],
                1,
            ),
            "set-content" | "add-content" => (
                &[
                    ("path", Value),
                    ("literalpath", Value),
                    ("value", Value),
                    ("nonewline", Switch),
                    ("encoding", Value),
                ],
                2,
            ),
            "select-string" => (
                &[
                    ("path", Value),
                    ("literalpath", Value),
                    ("pattern", Value),
                    ("simplematch", Switch),
                    ("casesensitive", Switch),
                    ("quiet", Switch),
                    ("list", Switch),
                    ("notmatch", Switch),
                    ("raw", Switch),
                    ("encoding", Value),
                ],
                2,
            ),
            "out-file" => (
                &[
                    ("filepath", Value),
                    ("literalpath", Value),
                    ("inputobject", Value),
                    ("append", Switch),
                    ("nonewline", Switch),
                    ("encoding", Value),
                ],
                1,
            ),
            _ => return None,
        };
    Some(CommandSpec {
        parameters,
        max_positionals,
    })
}

pub fn validate(command: &Command, context: &Context) -> Result<(), Unsupported> {
    fn static_value(expression: &Expr) -> Option<Value> {
        match expression {
            Expr::Literal(value) => Some(value.clone()),
            Expr::Array(values) => values
                .iter()
                .map(static_value)
                .collect::<Option<Vec<_>>>()
                .map(Value::Array),
            _ => None,
        }
    }
    let name = crate::intrinsics::canonical(&command.name);
    let Some(spec) = spec(&name) else {
        return Ok(());
    };
    let mut args = BoundArgs::default();
    let mut arguments = command.arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument {
            Argument::Positional(expression) => {
                args.positional
                    .push(static_value(expression).unwrap_or(Value::NoOutput));
            }
            Argument::Named(name, expression) => {
                let Some((_, kind)) = spec
                    .parameters
                    .iter()
                    .find(|(parameter, _)| parameter.eq_ignore_ascii_case(name))
                else {
                    continue;
                };
                let value = match (kind, expression) {
                    (_, Some(expression)) => static_value(expression).unwrap_or(Value::NoOutput),
                    (ParameterKind::Switch, None) => Value::Bool(true),
                    (ParameterKind::Value, None) => match arguments.next() {
                        Some(Argument::Positional(expression)) => {
                            static_value(expression).unwrap_or(Value::NoOutput)
                        }
                        _ => continue,
                    },
                };
                args.named.insert(name.to_ascii_lowercase(), value);
            }
        }
    }
    let unsupported = |error: EngineError| Unsupported::new(error.message);
    if !matches!(arg(&args, "encoding"), Some(Value::NoOutput)) {
        encoding(&args).map_err(unsupported)?;
    }
    let path_parameter = if name == "out-file" {
        "filepath"
    } else {
        "path"
    };
    if arg(&args, "literalpath").is_some() && arg(&args, path_parameter).is_some() {
        return Err(Unsupported::new("Path and LiteralPath cannot be combined"));
    }
    let path_position = if name == "select-string" {
        usize::from(arg(&args, "pattern").is_none())
    } else {
        0
    };
    if let Some(value) = arg(&args, "literalpath")
        .or_else(|| arg(&args, path_parameter))
        .or_else(|| args.positional.get(path_position))
        .filter(|value| !matches!(value, Value::NoOutput))
    {
        let mut paths = Vec::new();
        strings(value, &mut paths).map_err(unsupported)?;
        for path in paths {
            if arg(&args, "literalpath").is_none() && path.contains(['*', '?', '[', ']']) {
                return Err(Unsupported::new("Wildcard Path arguments are unsupported"));
            }
            literal_path(&path, context).map_err(unsupported)?;
        }
    }
    if name == "select-string" {
        matching_profile(context).map_err(unsupported)?;
        if let Some(value) = arg(&args, "pattern")
            .or_else(|| args.positional.first())
            .filter(|value| !matches!(value, Value::NoOutput))
        {
            let mut patterns = Vec::new();
            strings(value, &mut patterns).map_err(unsupported)?;
            if patterns.iter().any(|pattern| !match_text_profile(pattern)) {
                return Err(Unsupported::new(
                    "Select-String patterns require ASCII/whitespace or qualified CJK literal tokens",
                ));
            }
            if !flag(&args, "simplematch") {
                for pattern in patterns {
                    crate::operators::compile(
                        &pattern,
                        if flag(&args, "casesensitive") {
                            BinaryOp::CMatch
                        } else {
                            BinaryOp::Match
                        },
                    )
                    .map_err(unsupported)?;
                }
            }
        }
    }
    if name == "get-content" && flag(&args, "raw") && arg(&args, "totalcount").is_some() {
        return Err(Unsupported::new("Raw and TotalCount cannot be combined"));
    }
    Ok(())
}

fn arg<'a>(args: &'a BoundArgs, name: &str) -> Option<&'a Value> {
    args.named
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn flag(args: &BoundArgs, name: &str) -> bool {
    matches!(arg(args, name), Some(Value::Bool(true)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

fn encoding(args: &BoundArgs) -> Result<Encoding, EngineError> {
    match arg(args, "encoding") {
        None => Ok(Encoding::Utf8),
        Some(Value::String(value)) => match value.to_ascii_lowercase().as_str() {
            "utf8" | "utf8nobom" => Ok(Encoding::Utf8),
            "unicode" => Ok(Encoding::Utf16Le),
            _ => Err(EngineError::new(format!(
                "Unsupported content encoding '{value}'; supported encodings: UTF8, UTF8NoBOM, Unicode"
            ))),
        },
        _ => Err(EngineError::new("Encoding must be a string")),
    }
}

fn detected_encoding(bytes: &[u8], default: Encoding) -> Result<(Encoding, usize), EngineError> {
    if bytes.starts_with(&[0xff, 0xfe, 0, 0]) || bytes.starts_with(&[0, 0, 0xfe, 0xff]) {
        return Err(EngineError::new("UTF-32 content encoding is unsupported"));
    }
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        Ok((Encoding::Utf8, 3))
    } else if bytes.starts_with(&[0xff, 0xfe]) {
        Ok((Encoding::Utf16Le, 2))
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        Ok((Encoding::Utf16Be, 2))
    } else {
        Ok((default, 0))
    }
}

fn decode(bytes: &[u8], default: Encoding, limit: usize) -> Result<String, EngineError> {
    let (encoding, skip) = detected_encoding(bytes, default)?;
    decode_payload(&bytes[skip..], encoding, limit)
}

fn decode_payload(bytes: &[u8], encoding: Encoding, limit: usize) -> Result<String, EngineError> {
    let text = match encoding {
        Encoding::Utf8 => String::from_utf8(bytes.to_vec()).map_err(|_| {
            EngineError::new("Invalid UTF-8 content; lossy decoding is unsupported")
        })?,
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let (pairs, remainder) = bytes.as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(EngineError::new("Invalid UTF-16 content: odd byte count"));
            }
            let units = pairs.iter().map(|pair| {
                if encoding == Encoding::Utf16Le {
                    u16::from_le_bytes(*pair)
                } else {
                    u16::from_be_bytes(*pair)
                }
            });
            let mut text = String::new();
            for value in char::decode_utf16(units) {
                let value = value.map_err(|_| EngineError::new("Invalid UTF-16 surrogate pair"))?;
                if value.len_utf8() > limit.saturating_sub(text.len()) {
                    return Err(EngineError::new("Output byte limit exceeded"));
                }
                text.push(value);
            }
            text
        }
    };
    if text.len() > limit {
        return Err(EngineError::new("Output byte limit exceeded"));
    }
    Ok(text)
}

fn encode(text: &str, encoding: Encoding, bom: bool, limit: usize) -> Result<Vec<u8>, EngineError> {
    let mut bytes = Vec::new();
    if bom {
        match encoding {
            Encoding::Utf8 => {}
            Encoding::Utf16Le => bounded_extend(&mut bytes, &[0xff, 0xfe], limit)?,
            Encoding::Utf16Be => bounded_extend(&mut bytes, &[0xfe, 0xff], limit)?,
        }
    }
    match encoding {
        Encoding::Utf8 => bounded_extend(&mut bytes, text.as_bytes(), limit)?,
        Encoding::Utf16Le | Encoding::Utf16Be => {
            for unit in text.encode_utf16() {
                let pair = if encoding == Encoding::Utf16Le {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                };
                bounded_extend(&mut bytes, &pair, limit)?;
            }
        }
    }
    Ok(bytes)
}

pub(crate) fn literal_path(text: &str, context: &Context) -> Result<PathBuf, EngineError> {
    if text.is_empty() || text.contains('\0') || text.contains("::") {
        return Err(EngineError::new(
            "Only nonempty filesystem paths are supported",
        ));
    }
    // A colon is valid only in an absolute Windows drive prefix. Reject providers,
    // alternate data streams, drive-relative paths, and Win32 device namespaces.
    let bytes = text.as_bytes();
    if text.contains(':')
        && !(cfg!(windows)
            && bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/')
            && !text[2..].contains(':'))
    {
        return Err(EngineError::new(
            "Providers, ADS, and drive-relative paths are unsupported",
        ));
    }
    if cfg!(windows) {
        if text.starts_with(['\\', '/']) && !text.starts_with("\\\\") {
            return Err(EngineError::new(
                "Root-relative Windows paths are unsupported",
            ));
        }
        if text.starts_with("\\\\?\\") || text.starts_with("\\\\.\\") {
            return Err(EngineError::new("Windows device paths are unsupported"));
        }
        for component in text.split(['\\', '/']) {
            let stem = component
                .split('.')
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || (stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit())
            {
                return Err(EngineError::new("Windows device paths are unsupported"));
            }
        }
    }
    let path = PathBuf::from(text);
    Ok(if path.is_absolute() {
        path
    } else {
        context.cwd.join(path)
    })
}

fn strings(value: &Value, target: &mut Vec<String>) -> Result<(), EngineError> {
    match value {
        Value::String(value) => target.push(value.clone()),
        Value::Array(values) => {
            for value in values {
                strings(value, target)?;
            }
        }
        _ => return Err(EngineError::new("Expected a string or array of strings")),
    }
    Ok(())
}

fn paths(
    args: &BoundArgs,
    position: usize,
    path_parameter: &str,
    context: &Context,
) -> Result<Vec<PathBuf>, EngineError> {
    if arg(args, "literalpath").is_some() && arg(args, path_parameter).is_some() {
        return Err(EngineError::new("Path and LiteralPath cannot be combined"));
    }
    let value = arg(args, "literalpath")
        .or_else(|| arg(args, path_parameter))
        .or_else(|| args.positional.get(position))
        .ok_or_else(|| EngineError::new("Missing filesystem path"))?;
    let mut values = Vec::new();
    strings(value, &mut values)?;
    if values.is_empty() {
        return Err(EngineError::new("A filesystem path is required"));
    }
    let literal = arg(args, "literalpath").is_some();
    values
        .iter()
        .map(|text| {
            if !literal && text.contains(['*', '?', '[', ']']) {
                return Err(EngineError::new("Wildcard Path arguments are unsupported"));
            }
            literal_path(text, context)
        })
        .collect()
}

enum ReadError {
    File(std::io::Error),
    Engine(EngineError),
}

fn read_bytes(path: &Path, context: &Context) -> Result<Vec<u8>, ReadError> {
    context.check_cancelled().map_err(ReadError::Engine)?;
    let file = File::open(path).map_err(ReadError::File)?;
    let limit = context.limits.max_output_bytes;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(ReadError::File)?;
    if bytes.len() > limit {
        return Err(ReadError::Engine(EngineError::new(
            "Content byte limit exceeded",
        )));
    }
    Ok(bytes)
}

fn read_text(
    path: &Path,
    encoding: Encoding,
    context: &Context,
    output: &mut CommandOutput,
    used: &mut usize,
) -> Result<Option<String>, EngineError> {
    match read_bytes(path, context) {
        Ok(bytes) => decode(&bytes, encoding, context.limits.max_output_bytes).map(Some),
        Err(ReadError::File(error)) => {
            file_error(path, error, output, used, context)?;
            Ok(None)
        }
        Err(ReadError::Engine(error)) => Err(error),
    }
}

fn file_error(
    path: &Path,
    error: std::io::Error,
    output: &mut CommandOutput,
    used: &mut usize,
    context: &Context,
) -> Result<(), EngineError> {
    let message = format!("'{}': {error}", path.display());
    *used = used
        .checked_add(message.len().saturating_add(NEWLINE.len()))
        .filter(|size| *size <= context.limits.max_output_bytes)
        .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
    if output.values.len().saturating_add(output.errors.len()) >= context.limits.max_values {
        return Err(EngineError::new("Output value limit exceeded"));
    }
    output.errors.push(message);
    Ok(())
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut remaining = text;
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let end = remaining.find(['\r', '\n']).unwrap_or(remaining.len());
        let line = &remaining[..end];
        let mut next = end;
        if remaining.as_bytes().get(next) == Some(&b'\r') {
            next += 1;
            if remaining.as_bytes().get(next) == Some(&b'\n') {
                next += 1;
            }
        } else if next < remaining.len() {
            next += 1;
        }
        remaining = &remaining[next..];
        Some(line)
    })
}

fn push_value(
    output: &mut CommandOutput,
    value: Value,
    bytes: usize,
    used: &mut usize,
    context: &Context,
) -> Result<(), EngineError> {
    context.check_cancelled()?;
    *used = used
        .checked_add(bytes)
        .filter(|size| *size <= context.limits.max_output_bytes)
        .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
    if output.values.len().saturating_add(output.errors.len()) >= context.limits.max_values {
        return Err(EngineError::new("Output value limit exceeded"));
    }
    output.values.push(value);
    Ok(())
}

fn total_count(args: &BoundArgs) -> Result<usize, EngineError> {
    let Some(value) = arg(args, "totalcount") else {
        return Ok(usize::MAX);
    };
    let count = value
        .as_integer()
        .filter(|value| *value >= 0)
        .ok_or_else(|| EngineError::new("TotalCount must be a nonnegative integer"))?;
    usize::try_from(count).map_err(|_| EngineError::new("TotalCount is too large"))
}

fn get_content(args: &BoundArgs, context: &Context) -> Result<CommandOutput, EngineError> {
    if !flag(args, "raw") {
        let mut source = LineSource::new(args, context)?;
        let mut output = CommandOutput::default();
        let mut used = 0usize;
        while let Some(mut item) = source.next(context)? {
            for value in item.values {
                let bytes = value.text()?.len().saturating_add(NEWLINE.len());
                push_value(&mut output, value, bytes, &mut used, context)?;
            }
            for message in item.errors.drain(..) {
                used = used
                    .checked_add(message.len().saturating_add(NEWLINE.len()))
                    .filter(|used| *used <= context.limits.max_output_bytes)
                    .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
                if output.values.len().saturating_add(output.errors.len())
                    >= context.limits.max_values
                {
                    return Err(EngineError::new("Output value limit exceeded"));
                }
                output.errors.push(message);
            }
        }
        return Ok(output);
    }
    let encoding = encoding(args)?;
    let paths = paths(args, 0, "path", context)?;
    if arg(args, "totalcount").is_some() {
        return Err(EngineError::new("Raw and TotalCount cannot be combined"));
    }
    let mut output = CommandOutput::default();
    let mut used = 0;
    for path in paths {
        let Some(text) = read_text(&path, encoding, context, &mut output, &mut used)? else {
            continue;
        };
        if !text.is_empty() {
            let length = text.len();
            push_value(&mut output, Value::String(text), length, &mut used, context)?;
        }
    }
    Ok(output)
}

/// PowerShell binds all content readers before delivering the first object.
/// Open them without reading; only the active reader gets a decoder buffer.
pub(crate) struct LineSource {
    files: std::vec::IntoIter<(PathBuf, File)>,
    errors: VecDeque<String>,
    active: Option<(PathBuf, LineReader)>,
    encoding: Encoding,
    count: usize,
    remaining: usize,
    error_bytes: usize,
}

impl LineSource {
    pub(crate) fn new(args: &BoundArgs, context: &Context) -> Result<Self, EngineError> {
        if flag(args, "raw") {
            return Err(EngineError::new("Raw content is not a line stream"));
        }
        let encoding = encoding(args)?;
        let count = total_count(args)?;
        let paths = paths(args, 0, "path", context)?;
        if paths.len() > context.limits.max_values {
            return Err(EngineError::new("Content reader count limit exceeded"));
        }
        let literal = arg(args, "literalpath").is_some();
        let value = arg(args, "literalpath")
            .or_else(|| arg(args, "path"))
            .or_else(|| args.positional.first())
            .ok_or_else(|| EngineError::new("Missing filesystem path"))?;
        let mut originals = Vec::new();
        strings(value, &mut originals)?;
        let mut files = Vec::new();
        let mut errors = VecDeque::new();
        let mut error_bytes = 0usize;
        for (path, original) in paths.into_iter().zip(originals) {
            // Unlike Select -First 0, Get-Content -TotalCount 0 does no IO.
            if count == 0 {
                break;
            }
            context.check_cancelled()?;
            let opened = match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {
                    Err(format!(
                        "Unable to get content because it is a directory: '{}'. Please use 'Get-ChildItem' instead.",
                        path.display()
                    ))
                }
                Ok(_) => File::open(&path).map_err(|error| {
                    Self::source_open_message(&path, &original, literal, error)
                }),
                Err(error) => Err(Self::source_open_message(&path, &original, literal, error)),
            };
            match opened {
                Ok(file) => files.push((path, file)),
                Err(message) => {
                    error_bytes = error_bytes
                        .checked_add(message.len())
                        .filter(|bytes| *bytes <= context.limits.max_output_bytes)
                        .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
                    if errors.len() >= context.limits.max_values {
                        return Err(EngineError::new("Output value limit exceeded"));
                    }
                    errors.push_back(message);
                }
            }
        }
        Ok(Self {
            files: files.into_iter(),
            errors,
            active: None,
            encoding,
            count,
            remaining: 0,
            error_bytes,
        })
    }

    pub(crate) fn next(&mut self, context: &Context) -> Result<Option<CommandOutput>, EngineError> {
        loop {
            context.check_cancelled()?;
            if let Some(message) = self.errors.pop_front() {
                return Ok(Some(CommandOutput {
                    errors: vec![message],
                    ..CommandOutput::default()
                }));
            }
            if self.active.is_none() {
                let Some((path, file)) = self.files.next() else {
                    return Ok(None);
                };
                match LineReader::new(file, self.encoding) {
                    Ok(reader) => {
                        self.active = Some((path, reader));
                        self.remaining = self.count;
                    }
                    Err(error) => return self.read_error(&path, error, context).map(Some),
                }
            }
            if self.remaining == 0 {
                self.active = None;
                continue;
            }
            let (path, reader) = self.active.as_mut().unwrap();
            match reader.next_line(context) {
                Ok(Some(line)) => {
                    self.remaining -= 1;
                    return Ok(Some(CommandOutput {
                        values: vec![Value::String(line)],
                        ..CommandOutput::default()
                    }));
                }
                Ok(None) => self.active = None,
                Err(error) => {
                    let path = path.clone();
                    self.active = None;
                    return self.read_error(&path, error, context).map(Some);
                }
            }
        }
    }

    fn source_open_message(
        path: &Path,
        original: &str,
        literal: bool,
        error: std::io::Error,
    ) -> String {
        if matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ) {
            let display = if literal {
                original.to_owned()
            } else {
                path.display().to_string()
            };
            format!("Cannot find path '{display}' because it does not exist.")
        } else {
            format!("'{}': {error}", path.display())
        }
    }

    fn read_error(
        &mut self,
        path: &Path,
        error: ReadError,
        context: &Context,
    ) -> Result<CommandOutput, EngineError> {
        match error {
            ReadError::Engine(error) => Err(error),
            ReadError::File(error) => {
                let mut output = CommandOutput::default();
                file_error(path, error, &mut output, &mut self.error_bytes, context)?;
                Ok(output)
            }
        }
    }
}

struct LineReader {
    input: BufReader<File>,
    encoding: Encoding,
    skip_lf: bool,
}

impl LineReader {
    fn new(file: File, default: Encoding) -> Result<Self, ReadError> {
        let mut input = BufReader::new(file);
        let (encoding, skip) =
            detected_encoding(input.fill_buf().map_err(ReadError::File)?, default)
                .map_err(ReadError::Engine)?;
        input.consume(skip);
        Ok(Self {
            input,
            encoding,
            skip_lf: false,
        })
    }

    fn unit(&mut self) -> Result<Option<u16>, ReadError> {
        fn byte(input: &mut BufReader<File>) -> Result<Option<u8>, ReadError> {
            let value = input.fill_buf().map_err(ReadError::File)?.first().copied();
            if value.is_some() {
                input.consume(1);
            }
            Ok(value)
        }
        let Some(first) = byte(&mut self.input)? else {
            return Ok(None);
        };
        if self.encoding == Encoding::Utf8 {
            return Ok(Some(first.into()));
        }
        let second = byte(&mut self.input)?.ok_or_else(|| {
            ReadError::Engine(EngineError::new("Invalid UTF-16 content: odd byte count"))
        })?;
        Ok(Some(if self.encoding == Encoding::Utf16Le {
            u16::from_le_bytes([first, second])
        } else {
            u16::from_be_bytes([first, second])
        }))
    }

    fn next_line(&mut self, context: &Context) -> Result<Option<String>, ReadError> {
        let mut bytes = Vec::new();
        loop {
            context.check_cancelled().map_err(ReadError::Engine)?;
            let unit = self.unit()?;
            if std::mem::take(&mut self.skip_lf) && unit == Some(10) {
                continue;
            }
            match unit {
                None if bytes.is_empty() => return Ok(None),
                None | Some(10 | 13) => {
                    self.skip_lf = unit == Some(13);
                    return decode_payload(&bytes, self.encoding, context.limits.max_output_bytes)
                        .map(Some)
                        .map_err(ReadError::Engine);
                }
                Some(unit) => {
                    let pair;
                    let byte = [unit as u8];
                    let extra = match self.encoding {
                        Encoding::Utf8 => byte.as_slice(),
                        Encoding::Utf16Le => {
                            pair = unit.to_le_bytes();
                            pair.as_slice()
                        }
                        Encoding::Utf16Be => {
                            pair = unit.to_be_bytes();
                            pair.as_slice()
                        }
                    };
                    bounded_extend(&mut bytes, extra, context.limits.max_output_bytes)
                        .map_err(ReadError::Engine)?;
                }
            }
        }
    }
}

fn content_text(
    values: &[Value],
    no_newline: bool,
    scalar_objects: bool,
    limit: usize,
) -> Result<String, EngineError> {
    fn append(
        value: &Value,
        bytes: &mut Vec<u8>,
        no_newline: bool,
        scalar_objects: bool,
        limit: usize,
    ) -> Result<(), EngineError> {
        match value {
            Value::NoOutput | Value::Null => Ok(()),
            Value::Array(values) => {
                for value in values {
                    append(value, bytes, no_newline, scalar_objects, limit)?;
                }
                Ok(())
            }
            value
                if matches!(value, Value::String(_))
                    || (scalar_objects && matches!(value, Value::Bool(_) | Value::Int32(_) | Value::Int(_) | Value::UInt64(_))) =>
            {
                bounded_extend(bytes, value.text()?.as_bytes(), limit)?;
                if !no_newline {
                    bounded_extend(bytes, NEWLINE.as_bytes(), limit)?;
                }
                Ok(())
            }
            _ => Err(EngineError::new(
                "Content input must be strings; rich object formatting and coercion are unsupported",
            )),
        }
    }
    let mut bytes = Vec::new();
    for value in values {
        append(value, &mut bytes, no_newline, scalar_objects, limit)?;
    }
    String::from_utf8(bytes).map_err(|_| EngineError::new("Invalid content text"))
}

fn write_content(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: &Context,
) -> Result<CommandOutput, EngineError> {
    let encoding = encoding(args)?;
    let out_file = name == "out-file";
    let paths = paths(args, 0, if out_file { "filepath" } else { "path" }, context)?;
    if out_file && paths.len() != 1 {
        return Err(EngineError::new(
            "Out-File accepts exactly one filesystem path",
        ));
    }
    let explicit = if out_file {
        arg(args, "inputobject")
    } else {
        let value_position =
            usize::from(arg(args, "path").is_none() && arg(args, "literalpath").is_none());
        arg(args, "value").or_else(|| args.positional.get(value_position))
    };
    let values = explicit.map(std::slice::from_ref).unwrap_or(input);
    let text = if out_file {
        let mut session = crate::formatter::OutputSession::plain(context);
        let mut bytes = session.render(values)?;
        bounded_extend(
            &mut bytes,
            &session.finish_bytes()?,
            context.limits.max_output_bytes,
        )?;
        if flag(args, "nonewline") {
            fn rich(value: &Value) -> bool {
                match value {
                    Value::Object(_) | Value::Record(_) => true,
                    Value::Array(values) => values.iter().any(rich),
                    _ => false,
                }
            }
            bytes = if values.iter().any(rich) {
                String::from_utf8(bytes)
                    .map_err(|_| EngineError::new("Invalid output text"))?
                    .replace(NEWLINE, "")
                    .into_bytes()
            } else {
                content_text(values, true, true, context.limits.max_output_bytes)?.into_bytes()
            };
        }
        String::from_utf8(bytes).map_err(|_| EngineError::new("Invalid output text"))?
    } else {
        content_text(
            values,
            flag(args, "nonewline"),
            false,
            context.limits.max_output_bytes,
        )?
    };
    let append = name == "add-content" || (out_file && flag(args, "append"));
    let mut output = CommandOutput::default();
    let mut written = 0usize;
    for path in paths {
        context.check_cancelled()?;
        let mut selected = encoding;
        let mut empty = true;
        if append {
            match read_bytes(&path, context) {
                Ok(bytes) => {
                    empty = bytes.is_empty();
                    if !out_file {
                        selected = detected_encoding(&bytes, encoding)?.0;
                        // Validate rather than silently appending to an unknown/invalid encoding.
                        decode(&bytes, encoding, context.limits.max_output_bytes)?;
                    }
                }
                Err(ReadError::File(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(ReadError::File(error)) => {
                    file_error(&path, error, &mut output, &mut written, context)?;
                    continue;
                }
                Err(ReadError::Engine(error)) => return Err(error),
            }
        }
        let has_input = values.iter().any(|value| !matches!(value, Value::NoOutput));
        let bom = (!append || empty) && (!out_file || has_input);
        let bytes = encode(&text, selected, bom, context.limits.max_output_bytes)?;
        written = written
            .checked_add(bytes.len())
            .filter(|size| *size <= context.limits.max_output_bytes)
            .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
        let result = OpenOptions::new()
            .write(true)
            .create(true)
            .append(append)
            .truncate(!append)
            .open(&path)
            .and_then(|mut file| file.write_all(&bytes));
        if let Err(error) = result {
            file_error(&path, error, &mut output, &mut written, context)?;
        }
    }
    Ok(output)
}

struct Matcher {
    patterns: Vec<String>,
    regexes: Vec<regex::bytes::Regex>,
    case_sensitive: bool,
    quiet: bool,
    list: bool,
    not_match: bool,
    raw: bool,
    regex_work: usize,
    used: usize,
}

pub(crate) fn match_text_profile(text: &str) -> bool {
    text.chars().all(|character| {
        matches!(character, ' '..='~' | '\t'..='\r') || crate::operators::literal_cjk(character)
    })
}

fn matching_profile(context: &Context) -> Result<(), EngineError> {
    crate::eval::validate_wildcard_profile(context)
}

impl Matcher {
    fn source<'a>(
        &mut self,
        path: &str,
        lines: impl Iterator<Item = &'a str>,
        output: &mut CommandOutput,
        context: &Context,
    ) -> Result<bool, EngineError> {
        for (index, line) in lines.enumerate() {
            context.check_cancelled()?;
            if line.len() > context.limits.max_output_bytes {
                return Err(EngineError::new("Content byte limit exceeded"));
            }
            if self.regexes.is_empty() && !match_text_profile(line) {
                return Err(EngineError::new(
                    "Select-String SimpleMatch requires ASCII/whitespace or case-invariant CJK ideographs; other linguistic equivalences need CLR matching",
                ));
            }
            if !self.regexes.is_empty() && !line.is_ascii() {
                if !self
                    .patterns
                    .iter()
                    .all(|pattern| crate::operators::unicode_span_pattern(pattern))
                {
                    return Err(EngineError::new("Select-String Unicode input requires literal or positive ASCII-span regex patterns; dot, negative classes and Unicode-sensitive escapes need CLR/UTF16 matching"));
                }
                if !self.case_sensitive
                    && line.contains(['\u{130}', '\u{131}', '\u{17f}', '\u{212a}'])
                    && self.patterns.iter().any(|pattern| {
                        pattern
                            .chars()
                            .any(|character| character.is_ascii_alphabetic())
                    })
                {
                    return Err(EngineError::new("Select-String Unicode ignore-case equivalences for Turkish I, long S and Kelvin sign require CLR matching; use CaseSensitive for literal spans"));
                }
            }
            if !self.regexes.is_empty()
                && line
                    .chars()
                    .any(|character| character.is_control() && !character.is_ascii_whitespace())
            {
                return Err(EngineError::new(
                    "Select-String control-character display is outside the qualified domain",
                ));
            }
            let comparable = if self.case_sensitive || !self.regexes.is_empty() {
                std::borrow::Cow::Borrowed(line)
            } else {
                std::borrow::Cow::Owned(line.to_ascii_lowercase())
            };
            if !self.regexes.is_empty() && (line.len() > 16 * 1024 || line.contains(['\r', '\n'])) {
                return Err(EngineError::new(
                    "regex line exceeds the bounded single-line domain",
                ));
            }
            if !self.regexes.is_empty() {
                self.regex_work = self
                    .regex_work
                    .checked_add(
                        self.patterns
                            .iter()
                            .map(|pattern| pattern.len().max(1))
                            .sum::<usize>()
                            .saturating_mul(line.len().max(1)),
                    )
                    .filter(|work| *work <= context.limits.max_steps)
                    .ok_or_else(|| EngineError::new("Select-String regex step limit exceeded"))?;
            }
            let found = if self.regexes.is_empty() {
                self.patterns.iter().find_map(|pattern| {
                    comparable.find(pattern).map(|start| (start, pattern.len()))
                })
            } else {
                self.regexes.iter().find_map(|pattern| {
                    pattern
                        .find(line.as_bytes())
                        .map(|matched| (matched.start(), matched.len()))
                })
            };
            if found.is_some() == self.not_match {
                continue;
            }
            if self.quiet {
                push_value(output, Value::Bool(true), 4, &mut self.used, context)?;
                return Ok(true);
            }
            if self.raw {
                push_value(
                    output,
                    Value::String(line.into()),
                    line.len(),
                    &mut self.used,
                    context,
                )?;
                if self.list && path != "InputStream" {
                    break;
                }
                continue;
            }
            let pattern = found.map_or_else(String::new, |(start, length)| {
                line[start..start + length].to_owned()
            });
            let size = line.len() + path.len() + 24 + pattern.len();
            let fields = BTreeMap::from([
                ("Line".into(), Value::String(line.into())),
                ("LineNumber".into(), Value::UInt64((index + 1) as u64)),
                ("Path".into(), Value::String(path.into())),
            ]);
            push_value(
                output,
                Value::Object(NativeObject::new(ObjectKind::Match, fields).with_display(
                    ObjectDisplay::Match {
                        pattern,
                        is_file: path != "InputStream",
                    },
                )),
                size,
                &mut self.used,
                context,
            )?;
            if self.list && path != "InputStream" {
                break;
            }
        }
        Ok(false)
    }
}

fn select_string(
    args: &BoundArgs,
    input: &[Value],
    context: &Context,
) -> Result<CommandOutput, EngineError> {
    matching_profile(context)?;
    let encoding = encoding(args)?;
    let pattern = arg(args, "pattern")
        .or_else(|| args.positional.first())
        .ok_or_else(|| EngineError::new("Select-String requires Pattern"))?;
    let mut patterns = Vec::new();
    strings(pattern, &mut patterns)?;
    if patterns.is_empty() {
        return Err(EngineError::new(
            "Select-String requires a nonempty pattern array",
        ));
    }
    let case_sensitive = flag(args, "casesensitive");
    // .NET's culture-sensitive linguistic matching is not equivalent to Rust
    // Unicode case folding. Keep this explicit rather than returning wrong matches.
    if patterns.iter().any(|pattern| !match_text_profile(pattern)) {
        return Err(EngineError::new(
            "Select-String patterns require ASCII/whitespace or qualified CJK literal tokens",
        ));
    }
    let regexes = if flag(args, "simplematch") {
        Vec::new()
    } else {
        patterns
            .iter()
            .map(|pattern| {
                crate::operators::compile(
                    pattern,
                    if case_sensitive {
                        BinaryOp::CMatch
                    } else {
                        BinaryOp::Match
                    },
                )
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    if !case_sensitive && regexes.is_empty() {
        for pattern in &mut patterns {
            pattern.make_ascii_lowercase();
        }
    }
    let mut matcher = Matcher {
        patterns,
        regexes,
        case_sensitive,
        quiet: flag(args, "quiet"),
        list: flag(args, "list"),
        not_match: flag(args, "notmatch"),
        raw: flag(args, "raw"),
        regex_work: 0,
        used: 0,
    };
    let mut output = CommandOutput::default();
    let file_input = arg(args, "path").is_some()
        || arg(args, "literalpath").is_some()
        || args.positional.len() > usize::from(arg(args, "pattern").is_none());
    if file_input {
        let path_position = usize::from(arg(args, "pattern").is_none());
        for path in paths(args, path_position, "path", context)? {
            if let Some(text) = read_text(&path, encoding, context, &mut output, &mut matcher.used)?
            {
                let path = std::path::absolute(path)?;
                let path = path
                    .to_str()
                    .ok_or_else(|| EngineError::new("Non-Unicode MatchInfo paths are unsupported"))?
                    .to_owned();
                if matcher.source(&path, lines(&text), &mut output, context)? {
                    return Ok(output);
                }
            }
        }
    } else {
        fn collect<'a>(
            input: &'a [Value],
            values: &mut Vec<&'a str>,
            used: &mut usize,
            context: &Context,
        ) -> Result<(), EngineError> {
            for value in input {
                match value {
                    Value::Null | Value::NoOutput => {}
                    Value::String(text) => {
                        *used = used
                            .checked_add(text.len())
                            .filter(|size| *size <= context.limits.max_output_bytes)
                            .ok_or_else(|| EngineError::new("Content byte limit exceeded"))?;
                        if values.len() >= context.limits.max_values {
                            return Err(EngineError::new("Input value limit exceeded"));
                        }
                        values.push(text);
                    }
                    Value::Array(input) => collect(input, values, used, context)?,
                    _ => return Err(EngineError::new("Select-String input must be strings")),
                }
            }
            Ok(())
        }
        let mut values = Vec::new();
        collect(input, &mut values, &mut 0, context)?;
        if matcher.source("InputStream", values.into_iter(), &mut output, context)? {
            return Ok(output);
        }
    }
    if file_input && flag(args, "quiet") {
        push_value(
            &mut output,
            Value::Bool(false),
            5,
            &mut matcher.used,
            context,
        )?;
    }
    Ok(output)
}

pub fn execute(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: &mut Context,
) -> Result<CommandOutput, EngineError> {
    context.check_cancelled()?;
    match name.to_ascii_lowercase().as_str() {
        "get-content" => get_content(args, context),
        "set-content" => write_content("set-content", args, input, context),
        "add-content" => write_content("add-content", args, input, context),
        "out-file" => write_content("out-file", args, input, context),
        "select-string" => select_string(args, input, context),
        _ => Err(EngineError::new(format!(
            "Unsupported content command: {name}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let parent = std::env::temp_dir();
            loop {
                let root = parent.join(format!(
                    "native-content-fixture-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match std::fs::create_dir(&root) {
                    Ok(()) => return Self(root.join("content.txt")),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("Cannot create an owned content fixture: {error}"),
                }
            }
        }
        fn args(&self) -> BoundArgs {
            BoundArgs {
                positional: vec![Value::String(self.0.to_str().unwrap().into())],
                ..Default::default()
            }
        }
        fn context(&self) -> Context {
            let mut environment = std::env::vars_os().collect::<BTreeMap<_, _>>();
            environment.insert("TMP".into(), self.0.parent().unwrap().into());
            environment.insert("TEMP".into(), self.0.parent().unwrap().into());
            Context::from_snapshot(self.0.parent().unwrap().into(), environment)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.0.exists() {
                std::fs::remove_file(&self.0).unwrap();
            }
            let root = self.0.parent().unwrap();
            if root.exists() {
                std::fs::remove_dir(root).unwrap();
            }
        }
    }

    #[test]
    fn totalcount_integer_widths_do_not_open_files_for_zero() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        let mut args = fixture.args();
        for value in [Value::Int32(0), Value::Int(0), Value::UInt64(0)] {
            args.named.insert("totalcount".into(), value);
            let result = execute("get-content", &args, &[], &mut context).unwrap();
            assert!(result.values.is_empty() && result.errors.is_empty());
            assert!(LineSource::new(&args, &context)
                .unwrap()
                .next(&context)
                .unwrap()
                .is_none());
            assert!(!fixture.0.exists());
        }
    }

    #[test]
    fn exact_lines_empty_and_raw_bom() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        let mut args = fixture.args();
        std::fs::write(&fixture.0, b"a\r\nb\nc\rd\r\n\r\n").unwrap();
        let result = execute("get-content", &args, &[], &mut context).unwrap();
        assert_eq!(
            result.values,
            ["a", "b", "c", "d", ""].map(|s| Value::String(s.into()))
        );
        args.named.insert("RaW".into(), Value::Bool(true));
        assert_eq!(
            execute("get-content", &args, &[], &mut context)
                .unwrap()
                .values,
            [Value::String("a\r\nb\nc\rd\r\n\r\n".into())]
        );
        for bytes in [&[][..], &[0xef, 0xbb, 0xbf][..], &[0xff, 0xfe][..]] {
            std::fs::write(&fixture.0, bytes).unwrap();
            assert!(execute("get-content", &args, &[], &mut context)
                .unwrap()
                .values
                .is_empty());
        }
    }

    #[test]
    fn content_append_detects_bom_and_does_not_invent_newlines() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        let mut args = fixture.args();
        args.named
            .insert("EnCoDiNg".into(), Value::String("Unicode".into()));
        args.named.insert("NoNewline".into(), Value::Bool(true));
        execute(
            "set-content",
            &args,
            &[Value::String("a".into())],
            &mut context,
        )
        .unwrap();
        assert_eq!(std::fs::read(&fixture.0).unwrap(), [0xff, 0xfe, b'a', 0]);
        args.named
            .insert("EnCoDiNg".into(), Value::String("UTF8".into()));
        execute(
            "add-content",
            &args,
            &[Value::String("b".into())],
            &mut context,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&fixture.0).unwrap(),
            [0xff, 0xfe, b'a', 0, b'b', 0]
        );
        args.named.remove("NoNewline");
        execute(
            "add-content",
            &args,
            &[Value::String("c".into())],
            &mut context,
        )
        .unwrap();
        let expected = encode(&format!("abc{NEWLINE}"), Encoding::Utf16Le, true, 100).unwrap();
        assert_eq!(std::fs::read(&fixture.0).unwrap(), expected);
    }

    #[test]
    fn strict_decoding_rejects_bad_bytes_and_unsupported_boms() {
        assert!(decode(&[0xff], Encoding::Utf8, 100).is_err());
        assert!(decode(&[0xff, 0xfe, 0, 0], Encoding::Utf8, 100).is_err());
        assert!(decode(&[0xff, 0xfe, 0, 0xd8], Encoding::Utf8, 100).is_err());
        assert_eq!(
            decode(&[0xfe, 0xff, 0, b'x'], Encoding::Utf8, 100).unwrap(),
            "x"
        );
        assert_eq!(
            decode(&[0xff, 0xfe, 0x3d, 0xd8, 0, 0xde], Encoding::Utf8, 100).unwrap(),
            "😀"
        );
    }

    #[test]
    fn total_count_and_nonterminating_missing_file() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        std::fs::write(&fixture.0, b"a\nb").unwrap();
        let mut args = fixture.args();
        args.named.insert("TOTALCOUNT".into(), Value::Int(1));
        assert_eq!(
            execute("get-content", &args, &[], &mut context)
                .unwrap()
                .values,
            [Value::String("a".into())]
        );
        args.named.clear();
        assert_eq!(
            execute("get-content", &args, &[], &mut context)
                .unwrap()
                .values,
            [Value::String("a".into()), Value::String("b".into())]
        );
        std::fs::remove_file(&fixture.0).unwrap();
        let result = execute("get-content", &args, &[], &mut context).unwrap();
        assert_eq!(result.errors.len(), 1);
        assert!(result.values.is_empty());
    }

    #[test]
    fn simple_match_closed_records_quiet_and_no_match() {
        let mut context = Context::current().unwrap();
        let mut args = BoundArgs::default();
        args.named
            .insert("PaTtErN".into(), Value::String("A.".into()));
        args.named.insert("SimpleMatch".into(), Value::Bool(true));
        let input = [Value::String("a.".into()), Value::String("aa".into())];
        let result = execute("select-string", &args, &input, &mut context).unwrap();
        assert_eq!(result.values.len(), 1);
        assert!(matches!(
            &result.values[0],
            Value::Object(NativeObject {
                kind: ObjectKind::Match,
                ..
            })
        ));
        assert_eq!(
            result.values[0].property("LineNumber"),
            Some(&Value::UInt64(1))
        );
        assert_eq!(
            result.values[0].property("Path"),
            Some(&Value::String("InputStream".into()))
        );
        args.named.insert("Quiet".into(), Value::Bool(true));
        assert_eq!(
            execute("select-string", &args, &input, &mut context)
                .unwrap()
                .values,
            [Value::Bool(true)]
        );
        args.named.insert("CaseSensitive".into(), Value::Bool(true));
        assert!(execute("select-string", &args, &input, &mut context)
            .unwrap()
            .values
            .is_empty());
    }

    #[test]
    fn rejected_input_preserves_file_and_respects_limits() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        std::fs::write(&fixture.0, b"preserve").unwrap();
        let mut args = fixture.args();
        args.named
            .insert("encoding".into(), Value::String("ascii".into()));
        assert!(execute(
            "set-content",
            &args,
            &[Value::String("x".into())],
            &mut context
        )
        .is_err());
        args.named.clear();
        context.limits.max_output_bytes = 1;
        assert!(execute(
            "set-content",
            &args,
            &[Value::String("xx".into())],
            &mut context
        )
        .is_err());
        assert_eq!(std::fs::read(&fixture.0).unwrap(), b"preserve");
    }

    #[test]
    fn named_path_leaves_first_positional_for_value() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        let mut args = BoundArgs::default();
        args.named.insert(
            "LiteralPath".into(),
            Value::String(fixture.0.to_str().unwrap().into()),
        );
        args.positional.push(Value::String("explicit".into()));
        execute(
            "set-content",
            &args,
            &[Value::String("ignored".into())],
            &mut context,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&fixture.0).unwrap(),
            format!("explicit{NEWLINE}").as_bytes()
        );
    }

    #[test]
    fn quiet_file_no_match_is_false_but_pipeline_no_match_is_empty() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        std::fs::write(&fixture.0, b"haystack").unwrap();
        let mut args = BoundArgs::default();
        args.named
            .insert("pattern".into(), Value::String("needle".into()));
        args.named.insert("quiet".into(), Value::Bool(true));
        args.named.insert("simplematch".into(), Value::Bool(true));
        args.positional = fixture.args().positional;
        assert_eq!(
            execute("select-string", &args, &[], &mut context)
                .unwrap()
                .values,
            [Value::Bool(false)]
        );
        args.positional.clear();
        assert!(execute(
            "select-string",
            &args,
            &[Value::String("haystack".into())],
            &mut context
        )
        .unwrap()
        .values
        .is_empty());
    }

    #[test]
    fn outfile_empty_unicode_and_encoding_mismatch_append() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        let mut args = fixture.args();
        args.named
            .insert("encoding".into(), Value::String("unicode".into()));
        execute("out-file", &args, &[], &mut context).unwrap();
        assert!(std::fs::read(&fixture.0).unwrap().is_empty());
        execute("out-file", &args, &[Value::Null], &mut context).unwrap();
        assert_eq!(std::fs::read(&fixture.0).unwrap(), [0xff, 0xfe]);
        args.named.insert("nonewline".into(), Value::Bool(true));
        execute(
            "out-file",
            &args,
            &[Value::String("a".into())],
            &mut context,
        )
        .unwrap();
        args.named
            .insert("encoding".into(), Value::String("utf8".into()));
        args.named.insert("append".into(), Value::Bool(true));
        execute(
            "out-file",
            &args,
            &[Value::String("b".into())],
            &mut context,
        )
        .unwrap();
        // Unlike Add-Content, Out-File -Append uses the requested encoding.
        assert_eq!(
            std::fs::read(&fixture.0).unwrap(),
            [0xff, 0xfe, b'a', 0, b'b']
        );
    }

    #[test]
    fn literalpath_does_not_expand_brackets() {
        let fixture = Fixture::new();
        let path = fixture
            .0
            .with_file_name(format!("native-content-test-[{}].txt", std::process::id()));
        let fixture = Fixture(path);
        let mut context = fixture.context();
        let mut args = BoundArgs::default();
        args.named.insert(
            "literalpath".into(),
            Value::String(fixture.0.to_str().unwrap().into()),
        );
        execute(
            "set-content",
            &args,
            &[Value::String("x".into())],
            &mut context,
        )
        .unwrap();
        assert_eq!(
            execute("get-content", &args, &[], &mut context)
                .unwrap()
                .values,
            [Value::String("x".into())]
        );
    }

    #[test]
    fn static_validation_rejects_unsupported_encoding_without_reading_files() {
        let context = Context::current().unwrap();
        let command = Command {
            name: "get-content".into(),
            arguments: vec![
                Argument::Positional(Expr::Literal(Value::String("not-created-yet.txt".into()))),
                Argument::Named(
                    "Encoding".into(),
                    Some(Expr::Literal(Value::String("ascii".into()))),
                ),
            ],
        };
        assert!(validate(&command, &context).is_err());
        let command = Command {
            arguments: command.arguments[..1].to_vec(),
            ..command
        };
        assert!(validate(&command, &context).is_ok());
        assert!(!match_text_profile("a\0b"));
        assert!(!match_text_profile("café"));
    }

    #[test]
    fn append_rejects_invalid_existing_text_without_modifying_it() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        std::fs::write(&fixture.0, [0xff]).unwrap();
        assert!(execute(
            "add-content",
            &fixture.args(),
            &[Value::String("x".into())],
            &mut context
        )
        .is_err());
        assert_eq!(std::fs::read(&fixture.0).unwrap(), [0xff]);
        context.limits.max_output_bytes = 1;
        std::fs::remove_file(&fixture.0).unwrap();
        assert!(execute("get-content", &fixture.args(), &[], &mut context).is_err());
    }
}
