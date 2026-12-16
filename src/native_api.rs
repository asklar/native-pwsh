// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ResultType {
    Text,
    Integer,
    Boolean,
    Object(ApiType),
    Void,
}

enum Entry {
    Configuration(Value),
    Process(crate::process::OwnedProcess),
}
#[derive(Default)]
pub(crate) struct Heap {
    entries: BTreeMap<u64, Entry>,
    next: u64,
    bytes: usize,
}
impl std::fmt::Debug for Heap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeApiHeap")
            .field("entries", &self.entries.len())
            .finish()
    }
}

fn error(message: &str) -> EngineError {
    EngineError::new(message)
}
fn object(kind: ApiType, fields: BTreeMap<String, Value>) -> Value {
    Value::Object(NativeObject::new(ObjectKind::Api(kind), fields))
}
pub(crate) fn kind(value: &Value) -> Option<ApiType> {
    if let Value::Object(NativeObject {
        kind: ObjectKind::Api(kind),
        ..
    }) = value
    {
        Some(*kind)
    } else {
        None
    }
}
fn string(value: &Value) -> Result<&str, EngineError> {
    if let Value::String(value) = value {
        Ok(value)
    } else {
        Err(error("native API argument must be a string"))
    }
}
fn environment_type(name: &str) -> bool {
    name.eq_ignore_ascii_case("System.Environment") || name.eq_ignore_ascii_case("Environment")
}
fn process_type(name: &str) -> bool {
    name.eq_ignore_ascii_case("System.Diagnostics.Process")
}
fn configuration_type(name: &str) -> bool {
    name.eq_ignore_ascii_case("System.Diagnostics.ProcessStartInfo")
}

pub(crate) fn console_write_line(ty: &str, name: &str) -> bool {
    (ty.eq_ignore_ascii_case("Console") || ty.eq_ignore_ascii_case("System.Console"))
        && name.eq_ignore_ascii_case("WriteLine")
}

pub(crate) fn automatic_type(name: &str) -> Option<ResultType> {
    match name.to_ascii_lowercase().as_str() {
        "pid" => Some(ResultType::Integer),
        "psversiontable" => Some(ResultType::Object(ApiType::NativeVersionTable)),
        "executioncontext" => Some(ResultType::Object(ApiType::NativeExecutionContext)),
        _ => None,
    }
}

pub(crate) fn automatic(name: &str) -> Option<Value> {
    match automatic_type(name)? {
        ResultType::Integer => Some(Value::Int32(std::process::id() as i32)),
        ResultType::Object(kind) => Some(object(kind, BTreeMap::new())),
        _ => None,
    }
}

pub(crate) fn static_property_type(ty: &str, member: &str) -> Result<ResultType, EngineError> {
    if (ty.eq_ignore_ascii_case("runspace")
        || ty.eq_ignore_ascii_case("System.Management.Automation.Runspaces.Runspace"))
        && member.eq_ignore_ascii_case("DefaultRunspace")
    {
        return Ok(ResultType::Object(ApiType::NativeRunspace));
    }
    if environment_type(ty) {
        return match member.to_ascii_lowercase().as_str() {
            "osversion" => Ok(ResultType::Object(ApiType::OperatingSystem)),
            "processid" => Ok(ResultType::Integer),
            "processpath" | "newline" => Ok(ResultType::Text),
            "is64bitprocess" | "is64bitoperatingsystem" => Ok(ResultType::Boolean),
            _ => Err(error(
                "static member is outside the native Environment allowlist",
            )),
        };
    }
    Err(error("static type is outside the native API allowlist"))
}

pub(crate) fn property_type(kind: ApiType, name: &str) -> Result<ResultType, EngineError> {
    match (kind, name.to_ascii_lowercase().as_str()) {
        (ApiType::NativeVersionTable, "psversion") => Ok(ResultType::Text),
        (ApiType::NativeExecutionContext, "sessionstate") => {
            Ok(ResultType::Object(ApiType::NativeSessionState))
        }
        (ApiType::NativeSessionState, "path") => Ok(ResultType::Object(ApiType::NativePath)),
        (ApiType::NativePath, "currentlocation") => Ok(ResultType::Object(ApiType::NativeLocation)),
        (ApiType::NativeLocation, "providerpath") | (ApiType::NativeRunspace, "instanceid") => {
            Ok(ResultType::Text)
        }
        (ApiType::OperatingSystem, "version") => Ok(ResultType::Object(ApiType::Version)),
        (ApiType::Version, "major" | "minor" | "build" | "revision")
        | (ApiType::Process | ApiType::ChildProcess, "id")
        | (ApiType::ChildProcess, "exitcode") => Ok(ResultType::Integer),
        (ApiType::Process | ApiType::ChildProcess, "processname") => Ok(ResultType::Text),
        (ApiType::Process | ApiType::ChildProcess, "hasexited") => Ok(ResultType::Boolean),
        (ApiType::ProcessStartInfo, "filename" | "workingdirectory") => Ok(ResultType::Text),
        (ApiType::ProcessStartInfo, "useshellexecute" | "createnowindow") => {
            Ok(ResultType::Boolean)
        }
        (ApiType::ProcessStartInfo, "argumentlist") => {
            Ok(ResultType::Object(ApiType::ArgumentList))
        }
        _ => Err(error("instance member is outside the native API allowlist")),
    }
}

pub(crate) fn configuration(arguments: &[Value]) -> Result<Value, EngineError> {
    if arguments.len() > 1 {
        return Err(error(
            "ProcessStartInfo.new supports zero or one filename argument",
        ));
    }
    let filename = arguments.first().map(string).transpose()?.unwrap_or("");
    Ok(object(
        ApiType::ProcessStartInfo,
        BTreeMap::from([
            ("FileName".into(), Value::String(filename.into())),
            ("WorkingDirectory".into(), Value::String(String::new())),
            ("UseShellExecute".into(), Value::Bool(false)),
            ("CreateNoWindow".into(), Value::Bool(false)),
            ("ArgumentList".into(), Value::Array(Vec::new())),
        ]),
    ))
}

pub(crate) fn configure(
    value: &mut Value,
    member: &str,
    argument: Value,
) -> Result<(), EngineError> {
    let Value::Object(object) = value else {
        return Err(error("configuration receiver is not ProcessStartInfo"));
    };
    if object.kind != ObjectKind::Api(ApiType::ProcessStartInfo) {
        return Err(error(
            "only ProcessStartInfo supports native API property assignment",
        ));
    }
    let key = match member.to_ascii_lowercase().as_str() {
        "filename" => {
            string(&argument)?;
            "FileName"
        }
        "workingdirectory" => {
            string(&argument)?;
            "WorkingDirectory"
        }
        "useshellexecute" if argument == Value::Bool(false) => "UseShellExecute",
        "createnowindow" if matches!(argument, Value::Bool(_)) => "CreateNoWindow",
        _ => {
            return Err(error(
                "unsupported ProcessStartInfo property or value; ShellExecute is not permitted",
            ))
        }
    };
    object.fields.insert(key.into(), argument);
    Ok(())
}
pub(crate) fn add_argument(
    value: &mut Value,
    argument: Value,
    limits: &Limits,
) -> Result<(), EngineError> {
    let text = string(&argument)?;
    if text.contains('\0') {
        return Err(error("process argument contains NUL"));
    }
    let Value::Object(object) = value else {
        return Err(error("invalid ArgumentList receiver"));
    };
    let Some(Value::Array(arguments)) = object.fields.get_mut("ArgumentList") else {
        return Err(error("invalid ProcessStartInfo argument list"));
    };
    if arguments.len() >= limits.max_values {
        return Err(error("process argument count limit exceeded"));
    }
    let bytes = arguments
        .iter()
        .try_fold(text.len(), |sum, value| {
            sum.checked_add(string(value).ok()?.len())
        })
        .filter(|sum| *sum <= limits.max_source_bytes)
        .ok_or_else(|| error("process argument byte limit exceeded"))?;
    let _ = bytes;
    arguments.push(argument);
    Ok(())
}
pub(crate) fn validate_launch(value: &Value, context: &Context) -> Result<(), EngineError> {
    if kind(value) != Some(ApiType::ProcessStartInfo) {
        return Err(error(
            "Process.Start requires a statically proven ProcessStartInfo",
        ));
    }
    let path = string(
        value
            .property("FileName")
            .ok_or_else(|| error("missing FileName"))?,
    )?;
    if !std::path::Path::new(path).is_absolute() {
        return Err(error("ProcessStartInfo.FileName must be an absolute native executable path; implicit .NET executable search is not qualified"));
    }
    crate::process::resolve_executable(path, context).map_err(|why| error(&why.reason))?;
    let cwd = string(
        value
            .property("WorkingDirectory")
            .ok_or_else(|| error("missing WorkingDirectory"))?,
    )?;
    if !cwd.is_empty() {
        if !std::path::Path::new(cwd).is_absolute() {
            return Err(error("ProcessStartInfo.WorkingDirectory must be absolute"));
        }
        let path = crate::intrinsics::content::literal_path(cwd, context)?;
        if !path.is_dir() {
            return Err(error(
                "ProcessStartInfo.WorkingDirectory is not an existing directory",
            ));
        }
    }
    Ok(())
}
pub(crate) fn static_call_type(
    ty: &str,
    name: &str,
    arguments: &[Value],
    context: &Context,
) -> Result<ResultType, EngineError> {
    if environment_type(ty)
        && name.eq_ignore_ascii_case("GetEnvironmentVariable")
        && arguments.len() == 1
    {
        if string(&arguments[0])?.contains('\0') {
            return Err(error("environment name contains NUL"));
        }
        return Ok(ResultType::Text);
    }
    if process_type(ty) && name.eq_ignore_ascii_case("GetCurrentProcess") && arguments.is_empty() {
        return Ok(ResultType::Object(ApiType::Process));
    }
    if configuration_type(ty) && name.eq_ignore_ascii_case("new") {
        configuration(arguments)?;
        return Ok(ResultType::Object(ApiType::ProcessStartInfo));
    }
    if process_type(ty) && name.eq_ignore_ascii_case("Start") && arguments.len() == 1 {
        validate_launch(&arguments[0], context)?;
        return Ok(ResultType::Object(ApiType::ChildProcess));
    }
    Err(error(
        "static method or overload is outside the native API allowlist",
    ))
}
pub(crate) fn method_type(
    kind: ApiType,
    name: &str,
    arguments: &[Value],
) -> Result<ResultType, EngineError> {
    match (kind, name.to_ascii_lowercase().as_str(), arguments) {
        (ApiType::Version, "tostring", []) => Ok(ResultType::Text),
        (ApiType::ChildProcess, "waitforexit", []) => Ok(ResultType::Void),
        (ApiType::ArgumentList, "add", [argument]) => {
            string(argument)?;
            Ok(ResultType::Void)
        }
        _ => Err(error(
            "instance method or overload is outside the native API allowlist",
        )),
    }
}

pub(crate) fn static_property(
    ty: &str,
    name: &str,
    context: &Context,
) -> Result<Value, EngineError> {
    static_property_type(ty, name)?;
    match name.to_ascii_lowercase().as_str() {
        "defaultrunspace" => Ok(object(ApiType::NativeRunspace, BTreeMap::new())),
        "osversion" => Ok(object(
            ApiType::OperatingSystem,
            BTreeMap::from([("Version".into(), os_version()?)]),
        )),
        "processid" => Ok(Value::Int32(std::process::id() as i32)),
        "processpath" => Ok(Value::String(
            std::env::current_exe()?
                .to_str()
                .ok_or_else(|| error("process path is not Unicode"))?
                .into(),
        )),
        "newline" => Ok(Value::String(
            if cfg!(windows) { "\r\n" } else { "\n" }.into(),
        )),
        "is64bitprocess" => Ok(Value::Bool(usize::BITS == 64)),
        "is64bitoperatingsystem" => {
            if usize::BITS != 64 {
                return Err(error(
                    "OS architecture query is not qualified for 32-bit native builds",
                ));
            }
            Ok(Value::Bool(true))
        }
        _ => {
            let _ = context;
            unreachable!()
        }
    }
}
fn heap(context: &mut Context) -> Arc<Mutex<Heap>> {
    context
        .api
        .get_or_insert_with(|| Arc::new(Mutex::new(Heap::default())))
        .clone()
}
fn insert(entry: Entry, kind: ApiType, context: &mut Context) -> Result<Value, EngineError> {
    let shared = heap(context);
    let mut heap = shared
        .lock()
        .map_err(|_| error("native API state lock poisoned"))?;
    if heap.entries.len() >= context.limits.max_values {
        return Err(error("native API object limit exceeded"));
    }
    let bytes = match &entry {
        Entry::Configuration(value) => crate::eval::size(value, context.limits.max_depth)?.1,
        Entry::Process(_) => 4096,
    };
    heap.bytes = heap
        .bytes
        .checked_add(bytes)
        .filter(|bytes| *bytes <= context.limits.max_output_bytes)
        .ok_or_else(|| error("native API retained-byte limit exceeded"))?;
    heap.next = heap
        .next
        .checked_add(1)
        .ok_or_else(|| error("native API identity overflow"))?;
    let id = heap.next;
    heap.entries.insert(id, entry);
    let Value::Object(mut object) = object(kind, BTreeMap::new()) else {
        unreachable!()
    };
    object.handle = Some(id);
    Ok(Value::Object(object))
}
pub(crate) fn snapshot(value: &Value, context: &Context) -> Result<Value, EngineError> {
    let Value::Object(object) = value else {
        return Ok(value.clone());
    };
    if object.kind != ObjectKind::Api(ApiType::ProcessStartInfo) {
        return Ok(value.clone());
    }
    let Some(id) = object.handle else {
        return Ok(value.clone());
    };
    let heap = context
        .api
        .as_ref()
        .ok_or_else(|| error("native API state unavailable"))?
        .lock()
        .map_err(|_| error("native API state lock poisoned"))?;
    match heap.entries.get(&id) {
        Some(Entry::Configuration(value)) => Ok(value.clone()),
        _ => Err(error("invalid native configuration handle")),
    }
}
pub(crate) fn static_call(
    ty: &str,
    name: &str,
    arguments: &[Value],
    context: &mut Context,
) -> Result<Value, EngineError> {
    if process_type(ty) && name.eq_ignore_ascii_case("Start") && arguments.len() == 1 {
        let config = snapshot(&arguments[0], context)?;
        validate_launch(&config, context)?;
        let child = crate::process::OwnedProcess::start(&config, context)?;
        return insert(Entry::Process(child), ApiType::ChildProcess, context);
    }
    static_call_type(ty, name, arguments, context)?;
    if environment_type(ty) {
        return Ok(context
            .env(string(&arguments[0])?)
            .and_then(|value| value.to_str())
            .map(|value| Value::String(value.into()))
            .unwrap_or(Value::Null));
    }
    if configuration_type(ty) {
        return insert(
            Entry::Configuration(configuration(arguments)?),
            ApiType::ProcessStartInfo,
            context,
        );
    }
    let executable = std::env::current_exe()?;
    let name = executable
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| error("process name is not Unicode"))?;
    Ok(object(
        ApiType::Process,
        BTreeMap::from([
            ("Id".into(), Value::Int32(std::process::id() as i32)),
            ("ProcessName".into(), Value::String(name.into())),
            ("HasExited".into(), Value::Bool(false)),
        ]),
    ))
}
pub(crate) fn member(value: &Value, name: &str, context: &Context) -> Result<Value, EngineError> {
    let kind = kind(value).ok_or_else(|| error("not a native API receiver"))?;
    property_type(kind, name)?;
    match kind {
        ApiType::NativeVersionTable => return Ok(Value::String(env!("CARGO_PKG_VERSION").into())),
        ApiType::NativeExecutionContext => {
            return Ok(object(ApiType::NativeSessionState, BTreeMap::new()))
        }
        ApiType::NativeSessionState => return Ok(object(ApiType::NativePath, BTreeMap::new())),
        ApiType::NativePath => {
            let path = context
                .cwd
                .to_str()
                .ok_or_else(|| error("current location is not Unicode"))?;
            return Ok(object(
                ApiType::NativeLocation,
                BTreeMap::from([("ProviderPath".into(), Value::String(path.into()))]),
            ));
        }
        ApiType::NativeRunspace => return crate::startup::session_identity().map(Value::String),
        _ => {}
    }
    let Value::Object(object) = value else {
        unreachable!()
    };
    if let Some(id) = object.handle {
        let shared = context
            .api
            .as_ref()
            .ok_or_else(|| error("native API state unavailable"))?;
        let mut heap = shared
            .lock()
            .map_err(|_| error("native API state lock poisoned"))?;
        return match heap.entries.get_mut(&id) {
            Some(Entry::Configuration(config)) if name.eq_ignore_ascii_case("ArgumentList") => {
                let Value::Object(mut list) = self::object(ApiType::ArgumentList, BTreeMap::new())
                else {
                    unreachable!()
                };
                list.handle = Some(id);
                let _ = config;
                Ok(Value::Object(list))
            }
            Some(Entry::Configuration(config)) => config
                .property(name)
                .cloned()
                .ok_or_else(|| error("unknown configuration field")),
            Some(Entry::Process(child)) => child.member(name),
            _ => Err(error("invalid native API handle")),
        };
    }
    value
        .property(name)
        .cloned()
        .ok_or_else(|| error("native API property is unavailable on this object"))
}
pub(crate) fn set_member(
    receiver: &Value,
    name: &str,
    value: Value,
    context: &mut Context,
) -> Result<(), EngineError> {
    let Value::Object(object) = receiver else {
        return Err(error("invalid native setter receiver"));
    };
    let id = object
        .handle
        .ok_or_else(|| error("native setter requires a reference object"))?;
    let shared = context
        .api
        .as_ref()
        .ok_or_else(|| error("native API state unavailable"))?;
    let mut heap = shared
        .lock()
        .map_err(|_| error("native API state lock poisoned"))?;
    let remaining = context.limits.max_output_bytes.saturating_sub(heap.bytes);
    match heap.entries.get_mut(&id) {
        Some(Entry::Configuration(config)) => {
            let before = crate::eval::size(config, context.limits.max_depth)?.1;
            let mut next = config.clone();
            configure(&mut next, name, value)?;
            let after = crate::eval::size(&next, context.limits.max_depth)?.1;
            if after > remaining.saturating_add(before) {
                return Err(error("native API retained-byte limit exceeded"));
            }
            *config = next;
            heap.bytes = heap.bytes - before + after;
            Ok(())
        }
        _ => Err(error("only ProcessStartInfo properties are mutable")),
    }
}
pub(crate) fn method(
    receiver: &Value,
    name: &str,
    arguments: &[Value],
    context: &mut Context,
) -> Result<Value, EngineError> {
    let kind = kind(receiver).ok_or_else(|| error("invalid native method receiver"))?;
    method_type(kind, name, arguments)?;
    if kind == ApiType::Version {
        return Ok(Value::String(
            ["Major", "Minor", "Build", "Revision"]
                .iter()
                .map(|name| {
                    receiver
                        .property(name)
                        .ok_or_else(|| error("invalid version component"))?
                        .text()
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("."),
        ));
    }
    let Value::Object(object) = receiver else {
        unreachable!()
    };
    let id = object
        .handle
        .ok_or_else(|| error("method requires a launched process or argument-list reference"))?;
    let shared = context
        .api
        .as_ref()
        .ok_or_else(|| error("native API state unavailable"))?
        .clone();
    let mut heap = shared
        .lock()
        .map_err(|_| error("native API state lock poisoned"))?;
    let remaining = context.limits.max_output_bytes.saturating_sub(heap.bytes);
    match heap.entries.get_mut(&id) {
        Some(Entry::Configuration(config)) if kind == ApiType::ArgumentList => {
            let before = crate::eval::size(config, context.limits.max_depth)?.1;
            let mut next = config.clone();
            add_argument(&mut next, arguments[0].clone(), &context.limits)?;
            let after = crate::eval::size(&next, context.limits.max_depth)?.1;
            if after > remaining.saturating_add(before) {
                return Err(error("native API retained-byte limit exceeded"));
            }
            *config = next;
            heap.bytes = heap.bytes - before + after;
        }
        Some(Entry::Process(child)) if kind == ApiType::ChildProcess => child.wait(context)?,
        _ => return Err(error("invalid method handle")),
    }
    Ok(Value::NoOutput)
}

pub(crate) fn cancel_running(context: &Context) -> Result<(), EngineError> {
    let Some(heap) = &context.api else {
        return Ok(());
    };
    let mut heap = heap
        .lock()
        .map_err(|_| error("native API state lock poisoned"))?;
    for entry in heap.entries.values_mut() {
        if let Entry::Process(child) = entry {
            child.cancel()?;
        }
    }
    Ok(())
}

fn os_version() -> Result<Value, EngineError> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct OsVersion {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform: u32,
            service_pack: [u16; 128],
        }
        #[link(name = "ntdll")]
        extern "system" {
            fn RtlGetVersion(version: *mut OsVersion) -> i32;
        }
        let mut version = OsVersion {
            size: std::mem::size_of::<OsVersion>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            service_pack: [0; 128],
        };
        // SAFETY: version is the correctly sized writable OSVERSIONINFOW structure.
        if unsafe { RtlGetVersion(&mut version) } < 0 {
            return Err(error("Windows OS version query failed"));
        }
        Ok(object(
            ApiType::Version,
            BTreeMap::from([
                ("Major".into(), Value::Int32(version.major as i32)),
                ("Minor".into(), Value::Int32(version.minor as i32)),
                ("Build".into(), Value::Int32(version.build as i32)),
                ("Revision".into(), Value::Int32(0)),
            ]),
        ))
    }
    #[cfg(not(windows))]
    Err(error(
        "native OSVersion is currently qualified only on Windows",
    ))
}
