// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;

enum Part<'a> {
    Text(&'a str),
    Argument(usize),
}

fn parts(template: &str, count: usize) -> Result<Vec<Part<'_>>, EngineError> {
    let mut parts = Vec::new();
    let mut offset = 0;
    while offset < template.len() {
        let rest = &template[offset..];
        let end = rest.find(['{', '}']).unwrap_or(rest.len());
        if end > 0 {
            parts.push(Part::Text(&rest[..end]));
            offset += end;
            continue;
        }
        if rest.starts_with("{{") || rest.starts_with("}}") {
            parts.push(Part::Text(&rest[..1]));
            offset += 2;
        } else if let Some(rest) = rest.strip_prefix('{') {
            let end = rest
                .find('}')
                .ok_or_else(|| EngineError::new("unclosed format item"))?;
            let index = &rest[..end];
            if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(EngineError::new(
                    "only unadorned numeric format items are supported",
                ));
            }
            let index: usize = index
                .parse()
                .map_err(|_| EngineError::new("format index overflow"))?;
            if index >= count {
                return Err(EngineError::new("format index exceeds argument count"));
            }
            parts.push(Part::Argument(index));
            offset += end + 2;
        } else {
            return Err(EngineError::new("unescaped closing format brace"));
        }
    }
    Ok(parts)
}

pub(crate) fn validate_format(template: &str, count: usize) -> Result<(), EngineError> {
    parts(template, count).map(|_| ())
}

pub(crate) fn format_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::Null
            | Value::String(_)
            | Value::Int32(_)
            | Value::Int(_)
            | Value::UInt64(_)
            | Value::Bool(_)
    )
}

pub(crate) fn format(
    template: &Value,
    arguments: &Value,
    maximum: usize,
) -> Result<Value, EngineError> {
    let Value::String(template) = template else {
        return Err(EngineError::new("format template must be a string"));
    };
    let arguments = match arguments {
        Value::Array(values) => values.as_slice(),
        value => std::slice::from_ref(value),
    };
    if !arguments.iter().all(format_scalar) {
        return Err(EngineError::new(
            "format arguments must be strings, integers, Boolean or null",
        ));
    }
    let mut output = String::new();
    for part in parts(template, arguments.len())? {
        let text = match part {
            Part::Text(text) => text.to_owned(),
            Part::Argument(index) => arguments[index].text()?,
        };
        if output
            .len()
            .checked_add(text.len())
            .is_none_or(|length| length > maximum)
        {
            return Err(EngineError::new("formatted string byte limit exceeded"));
        }
        output.push_str(&text);
    }
    Ok(Value::String(output))
}

pub(crate) fn session_identity() -> Result<String, EngineError> {
    static IDENTITY: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
    IDENTITY
        .get_or_init(new_identity)
        .clone()
        .map_err(EngineError::new)
}

#[cfg(windows)]
fn new_identity() -> Result<String, String> {
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }
    struct Module(*mut c_void);
    impl Drop for Module {
        fn drop(&mut self) {
            // SAFETY: this Module owns one successful LoadLibraryExW reference.
            unsafe { FreeLibrary(self.0) };
        }
    }
    let name: Vec<_> = "rpcrt4.dll\0".encode_utf16().collect();
    // SAFETY: the name is NUL-terminated; LOAD_LIBRARY_SEARCH_SYSTEM32 prevents
    // the current directory or executable directory from supplying the module.
    let module = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), 0x800) };
    if module.is_null() {
        return Err(format!(
            "native UUID library load failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let module = Module(module);
    // SAFETY: the module is alive and the exported name is NUL-terminated.
    let symbol = unsafe { GetProcAddress(module.0, c"UuidCreate".as_ptr()) };
    if symbol.is_null() {
        return Err(format!(
            "native UUID API lookup failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: UuidCreate has this documented system ABI and UUID layout.
    let create: unsafe extern "system" fn(*mut Guid) -> u32 =
        unsafe { std::mem::transmute(symbol) };
    let mut guid = Guid {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };
    // SAFETY: UuidCreate writes one GUID while the module remains loaded.
    let status = unsafe { create(&mut guid) };
    // RPC_S_UUID_LOCAL_ONLY still guarantees uniqueness on this computer.
    if status != 0 && status != 1824 {
        return Err(format!(
            "native session UUID generation failed: {status:#x}"
        ));
    }
    let [a, b, c, d, e, f, g, h] = guid.data4;
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{a:02x}{b:02x}-{c:02x}{d:02x}{e:02x}{f:02x}{g:02x}{h:02x}",
        guid.data1, guid.data2, guid.data3
    ))
}

#[cfg(not(windows))]
fn new_identity() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| format!("native session UUID generation failed: {error}"))?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_format_limits_count_utf8_bytes_and_rendered_escapes() {
        let template = Value::String("{{{0}}}".into());
        let argument = Value::String("\u{20ac}".into());
        assert_eq!(
            format(&template, &argument, 5).unwrap(),
            Value::String("{\u{20ac}}".into())
        );
        assert_eq!(
            format(&template, &argument, 4).unwrap_err().message,
            "formatted string byte limit exceeded"
        );
    }
}
