// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::SystemTime;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    NoOutput,
    Null,
    Bool(bool),
    Int32(i32),
    Int(i64),
    UInt64(u64),
    Float(f64),
    BigInt(String),
    DateTime(NativeDateTime),
    String(String),
    Array(Vec<Value>),
    Record(BTreeMap<String, Value>),
    Object(NativeObject),
    ErrorRecord(NativeErrorRecord),
    Block(Script),
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeDateTime {
    pub wall: chrono::NaiveDateTime,
    pub kind: DateTimeKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DateTimeKind {
    Unspecified,
    Utc,
    Local(i32),
    Offset(i32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeErrorRecord {
    pub command: String,
    pub message: String,
    pub host_terminating: bool,
}

impl NativeErrorRecord {
    pub fn new(command: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            message: message.into(),
            host_terminating: false,
        }
    }

    pub fn heap_bytes(&self) -> usize {
        self.command.len().saturating_add(self.message.len())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ObjectKind {
    FileSystem,
    PathInfo,
    Selected,
    Measure,
    Match,
    RegexCaptures,
    OrderedHashtable,
    Environment,
    Api(ApiType),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiType {
    NativeVersionTable,
    NativeExecutionContext,
    NativeSessionState,
    NativePath,
    NativeLocation,
    NativeRunspace,
    OperatingSystem,
    Version,
    Process,
    ChildProcess,
    ProcessStartInfo,
    ArgumentList,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultComparison {
    Primitive,
    StringConversion,
    Unsupported,
}

/// Ordering metadata is independent of formatting/display properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeDefaults {
    pub default_key_property_set: Option<&'static [&'static str]>,
    pub comparison: DefaultComparison,
}

impl ObjectKind {
    pub fn type_defaults(self) -> &'static TypeDefaults {
        const STRING: TypeDefaults = TypeDefaults {
            default_key_property_set: None,
            comparison: DefaultComparison::StringConversion,
        };
        const UNSUPPORTED: TypeDefaults = TypeDefaults {
            default_key_property_set: None,
            comparison: DefaultComparison::Unsupported,
        };
        match self {
            Self::FileSystem | Self::PathInfo | Self::Environment => &STRING,
            _ => &UNSUPPORTED,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeObject {
    pub kind: ObjectKind,
    pub fields: BTreeMap<String, Value>,
    pub display: Option<ObjectDisplay>,
    pub psobject_wrapped: bool,
    pub(crate) handle: Option<u64>,
    pub type_defaults: Option<&'static TypeDefaults>,
}

impl NativeObject {
    pub fn new(kind: ObjectKind, fields: BTreeMap<String, Value>) -> Self {
        Self {
            kind,
            fields,
            display: None,
            psobject_wrapped: false,
            handle: None,
            type_defaults: None,
        }
    }

    pub fn with_display(mut self, display: ObjectDisplay) -> Self {
        self.display = Some(display);
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ObjectDisplay {
    FileSystem {
        attributes: u32,
        modified: SystemTime,
    },
    Selected {
        property_order: Vec<String>,
    },
    Json {
        property_order: Vec<String>,
    },
    Match {
        pattern: String,
        is_file: bool,
    },
}

impl ObjectDisplay {
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::FileSystem { .. } => 0,
            Self::Selected { property_order } | Self::Json { property_order } => {
                property_order.iter().fold(
                    property_order
                        .len()
                        .saturating_mul(std::mem::size_of::<String>()),
                    |bytes, value| bytes.saturating_add(value.len()),
                )
            }
            Self::Match { pattern, .. } => pattern.len(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RenderingProfile {
    pub width: usize,
    pub ansi: bool,
    pub supported: bool,
}

impl Value {
    pub fn type_defaults(&self) -> &'static TypeDefaults {
        const PRIMITIVE: TypeDefaults = TypeDefaults {
            default_key_property_set: None,
            comparison: DefaultComparison::Primitive,
        };
        match self {
            Self::Object(object) => object
                .type_defaults
                .unwrap_or_else(|| object.kind.type_defaults()),
            _ => &PRIMITIVE,
        }
    }

    pub fn text(&self) -> Result<String, EngineError> {
        match self {
            Self::NoOutput | Self::Null => Ok(String::new()),
            Self::Bool(value) => Ok(if *value { "True" } else { "False" }.into()),
            Self::Int32(value) => Ok(value.to_string()),
            Self::Int(value) => Ok(value.to_string()),
            Self::UInt64(value) => Ok(value.to_string()),
            Self::Float(value) => Ok(crate::intrinsics::json::float_text(*value, false)),
            Self::BigInt(value) => Ok(value.clone()),
            Self::DateTime(value) => {
                let mut text = value.wall.format("%m/%d/%Y %H:%M:%S").to_string();
                if let DateTimeKind::Offset(offset) = value.kind {
                    text.push_str(&format!(
                        " {}{:02}:{:02}",
                        if offset < 0 { '-' } else { '+' },
                        offset.abs() / 3600,
                        offset.abs() % 3600 / 60
                    ));
                }
                Ok(text)
            }
            Self::String(value) => Ok(value.clone()),
            Self::ErrorRecord(error) => Ok(error.message.clone()),
            Self::Array(values) => values
                .iter()
                .map(Value::text)
                .collect::<Result<Vec<_>, _>>()
                .map(|values| values.join(" ")),
            Self::Record(_) | Self::Object(_) | Self::Block(_) => Err(EngineError::new(
                "This value requires an unsupported conversion",
            )),
        }
    }

    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Int32(value) => Some(i64::from(*value)),
            Self::Int(value) => Some(*value),
            Self::UInt64(value) => i64::try_from(*value).ok(),
            _ => None,
        }
    }

    pub fn property(&self, name: &str) -> Option<&Value> {
        if matches!(self, Self::Object(object) if object.kind == ObjectKind::Environment)
            && name.eq_ignore_ascii_case("key")
        {
            return self.property("Name");
        }
        let fields = match self {
            Self::Record(fields) => fields,
            Self::Object(object) => &object.fields,
            _ => return None,
        };
        fields
            .iter()
            .find(|(key, _)| key.as_str() == name)
            .or_else(|| fields.iter().find(|(key, _)| property_name_eq(key, name)))
            .map(|(_, value)| value)
    }
}

/// PowerShell's adapted property lookup uses ordinal, rather than linguistic,
/// case folding. In particular, expanding Unicode uppercase mappings are not
/// equivalent to a single character.
pub(crate) fn property_name_eq(left: &str, right: &str) -> bool {
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(right);
    }
    let mut right = right.chars();
    left.chars().all(|left| {
        let Some(right) = right.next() else {
            return false;
        };
        if left == right {
            return true;
        }
        if left.is_ascii() != right.is_ascii() {
            return false;
        }
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CompareStringOrdinal(
                    left: *const u16,
                    left_len: i32,
                    right: *const u16,
                    right_len: i32,
                    ignore_case: i32,
                ) -> i32;
            }
            let (mut l, mut r) = ([0; 2], [0; 2]);
            let l = left.encode_utf16(&mut l);
            let r = right.encode_utf16(&mut r);
            // SAFETY: both UTF-16 slices are initialized and contain at most two units.
            (unsafe {
                CompareStringOrdinal(l.as_ptr(), l.len() as i32, r.as_ptr(), r.len() as i32, 1)
            }) == 2
        }
        #[cfg(not(windows))]
        {
            let mut l = left.to_uppercase();
            let mut r = right.to_uppercase();
            let (first_l, first_r) = (l.next(), r.next());
            if l.next().is_none() && r.next().is_none() {
                first_l == first_r
            } else {
                left.to_lowercase().eq(right.to_lowercase())
            }
        }
    }) && right.next().is_none()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Variable {
    Local(String),
    Env(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Literal(Value),
    Variable(Variable),
    Array(Vec<Expr>),
    Hashtable(Vec<(String, Expr)>),
    Member(Box<Expr>, String),
    StaticMember(String, String),
    Call(Box<Expr>, Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Unary(UnaryOp, Box<Expr>),
    Binary(Box<Expr>, BinaryOp, Box<Expr>),
    Interpolated(Vec<StringPart>),
    Subexpression(Script),
    Collect(Script),
    Block(Script),
}

#[derive(Clone, Debug, PartialEq)]
pub enum StringPart {
    Text(String),
    Expression(Expr),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UnaryOp {
    Not,
    Negate,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BinaryOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    And,
    Or,
    Add,
    Subtract,
    Format,
    Contains,
    NotContains,
    In,
    NotIn,
    CContains,
    CNotContains,
    CIn,
    CNotIn,
    Like,
    NotLike,
    CLike,
    CNotLike,
    CEq,
    CNe,
    CGt,
    CGe,
    CLt,
    CLe,
    Match,
    NotMatch,
    CMatch,
    CNotMatch,
    Is,
    IsNot,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AssignOp {
    Set,
    Bind,
    Add,
    Subtract,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Argument {
    Positional(Expr),
    Named(String, Option<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    pub name: String,
    pub arguments: Vec<Argument>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    Expression(Expr),
    Command(Command),
    Block(Script),
    ScriptFile {
        path: PathBuf,
        body: Script,
        entry: bool,
    },
    Invoke {
        target: Expr,
        arguments: Vec<Argument>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum RedirectTarget {
    File(Expr),
    Null,
    Stream(u8),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Redirection {
    pub stream: u8,
    pub append: bool,
    pub target: RedirectTarget,
}

#[derive(Clone, Debug)]
pub enum ResolvedTarget {
    File(PathBuf),
    Null,
    Stream(u8),
}

#[derive(Clone, Debug)]
pub struct ResolvedRedirection {
    pub stream: u8,
    pub append: bool,
    pub target: ResolvedTarget,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pipeline {
    pub stages: Vec<Stage>,
    pub redirections: Vec<Redirection>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    SetMember {
        target: Expr,
        value: Expr,
    },
    Function {
        name: String,
        parameters: Vec<(String, Option<Expr>)>,
        body: Script,
    },
    Loop {
        initial: Script,
        condition: Expr,
        body: Script,
        repeat: Script,
        at_least_once: bool,
        until: bool,
    },
    Break,
    Continue,
    Pipeline(Pipeline),
    Assignment {
        target: Variable,
        op: AssignOp,
        value: Script,
    },
    If {
        branches: Vec<(Expr, Script)>,
        otherwise: Script,
    },
    Foreach {
        variable: String,
        iterable: Expr,
        body: Script,
    },
    Return(Option<Box<Pipeline>>),
    Exit(Option<Expr>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Script {
    pub statements: Vec<Statement>,
}

#[derive(Clone, Debug)]
pub struct Unsupported {
    pub reason: String,
    pub offset: Option<usize>,
}

impl Unsupported {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            offset: None,
        }
    }
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.offset {
            Some(offset) => write!(f, "{} at byte {}", self.reason, offset),
            None => self.reason.fmt(f),
        }
    }
}

#[derive(Clone, Debug)]
pub struct EngineError {
    pub message: String,
}

impl EngineError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for EngineError {}

impl From<std::io::Error> for EngineError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub max_source_bytes: usize,
    pub max_values: usize,
    pub max_output_bytes: usize,
    pub max_steps: usize,
    pub max_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_source_bytes: 1024 * 1024,
            max_values: 100_000,
            max_output_bytes: 16 * 1024 * 1024,
            max_steps: 1_000_000,
            max_depth: 64,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Context {
    /// Optional reference PowerShell executable whose script policy is inspected.
    pub script_policy_host: Option<PathBuf>,
    pub cwd: PathBuf,
    pub environment: BTreeMap<OsString, OsString>,
    pub limits: Limits,
    pub cancelled: Arc<AtomicBool>,
    pub rendering: RenderingProfile,
    pub clear_host: bool,
    pub native_console: bool,
    /// Opt-in shell policy for uncaptured, qualified filesystem streams only.
    /// Live memory, individual callback work and traversal depth stay bounded.
    pub shell_filesystem_streaming: bool,
    pub(crate) api: Option<std::sync::Arc<std::sync::Mutex<crate::native_api::Heap>>>,
}

impl Context {
    pub fn current() -> Result<Self, EngineError> {
        Ok(Self::from_snapshot(
            std::env::current_dir()?,
            std::env::vars_os().collect(),
        ))
    }

    pub fn from_snapshot(cwd: PathBuf, environment: BTreeMap<OsString, OsString>) -> Self {
        let rendering = crate::formatter::capture_profile(&environment);
        Self {
            script_policy_host: None,
            cwd,
            environment,
            limits: Limits::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
            rendering,
            clear_host: false,
            native_console: false,
            shell_filesystem_streaming: false,
            api: None,
        }
    }

    pub fn check_cancelled(&self) -> Result<(), EngineError> {
        let cancelled = self.cancelled.load(Ordering::Relaxed);
        #[cfg(windows)]
        let cancelled = cancelled || crate::process::console_interrupted();
        if cancelled {
            Err(EngineError::new("execution cancelled"))
        } else {
            Ok(())
        }
    }

    pub fn env(&self, name: &str) -> Option<&OsString> {
        self.environment
            .iter()
            .find(|(key, _)| {
                if cfg!(windows) {
                    key.to_str().is_some_and(|key| property_name_eq(key, name))
                } else {
                    *key == name
                }
            })
            .map(|(_, value)| value)
    }

    pub fn set_env(&mut self, name: &str, value: Option<OsString>) {
        let old_key = self
            .environment
            .keys()
            .find(|key| {
                if cfg!(windows) {
                    key.to_str().is_some_and(|key| property_name_eq(key, name))
                } else {
                    *key == name
                }
            })
            .cloned();
        if let Some(key) = old_key {
            self.environment.remove(&key);
        }
        if let Some(value) = value {
            self.environment.insert(name.into(), value);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stream {
    Output,
    Error,
}

pub trait Output {
    /// Synchronously consume the entire byte slice or return an error. Blocking
    /// applies backpressure to evaluation; an error aborts execution without
    /// replay or further calls to this output, including formatter finalization.
    /// Success does not imply durable storage. Object formatting precedes this
    /// boundary; standalone native command bytes pass through unchanged.
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError>;

    /// Already formatted shell-stream output; not retained interpreter data.
    fn write_streamed(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        self.write(stream, bytes)
    }

    fn clear_host(&mut self) -> Result<(), EngineError> {
        Err(EngineError::new(
            "this output has no interactive clear-host capability",
        ))
    }

    fn write_host(&mut self, bytes: &[u8]) -> Result<(), EngineError> {
        self.write(Stream::Output, bytes)
    }
}

#[derive(Default)]
pub struct CapturedOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output for CapturedOutput {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        match stream {
            Stream::Output => self.stdout.extend_from_slice(bytes),
            Stream::Error => self.stderr.extend_from_slice(bytes),
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct BoundArgs {
    pub positional: Vec<Value>,
    pub named: BTreeMap<String, Value>,
}

impl BoundArgs {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.named.get(&name.to_ascii_lowercase())
    }
    pub fn flag(&self, name: &str) -> bool {
        matches!(self.get(name), Some(Value::Bool(true)))
    }
    pub fn string(&self, name: &str, position: usize) -> Result<String, EngineError> {
        self.get(name)
            .or_else(|| self.positional.get(position))
            .ok_or_else(|| EngineError::new(format!("Missing argument: {name}")))?
            .text()
    }
}

#[derive(Clone, Copy)]
pub enum ParameterKind {
    Switch,
    Value,
}

#[derive(Clone, Copy)]
pub struct CommandSpec {
    pub parameters: &'static [(&'static str, ParameterKind)],
    pub max_positionals: usize,
}

#[derive(Default)]
pub struct CommandOutput {
    pub values: Vec<Value>,
    /// Host warning records, not success values or stream-1 redirection data.
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub error_records: Vec<NativeErrorRecord>,
    pub native_exit: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Completion {
    pub exit_code: i32,
    pub success: bool,
}
