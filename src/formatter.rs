// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const NL: &str = if cfg!(windows) { "\r\n" } else { "\n" };
const HEADER: &str = "\x1b[32;1m";
const CUSTOM_HEADER: &str = "\x1b[32;1;3m";
const RESET: &str = "\x1b[0m";

pub fn capture_profile(environment: &BTreeMap<OsString, OsString>) -> RenderingProfile {
    let variable = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| {
                key.to_str()
                    .is_some_and(|key| key.eq_ignore_ascii_case(name))
            })
            .map(|(_, value)| value)
    };
    let term = variable("TERM").and_then(|value| value.to_str());
    let mut profile = RenderingProfile {
        width: 80,
        ansi: variable("NO_COLOR").is_none()
            && !matches!(term, Some("dumb" | "xterm-mono" | "xtermm")),
        supported: cfg!(windows),
    };
    if [
        "DOTNET_SYSTEM_GLOBALIZATION_USENLS",
        "DOTNET_SYSTEM_GLOBALIZATION_INVARIANT",
    ]
    .iter()
    .any(|name| {
        variable(name)
            .and_then(|value| value.to_str())
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    }) {
        profile.supported = false;
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct Coord {
            x: i16,
            y: i16,
        }
        #[repr(C)]
        #[derive(Default)]
        struct Rect {
            left: i16,
            top: i16,
            right: i16,
            bottom: i16,
        }
        #[repr(C)]
        #[derive(Default)]
        struct ScreenBuffer {
            size: Coord,
            position: Coord,
            attributes: u16,
            window: Rect,
            maximum: Coord,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetUserDefaultLocaleName(name: *mut u16, count: i32) -> i32;
            fn GetLocaleInfoEx(name: *const u16, kind: u32, data: *mut u16, count: i32) -> i32;
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                security: *mut std::ffi::c_void,
                creation: u32,
                flags: u32,
                template: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            fn GetConsoleScreenBufferInfo(
                handle: *mut std::ffi::c_void,
                info: *mut ScreenBuffer,
            ) -> i32;
        }
        let console_name = "CONOUT$".encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        // ConsoleControl.GetActiveScreenBufferHandle opens CONOUT$, even when
        // stdout is redirected. Query only; never resize or alter console modes.
        // SAFETY: the name is NUL terminated; optional pointer arguments are null.
        let handle = unsafe {
            CreateFileW(
                console_name.as_ptr(),
                0xc0000000,
                2,
                std::ptr::null_mut(),
                3,
                0,
                std::ptr::null_mut(),
            )
        };
        if !handle.is_null() && handle as isize != -1 {
            let mut screen = ScreenBuffer::default();
            // SAFETY: handle is live and screen matches CONSOLE_SCREEN_BUFFER_INFO.
            if unsafe { GetConsoleScreenBufferInfo(handle, &mut screen) } != 0 {
                profile.width = usize::try_from(screen.size.x).unwrap_or(0);
            }
            // SAFETY: this function owns the successfully opened handle.
            unsafe { CloseHandle(handle) };
        }
        let mut name = [0u16; 85];
        // SAFETY: name is a writable buffer with the supplied length.
        let count = unsafe { GetUserDefaultLocaleName(name.as_mut_ptr(), name.len() as i32) };
        profile.supported &= count > 0
            && String::from_utf16(&name[..count.max(1) as usize - 1])
                .is_ok_and(|value| value.eq_ignore_ascii_case("en-US"));
        for (kind, expected) in [(0x1f, "M/d/yyyy"), (0x79, "h:mm tt")] {
            let mut value = [0u16; 85];
            // SAFETY: both buffers are valid and the locale name is NUL terminated.
            let count = unsafe {
                GetLocaleInfoEx(name.as_ptr(), kind, value.as_mut_ptr(), value.len() as i32)
            };
            profile.supported &= count > 0
                && String::from_utf16(&value[..count.max(1) as usize - 1])
                    .is_ok_and(|value| value == expected);
        }
    }
    profile
}

pub fn supports_profile(profile: &RenderingProfile) -> bool {
    // The closed filesystem view reserves 50 cells before its Name column.
    // Widths below 52 require PowerShell's additional narrow-column view policy.
    profile.supported && (52..=i16::MAX as usize).contains(&profile.width)
}

pub fn supports_kind(_kind: ObjectKind) -> bool {
    true
}

pub fn supports_transition(previous: ObjectKind, next: ObjectKind) -> bool {
    previous == next
}

pub fn supports_value(value: &Value) -> bool {
    match value {
        Value::Block(_) => false,
        Value::Array(values) => values.iter().all(supports_value),
        Value::Record(fields) => fields.values().all(supports_value),
        Value::Object(object) => {
            object.fields.values().all(supports_value)
                && match object.kind {
                    ObjectKind::Api(kind) => kind == ApiType::Version,
                    ObjectKind::OrderedHashtable => {
                        matches!(object.display, Some(ObjectDisplay::Json { .. }))
                    }
                    ObjectKind::RegexCaptures => false,
                    ObjectKind::FileSystem => {
                        matches!(object.display, Some(ObjectDisplay::FileSystem { attributes, .. }) if attributes & 0x400 == 0)
                    }
                    ObjectKind::Selected => {
                        matches!(object.display, Some(ObjectDisplay::Selected { .. }))
                            || matches!(&object.display, Some(ObjectDisplay::Json { .. }))
                    }
                    ObjectKind::Match => {
                        matches!(object.display, Some(ObjectDisplay::Match { .. }))
                    }
                    ObjectKind::PathInfo | ObjectKind::Measure | ObjectKind::Environment => true,
                }
        }
        _ => true,
    }
}

pub fn render_error(
    command: &str,
    message: &str,
    profile: &RenderingProfile,
    limit: usize,
) -> Result<Vec<u8>, EngineError> {
    let text = if profile.ansi {
        format!("\x1b[31;1m{command}: \x1b[31;1m{message}{RESET}{NL}")
    } else {
        format!("{command}: {message}{NL}")
    };
    checked(text, limit)
}

pub(crate) fn render_warning(
    message: &str,
    profile: &RenderingProfile,
) -> Result<Vec<u8>, EngineError> {
    checked(
        if profile.ansi {
            format!("\x1b[33;1mWARNING: {message}{RESET}{NL}")
        } else {
            format!("WARNING: {message}{NL}")
        },
        256 * 1024,
    )
}

fn checked(text: String, limit: usize) -> Result<Vec<u8>, EngineError> {
    if text.len() > limit {
        return Err(EngineError::new("Formatted output byte limit exceeded"));
    }
    Ok(text.into_bytes())
}

#[derive(Clone, Debug, PartialEq)]
enum View {
    Version,
    FileSystem(String),
    Path,
    Match,
    Measure,
    Selected(Vec<String>),
    Hashtable,
    DateTime,
    DateTimeOffset,
}

pub struct OutputSession {
    streaming: bool,
    profile: RenderingProfile,
    columns: usize,
    wrap_group: bool,
    cwd: String,
    limit: usize,
    bytes: usize,
    view: Option<View>,
    file_length_custom: Option<bool>,
    pending: Vec<Value>,
    pending_bytes: usize,
    selected_started: bool,
}

pub(crate) fn native_input(values: &[Value], context: &Context) -> Result<Vec<u8>, EngineError> {
    let mut session = OutputSession::plain(context);
    let mut bytes = session.render(values)?;
    crate::sinks::bounded_extend(
        &mut bytes,
        &session.finish_bytes()?,
        context.limits.max_output_bytes,
    )?;
    Ok(bytes)
}

impl OutputSession {
    pub fn new(context: &Context) -> Self {
        Self::from_profile(
            context.rendering,
            context.cwd.to_string_lossy().into_owned(),
            context.limits.max_output_bytes,
        )
    }

    pub(crate) fn from_profile(profile: RenderingProfile, cwd: String, limit: usize) -> Self {
        Self {
            streaming: false,
            profile,
            columns: profile.width.saturating_sub(1),
            wrap_group: true,
            cwd,
            limit,
            bytes: 0,
            view: None,
            file_length_custom: None,
            pending: Vec::new(),
            pending_bytes: 0,
            selected_started: false,
        }
    }

    pub(crate) fn plain(context: &Context) -> Self {
        Self::for_file(
            context.rendering,
            context.cwd.to_string_lossy().into_owned(),
            context.limits.max_output_bytes,
        )
    }

    pub(crate) fn for_file(profile: RenderingProfile, cwd: String, limit: usize) -> Self {
        let mut session = Self::from_profile(profile, cwd, limit);
        session.profile.ansi = false;
        session.columns = profile.width;
        session.wrap_group = false;
        session
    }

    pub(crate) fn render(&mut self, values: &[Value]) -> Result<Vec<u8>, EngineError> {
        let mut text = String::new();
        for value in values {
            self.value(value, &mut text)?;
        }
        self.account(text)
    }

    pub(crate) fn set_cwd(&mut self, cwd: &str) {
        self.cwd = cwd.into();
    }

    fn account(&mut self, text: String) -> Result<Vec<u8>, EngineError> {
        if self.streaming {
            return checked(text, self.limit);
        }
        self.bytes = self
            .bytes
            .checked_add(text.len())
            .filter(|value| *value <= self.limit)
            .ok_or_else(|| EngineError::new("Formatted output byte limit exceeded"))?;
        Ok(text.into_bytes())
    }

    pub(crate) fn set_streaming(&mut self, enabled: bool) -> bool {
        std::mem::replace(&mut self.streaming, enabled)
    }

    pub fn finish(&mut self, output: &mut dyn Output) -> Result<(), EngineError> {
        let bytes = self.finish_bytes()?;
        if !bytes.is_empty() {
            output.write(Stream::Output, &bytes)?;
        }
        Ok(())
    }

    pub(crate) fn finish_bytes(&mut self) -> Result<Vec<u8>, EngineError> {
        let mut text = String::new();
        self.flush_selected(&mut text)?;
        if matches!(
            self.view,
            Some(
                View::FileSystem(_)
                    | View::Path
                    | View::Match
                    | View::Hashtable
                    | View::DateTime
                    | View::Version
            )
        ) || matches!(&self.view,Some(View::Selected(names)) if names.len() <=4)
        {
            text.push_str(NL);
        }
        self.view = None;
        self.file_length_custom = None;
        self.selected_started = false;
        self.account(text)
    }

    fn value(&mut self, value: &Value, text: &mut String) -> Result<(), EngineError> {
        match value {
            Value::Null | Value::NoOutput => return Ok(()),
            Value::Array(values) => {
                for value in values {
                    self.value(value, text)?;
                }
                return Ok(());
            }
            Value::Block(_) => {
                return Err(EngineError::new(
                    "ScriptBlock default output is unsupported",
                ))
            }
            Value::ErrorRecord(error) => {
                let bytes = render_error(
                    &error.command,
                    &error.message,
                    &self.profile,
                    self.limit.saturating_sub(text.len()),
                )?;
                text.push_str(
                    std::str::from_utf8(&bytes)
                        .map_err(|_| EngineError::new("Invalid diagnostic text"))?,
                );
                return Ok(());
            }
            _ => {}
        }
        if !supports_value(value) {
            return Err(EngineError::new("Unsupported native display metadata"));
        }
        if matches!(value, Value::Object(_) | Value::Record(_)) && !supports_profile(&self.profile)
        {
            return Err(EngineError::new("Unsupported native rendering profile"));
        }
        if matches!(self.view, Some(View::Selected(_))) {
            if let Value::Object(object) = value {
                if object.kind == ObjectKind::OrderedHashtable {
                    let Some(ObjectDisplay::Json { property_order }) = &object.display else {
                        return Err(EngineError::new("ordered dictionary requires key order"));
                    };
                    for key in property_order {
                        let entry = Value::Object(
                            NativeObject::new(
                                ObjectKind::Selected,
                                [
                                    ("Key".into(), Value::String(key.clone())),
                                    ("Value".into(), object.fields[key].clone()),
                                    ("Name".into(), Value::String(key.clone())),
                                ]
                                .into(),
                            )
                            .with_display(ObjectDisplay::Selected {
                                property_order: vec!["Key".into(), "Value".into(), "Name".into()],
                            }),
                        );
                        self.value(&entry, text)?;
                    }
                    return Ok(());
                }
            }
            if matches!(&self.view, Some(View::Selected(names)) if names.len() > 4) {
                return self.selected_list_value(value, text);
            }
            let size = value_size(value);
            self.pending_bytes = self
                .pending_bytes
                .checked_add(size)
                .filter(|size| *size <= self.limit)
                .ok_or_else(|| EngineError::new("Formatted output buffer limit exceeded"))?;
            self.pending.push(value.clone());
            return Ok(());
        }
        match value {
            Value::Object(object) => match object.kind {
                ObjectKind::Api(ApiType::Version) => {
                    if self.view != Some(View::Version) {
                        self.change(View::Version, text)?;
                        text.push_str(NL);
                        table_header(
                            text,
                            &[
                                ("Major", 6, false, false),
                                ("Minor", 6, false, false),
                                ("Build", 6, false, false),
                                ("Revision", 8, false, false),
                            ],
                            self.profile.ansi,
                        );
                    }
                    text.push_str(&format!(
                        "{} {} {} {}{NL}",
                        pad(&field(object, "Major")?, 6, false),
                        pad(&field(object, "Minor")?, 6, false),
                        pad(&field(object, "Build")?, 6, false),
                        field(object, "Revision")?,
                    ));
                }
                ObjectKind::Api(_) => {
                    return Err(EngineError::new(
                        "native API object requires a supported property projection",
                    ))
                }
                ObjectKind::Environment => {
                    if self.view != Some(View::Hashtable) {
                        self.change(View::Hashtable, text)?;
                        text.push_str(NL);
                        table_header(
                            text,
                            &[
                                ("Name", 30, false, false),
                                ("Value", self.columns - 31, false, false),
                            ],
                            self.profile.ansi,
                        );
                    }
                    text.push_str(&format!(
                        "{} {}{NL}",
                        pad(&table_value(&field(object, "Name")?, 30), 30, false),
                        table_value(&field(object, "Value")?, self.columns - 31),
                    ));
                }
                ObjectKind::OrderedHashtable => {
                    let Some(ObjectDisplay::Json { property_order }) = &object.display else {
                        return Err(EngineError::new("ordered dictionary requires key order"));
                    };
                    if property_order.is_empty() {
                        return Ok(());
                    }
                    if self.view != Some(View::Hashtable) {
                        self.change(View::Hashtable, text)?;
                        text.push_str(NL);
                        table_header(
                            text,
                            &[
                                ("Name", 30, false, false),
                                ("Value", self.columns - 31, false, false),
                            ],
                            self.profile.ansi,
                        );
                    }
                    for key in property_order {
                        text.push_str(&format!(
                            "{} {}{NL}",
                            pad(&table_value(key, 30), 30, false),
                            table_value(&summary(&object.fields[key])?, self.columns - 31)
                        ));
                    }
                }
                ObjectKind::RegexCaptures => {
                    return Err(EngineError::new("capture-map display is not qualified"))
                }
                ObjectKind::FileSystem => self.file(object, text)?,
                ObjectKind::PathInfo => {
                    if self.view != Some(View::Path) {
                        self.change(View::Path, text)?;
                        text.push_str(NL);
                        table_header(text, &[("Path", 4, false, false)], self.profile.ansi);
                    }
                    text.push_str(&table_value(&field(object, "Path")?, self.columns));
                    text.push_str(NL);
                }
                ObjectKind::Match => {
                    if self.view != Some(View::Match) {
                        self.change(View::Match, text)?;
                        text.push_str(NL);
                    }
                    self.match_info(object, text)?;
                }
                ObjectKind::Measure => {
                    let leading = self.view != Some(View::Measure);
                    self.change(View::Measure, text)?;
                    let names = [
                        "Count",
                        "Average",
                        "Sum",
                        "Maximum",
                        "Minimum",
                        "StandardDeviation",
                        "Property",
                    ];
                    let values = names
                        .iter()
                        .map(|name| {
                            (
                                name.to_string(),
                                object.fields.get(*name).cloned().unwrap_or(Value::Null),
                            )
                        })
                        .collect::<Vec<_>>();
                    list_fields(
                        text,
                        &values,
                        self.profile.ansi,
                        self.columns,
                        leading,
                        self.limit.saturating_sub(self.bytes),
                    )?;
                }
                ObjectKind::Selected => {
                    let Some(
                        ObjectDisplay::Selected { property_order }
                        | ObjectDisplay::Json { property_order },
                    ) = &object.display
                    else {
                        return Err(EngineError::new("Missing selected-property display order"));
                    };
                    if property_order.is_empty() {
                        text.push_str(NL);
                        return Ok(());
                    }
                    if !matches!(object.display, Some(ObjectDisplay::Json { .. }))
                        || !matches!(self.view, Some(View::Selected(_)))
                    {
                        self.change(View::Selected(property_order.clone()), text)?;
                    }
                    if property_order.len() <= 4 {
                        text.push_str(NL);
                        self.selected_started = true;
                    } else {
                        return self.selected_list_value(value, text);
                    }
                    self.pending_bytes = value_size(value);
                    if self.pending_bytes > self.limit {
                        return Err(EngineError::new("Formatted output buffer limit exceeded"));
                    }
                    self.pending.push(value.clone());
                }
            },
            Value::Record(fields) => {
                if fields.is_empty() {
                    return Ok(());
                }
                if self.view != Some(View::Hashtable) {
                    self.change(View::Hashtable, text)?;
                    text.push_str(NL);
                    table_header(
                        text,
                        &[
                            ("Name", 30, false, false),
                            ("Value", self.columns - 31, false, false),
                        ],
                        self.profile.ansi,
                    );
                }
                for (key, value) in fields {
                    text.push_str(&format!(
                        "{} {}{NL}",
                        pad(&table_value(key, 30), 30, false),
                        table_value(&summary(value)?, self.columns - 31)
                    ));
                }
            }
            Value::DateTime(date) => {
                if matches!(date.kind, DateTimeKind::Offset(_)) {
                    self.change(View::DateTimeOffset, text)?;
                    list(
                        text,
                        &date_offset_fields(date)?,
                        self.profile.ansi,
                        self.columns,
                        self.limit.saturating_sub(self.bytes),
                    )?;
                } else {
                    if self.view != Some(View::DateTime) {
                        self.change(View::DateTime, text)?;
                        text.push_str(NL);
                    }
                    text.push_str(&date.wall.format("%A, %B %-d, %Y %-I:%M:%S %p").to_string());
                    text.push_str(NL);
                }
            }
            _ => {
                text.push_str(&value.text()?);
                text.push_str(NL);
            }
        }
        if text.len() > self.limit {
            return Err(EngineError::new("Formatted output byte limit exceeded"));
        }
        Ok(())
    }

    fn selected_list_value(&mut self, value: &Value, text: &mut String) -> Result<(), EngineError> {
        let fields = if let Value::Object(object) = value {
            let names = match &object.display {
                Some(
                    ObjectDisplay::Json { property_order }
                    | ObjectDisplay::Selected { property_order },
                ) => property_order,
                _ => return Err(EngineError::new("selected list requires property order")),
            };
            Some(
                names
                    .iter()
                    .map(|name| {
                        (
                            name.clone(),
                            get_field(object, name).cloned().unwrap_or(Value::Null),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        } else if let Value::DateTime(date) = value {
            Some(if matches!(date.kind, DateTimeKind::Offset(_)) {
                date_offset_fields(date)?
            } else {
                date_time_fields(date)?
            })
        } else {
            None
        };
        if let Some(fields) = fields {
            list_fields(
                text,
                &fields,
                self.profile.ansi,
                self.columns,
                !self.selected_started,
                self.limit.saturating_sub(self.bytes),
            )?;
            self.selected_started = true;
        } else {
            text.push_str(&value.text()?);
            text.push_str(NL);
        }
        if text.len() > self.limit.saturating_sub(self.bytes) {
            return Err(EngineError::new("Formatted output byte limit exceeded"));
        }
        Ok(())
    }

    fn change(&mut self, view: View, text: &mut String) -> Result<(), EngineError> {
        if self.view.as_ref() == Some(&view) {
            return Ok(());
        }
        self.flush_selected(text)?;
        if !matches!(&view, View::FileSystem(_)) {
            self.file_length_custom = None;
        }
        if self.view.is_some() {
            text.push_str(NL);
        }
        self.view = Some(view);
        self.selected_started = false;
        Ok(())
    }

    fn file(&mut self, object: &NativeObject, text: &mut String) -> Result<(), EngineError> {
        let Some(ObjectDisplay::FileSystem {
            attributes,
            modified,
        }) = object.display
        else {
            return Err(EngineError::new("Missing filesystem display metadata"));
        };
        let full_name = field(object, "FullName")?;
        let parent = Path::new(&full_name)
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| EngineError::new("Invalid displayed filesystem path"))?;
        if self.view != Some(View::FileSystem(parent.into())) {
            let first_group = !matches!(self.view, Some(View::FileSystem(_)));
            self.change(View::FileSystem(parent.into()), text)?;
            if first_group {
                text.push_str(NL);
            }
            let group = format!("    Directory: {parent}");
            let lines = if self.wrap_group {
                wrap_words(&group, self.columns)
            } else {
                vec![group]
            };
            for line in lines {
                text.push_str(&line);
                text.push_str(NL);
            }
            text.push_str(NL);
            table_header(
                text,
                &[
                    ("Mode", 7, false, false),
                    ("LastWriteTime", 26, true, false),
                    (
                        "Length",
                        14,
                        true,
                        *self
                            .file_length_custom
                            .get_or_insert(attributes & 0x10 != 0),
                    ),
                    ("Name", self.columns - 50, false, false),
                ],
                self.profile.ansi,
            );
        }
        let directory = attributes & 0x10 != 0;
        let mut mode = String::new();
        mode.push(if directory { 'd' } else { '-' });
        for (bit, character) in [(0x20, 'a'), (1, 'r'), (2, 'h'), (4, 's')] {
            mode.push(if attributes & bit != 0 {
                character
            } else {
                '-'
            });
        }
        let date = last_write_time(modified)?;
        let length = if directory {
            String::new()
        } else {
            let length = field(object, "Length")?;
            if attributes & 0x1000 != 0 {
                format!("({length})")
            } else {
                length
            }
        };
        let prefix = format!("{mode:<7} {date:>26} {length:>14} ");
        let name = field(object, "Name")?;
        let extension = Path::new(&name)
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let style = if directory {
            "\x1b[44;1m"
        } else if ["exe", "com", "bat", "cmd"].contains(&extension.as_str()) {
            "\x1b[32;1m"
        } else if ["zip", "tgz", "gz", "tar", "nupkg", "cab", "7z"].contains(&extension.as_str()) {
            "\x1b[31;1m"
        } else if ["ps1", "psd1", "psm1", "ps1xml"].contains(&extension.as_str()) {
            "\x1b[33;1m"
        } else {
            ""
        };
        for (index, line) in wrap_words(&name, self.columns - 50).iter().enumerate() {
            text.push_str(if index == 0 {
                &prefix
            } else {
                "                                                  "
            });
            styled(text, line, style, self.profile.ansi);
            text.push_str(NL);
        }
        Ok(())
    }

    fn match_info(&self, object: &NativeObject, text: &mut String) -> Result<(), EngineError> {
        let Some(ObjectDisplay::Match { pattern, is_file }) = &object.display else {
            return Err(EngineError::new("Missing MatchInfo display metadata"));
        };
        if *is_file {
            let path = field(object, "Path")?;
            let cwd = format!(
                "{}{}",
                self.cwd.trim_end_matches(['\\', '/']),
                std::path::MAIN_SEPARATOR
            );
            let path = if path
                .get(..cwd.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&cwd))
            {
                &path[cwd.len()..]
            } else {
                &path
            };
            text.push_str(path);
            text.push(':');
            text.push_str(&field(object, "LineNumber")?);
            text.push(':');
        }
        let line = field(object, "Line")?;
        if self.profile.ansi && !pattern.is_empty() {
            if let Some(start) = line.find(pattern) {
                text.push_str(&line[..start]);
                styled(text, &line[start..start + pattern.len()], "\x1b[7m", true);
                text.push_str(&line[start + pattern.len()..]);
            } else {
                text.push_str(&line);
            }
        } else {
            text.push_str(&line);
        }
        text.push_str(NL);
        Ok(())
    }

    fn flush_selected(&mut self, text: &mut String) -> Result<(), EngineError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let Some(View::Selected(names)) = &self.view else {
            return Ok(());
        };
        if names.len() > 4 {
            let mut leading = true;
            for value in &self.pending {
                let fields = if let Value::Object(object) = value {
                    let own_names = match &object.display {
                        Some(
                            ObjectDisplay::Json { property_order }
                            | ObjectDisplay::Selected { property_order },
                        ) if object.kind == ObjectKind::Selected => property_order,
                        _ => names,
                    };
                    Some(
                        own_names
                            .iter()
                            .map(|name| {
                                (
                                    name.clone(),
                                    get_field(object, name).cloned().unwrap_or(Value::Null),
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                } else if let Value::DateTime(date) = value {
                    Some(if matches!(date.kind, DateTimeKind::Offset(_)) {
                        date_offset_fields(date)?
                    } else {
                        date_time_fields(date)?
                    })
                } else {
                    None
                };
                if let Some(fields) = fields {
                    list_fields(
                        text,
                        &fields,
                        self.profile.ansi,
                        self.columns,
                        leading,
                        self.limit.saturating_sub(self.bytes),
                    )?;
                    leading = false;
                } else {
                    text.push_str(&value.text()?);
                    text.push_str(NL);
                }
            }
        } else {
            let mut widths = names
                .iter()
                .map(|name| display_width(name))
                .collect::<Vec<_>>();
            let first = self.pending.iter().find_map(|value| {
                if let Value::Object(object) = value {
                    Some(object)
                } else {
                    None
                }
            });
            let numeric = names
                .iter()
                .map(|name| {
                    first
                        .and_then(|object| get_field(object, name))
                        .is_some_and(|value| {
                            matches!(
                                value,
                                Value::Int32(_)
                                    | Value::Int(_)
                                    | Value::UInt64(_)
                                    | Value::Float(_)
                                    | Value::BigInt(_)
                            )
                        })
                })
                .collect::<Vec<_>>();
            for value in &self.pending {
                if let Value::Object(object) = value {
                    for (index, name) in names.iter().enumerate() {
                        if let Some(value) = get_field(object, name) {
                            widths[index] =
                                widths[index].max(display_width(&selected_summary(value)?));
                        }
                    }
                }
            }
            while widths.iter().sum::<usize>() + widths.len().saturating_sub(1) > self.columns {
                let Some((index, _)) = widths
                    .iter()
                    .enumerate()
                    .filter(|(_, width)| **width > 1)
                    .max_by_key(|(_, width)| **width)
                else {
                    break;
                };
                widths[index] -= 1;
            }
            if !self.selected_started {
                text.push_str(NL);
            }
            let columns = names
                .iter()
                .enumerate()
                .map(|(index, name)| (name.as_str(), widths[index], numeric[index], false))
                .collect::<Vec<_>>();
            table_header(text, &columns, self.profile.ansi);
            for value in &self.pending {
                if matches!(value, Value::Object(_) | Value::DateTime(_)) {
                    for (index, name) in names.iter().enumerate() {
                        if index != 0 {
                            text.push(' ');
                        }
                        let value = if let Value::Object(object) = value {
                            get_field(object, name)
                        } else {
                            None
                        }
                        .map(selected_summary)
                        .transpose()?
                        .unwrap_or_default();
                        let value = table_value_aligned(&value, widths[index], numeric[index]);
                        if numeric[index] {
                            text.push_str(&pad(&value, widths[index], true));
                        } else if index + 1 == names.len() {
                            text.push_str(&value);
                        } else {
                            text.push_str(&pad(&value, widths[index], false));
                        }
                    }
                    text.push_str(NL);
                } else {
                    text.push_str(&value.text()?);
                    text.push_str(NL);
                }
            }
        }
        self.pending.clear();
        self.pending_bytes = 0;
        self.selected_started = false;
        Ok(())
    }
}

fn value_size(value: &Value) -> usize {
    match value {
        Value::String(value) | Value::BigInt(value) => value.len(),
        Value::ErrorRecord(error) => error.heap_bytes(),
        Value::Array(values) => values.iter().map(value_size).sum(),
        Value::Object(object) => object
            .fields
            .iter()
            .map(|(key, value)| key.len().saturating_add(value_size(value)))
            .sum::<usize>()
            .saturating_add(object.display.as_ref().map_or(0, ObjectDisplay::heap_bytes)),
        Value::Record(fields) => fields
            .iter()
            .map(|(key, value)| key.len().saturating_add(value_size(value)))
            .sum(),
        _ => 16,
    }
}

fn get_field<'a>(object: &'a NativeObject, name: &str) -> Option<&'a Value> {
    object.fields.get(name).or_else(|| {
        object
            .fields
            .iter()
            .find(|(key, _)| property_name_eq(key, name))
            .map(|(_, value)| value)
    })
}

fn field(object: &NativeObject, name: &str) -> Result<String, EngineError> {
    get_field(object, name)
        .ok_or_else(|| EngineError::new(format!("Missing display property {name}")))?
        .text()
}

fn date_short(value: &NativeDateTime) -> String {
    let mut text = value.wall.format("%-m/%-d/%Y %-I:%M:%S %p").to_string();
    if let DateTimeKind::Offset(offset) = value.kind {
        text.push_str(&format!(
            " {}{:02}:{:02}",
            if offset < 0 { '-' } else { '+' },
            offset.abs() / 3600,
            offset.abs() % 3600 / 60
        ));
    }
    text
}

fn date_time_fields(value: &NativeDateTime) -> Result<Vec<(String, Value)>, EngineError> {
    use chrono::Timelike;
    let names = [
        "Date",
        "Day",
        "DayOfWeek",
        "DayOfYear",
        "Hour",
        "Kind",
        "Millisecond",
        "Microsecond",
        "Nanosecond",
        "Minute",
        "Month",
        "Second",
        "Ticks",
        "TimeOfDay",
        "Year",
        "DateTime",
    ];
    names
        .into_iter()
        .map(|name| {
            let field = match name {
                "DayOfWeek" => Value::String(value.wall.format("%A").to_string()),
                "Kind" => Value::String(
                    match value.kind {
                        DateTimeKind::Utc => "Utc",
                        DateTimeKind::Local(_) => "Local",
                        _ => "Unspecified",
                    }
                    .into(),
                ),
                "TimeOfDay" => {
                    let mut time = value.wall.format("%H:%M:%S").to_string();
                    if value.wall.nanosecond() != 0 {
                        time.push_str(&format!(".{:07}", value.wall.nanosecond() / 100));
                    }
                    Value::String(time)
                }
                "DateTime" => {
                    Value::String(value.wall.format("%A, %B %-d, %Y %-I:%M:%S %p").to_string())
                }
                _ => crate::intrinsics::json::adapted_scalar_property(
                    &Value::DateTime(value.clone()),
                    name,
                )
                .ok_or_else(|| EngineError::new("DateTime field exceeds calendar bounds"))?,
            };
            Ok((name.into(), field))
        })
        .collect()
}

fn date_offset_fields(value: &NativeDateTime) -> Result<Vec<(String, Value)>, EngineError> {
    use chrono::Timelike;
    let DateTimeKind::Offset(offset) = value.kind else {
        return Err(EngineError::new(
            "DateTimeOffset rendering requires offset provenance",
        ));
    };
    let mut time = value.wall.format("%H:%M:%S").to_string();
    if value.wall.nanosecond() != 0 {
        time.push_str(&format!(".{:07}", value.wall.nanosecond() / 100));
    }
    let names = [
        "DateTime",
        "UtcDateTime",
        "LocalDateTime",
        "Date",
        "Day",
        "DayOfWeek",
        "DayOfYear",
        "Hour",
        "Millisecond",
        "Microsecond",
        "Nanosecond",
        "Minute",
        "Month",
        "Offset",
        "TotalOffsetMinutes",
        "Second",
        "Ticks",
        "UtcTicks",
        "TimeOfDay",
        "Year",
    ];
    names
        .into_iter()
        .map(|name| {
            let field = match name {
                "DayOfWeek" => Value::String(value.wall.format("%A").to_string()),
                "Offset" => Value::String(format!(
                    "{}{:02}:{:02}:00",
                    if offset < 0 { "-" } else { "" },
                    offset.abs() / 3600,
                    offset.abs() % 3600 / 60
                )),
                "TotalOffsetMinutes" => Value::Int(i64::from(offset / 60)),
                "TimeOfDay" => Value::String(time.clone()),
                _ => crate::intrinsics::json::adapted_scalar_property(
                    &Value::DateTime(value.clone()),
                    name,
                )
                .ok_or_else(|| EngineError::new("DateTimeOffset field exceeds calendar bounds"))?,
            };
            Ok((name.into(), field))
        })
        .collect()
}

fn summary(value: &Value) -> Result<String, EngineError> {
    match value {
        Value::Array(values) => {
            let parts = values
                .iter()
                .take(4)
                .map(|value| match value {
                    Value::Null => Ok("$null".into()),
                    Value::Array(_) => crate::eval::ps_string(value),
                    value => summary(value),
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!(
                "{{{}{}}}",
                parts.join(", "),
                if values.len() > 4 { "…" } else { "" }
            ))
        }
        Value::Record(fields) => Ok(format!(
            "{{{}}}",
            fields
                .iter()
                .take(4)
                .map(|(key, value)| summary(value).map(|value| format!("[{key}, {value}]")))
                .collect::<Result<Vec<_>, _>>()?
                .join(", ")
        )),
        Value::Object(object) => {
            if object.kind == ObjectKind::Selected
                && matches!(
                    object.display,
                    Some(ObjectDisplay::Json { .. } | ObjectDisplay::Selected { .. })
                )
            {
                return crate::eval::ps_string(value);
            }
            if object.kind == ObjectKind::OrderedHashtable {
                let Some(ObjectDisplay::Json { property_order }) = &object.display else {
                    return Err(EngineError::new("ordered dictionary requires key order"));
                };
                return Ok(format!(
                    "{{{}{}}}",
                    property_order
                        .iter()
                        .take(4)
                        .map(|key| summary(&object.fields[key])
                            .map(|text| format!("[{key}, {text}]")))
                        .collect::<Result<Vec<_>, _>>()?
                        .join(", "),
                    if property_order.len() > 4 { "…" } else { "" }
                ));
            }
            if let Some(value) = get_field(object, "Name").or_else(|| get_field(object, "Path")) {
                return value.text();
            }
            Ok(format!(
                "@{{{}}}",
                object
                    .fields
                    .iter()
                    .map(|(key, value)| summary(value).map(|value| format!("{key}={value}")))
                    .collect::<Result<Vec<_>, _>>()?
                    .join("; ")
            ))
        }
        Value::DateTime(date) => Ok(date_short(date)),
        value => value.text(),
    }
}

fn selected_summary(value: &Value) -> Result<String, EngineError> {
    match value {
        Value::Float(value) if value.is_finite() => Ok(format!("{value:.2}")),
        value => summary(value),
    }
}

fn styled(text: &mut String, value: &str, style: &str, ansi: bool) {
    if ansi && !style.is_empty() {
        text.push_str(style);
        text.push_str(value);
        text.push_str(RESET);
    } else {
        text.push_str(value);
    }
}

fn table_header(text: &mut String, columns: &[(&str, usize, bool, bool)], ansi: bool) {
    for (index, (name, width, right, custom)) in columns.iter().enumerate() {
        let style = if *custom { CUSTOM_HEADER } else { HEADER };
        if index != 0 && *custom {
            text.push(' ');
        }
        let separator = if index != 0 && !*custom { " " } else { "" };
        let name = truncate_aligned(name, *width, *right);
        let value = if *right {
            format!("{separator}{}", pad(&name, *width, true))
        } else if index + 1 == columns.len() {
            format!("{separator}{name}")
        } else {
            format!("{separator}{}", pad(&name, *width, false))
        };
        styled(text, &value, style, ansi);
    }
    text.push_str(NL);
    for (index, (name, width, right, _)) in columns.iter().enumerate() {
        if index != 0 {
            text.push(' ');
        }
        let dash = "-".repeat(display_width(name).min(*width));
        let value = if *right {
            pad(&dash, *width, true)
        } else if index + 1 == columns.len() {
            dash
        } else {
            pad(&dash, *width, false)
        };
        styled(text, &value, HEADER, ansi);
    }
    text.push_str(NL);
}

fn list(
    text: &mut String,
    fields: &[(String, Value)],
    ansi: bool,
    width: usize,
    limit: usize,
) -> Result<(), EngineError> {
    list_fields(text, fields, ansi, width, true, limit)
}

fn list_fields(
    text: &mut String,
    fields: &[(String, Value)],
    ansi: bool,
    width: usize,
    leading: bool,
    limit: usize,
) -> Result<(), EngineError> {
    if leading {
        text.push_str(NL);
    }
    let label_width = fields
        .iter()
        .map(|(name, _)| display_width(name))
        .max()
        .unwrap_or(0);
    for (name, value) in fields {
        let padding = label_width.saturating_sub(display_width(name));
        let label_bytes = name
            .len()
            .saturating_add(padding)
            .saturating_add(3)
            .saturating_add(if ansi { HEADER.len() + RESET.len() } else { 0 });
        if text
            .len()
            .checked_add(label_bytes)
            .is_none_or(|bytes| bytes > limit)
        {
            return Err(EngineError::new("Formatted output byte limit exceeded"));
        }
        styled(
            text,
            &format!("{} : ", pad(name, label_width, false)),
            HEADER,
            ansi,
        );
        let value = summary(value)?;
        if value.len() > limit.saturating_sub(text.len()) {
            return Err(EngineError::new("Formatted output byte limit exceeded"));
        }
        for (index, line) in wrap_words(&value, width.saturating_sub(label_width + 3).max(1))
            .iter()
            .enumerate()
        {
            let line_bytes = line
                .len()
                .saturating_add(NL.len())
                .saturating_add(if index == 0 {
                    0
                } else {
                    label_width.saturating_add(3)
                });
            if text
                .len()
                .checked_add(line_bytes)
                .is_none_or(|bytes| bytes > limit)
            {
                return Err(EngineError::new("Formatted output byte limit exceeded"));
            }
            if index != 0 {
                text.push_str(&" ".repeat(label_width + 3));
            }
            text.push_str(line);
            text.push_str(NL);
        }
    }
    text.push_str(NL);
    Ok(())
}

fn truncate_aligned(value: &str, width: usize, right: bool) -> String {
    if display_width(value) <= width {
        return value.into();
    }
    if width == 0 {
        return String::new();
    }
    let ellipsis = usize::from(width > 1);
    let target = width - ellipsis;
    let mut units = value.encode_utf16().collect::<Vec<_>>();
    if right {
        units.reverse();
    }
    let mut retained = Vec::new();
    let mut used = 0;
    for unit in units {
        let size = code_unit_width(unit);
        if size > target - used {
            break;
        }
        retained.push(unit);
        used += size;
    }
    if right {
        retained.reverse();
    }
    let result = display_line(&retained);
    if ellipsis == 0 {
        result
    } else if right {
        format!("…{result}")
    } else {
        format!("{result}…")
    }
}

fn pad(value: &str, width: usize, right: bool) -> String {
    let spaces = " ".repeat(width.saturating_sub(display_width(value)));
    if right {
        format!("{spaces}{value}")
    } else {
        format!("{value}{spaces}")
    }
}

fn table_value(value: &str, width: usize) -> String {
    table_value_aligned(value, width, false)
}

fn table_value_aligned(value: &str, width: usize, right: bool) -> String {
    if let Some(end) = value.find(['\r', '\n']) {
        truncate_aligned(&format!("{}…", &value[..end]), width, right)
    } else {
        truncate_aligned(value, width, right)
    }
}

fn wrap_words(value: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in value.replace("\r\n", "\n").split(['\r', '\n']) {
        let mut line = Vec::new();
        let mut used = 0;
        for word in paragraph.split_inclusive([' ', '\t']) {
            let size = display_width(word);
            if size > width {
                for mut unit in word.encode_utf16() {
                    let mut size = code_unit_width(unit);
                    if size > width {
                        unit = u16::from(b'?');
                        size = 1;
                    }
                    if size > width.saturating_sub(used) {
                        lines.push(display_line(&line));
                        line.clear();
                        used = 0;
                    }
                    line.push(unit);
                    used += size;
                }
            } else {
                if size > width.saturating_sub(used) {
                    lines.push(display_line(&line));
                    line.clear();
                    used = 0;
                }
                line.extend(word.encode_utf16());
                used += size;
            }
        }
        if !line.is_empty() || paragraph.is_empty() {
            lines.push(display_line(&line));
        }
    }
    lines
}

fn display_line(units: &[u16]) -> String {
    // PowerShell wraps individual UTF-16 units. Its UTF-8 output encoder replaces
    // a surrogate split across display lines; this is display-only, not file decoding.
    char::decode_utf16(units.iter().copied())
        .map(|value| value.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn code_unit_width(value: u16) -> usize {
    if matches!(value,0x1100..=0x115f|0x2329|0x232a|0xac00..=0xd7a3|0xf900..=0xfaff|0xfe10..=0xfe19|0xfe30..=0xfe6f|0xff00..=0xff60|0xffe0..=0xffe6)
        || ((0x2e80..=0xa4cf).contains(&value) && value != 0x303f)
    {
        2
    } else {
        1
    }
}

fn character_width(value: char) -> usize {
    // ConsoleControl.LengthInBufferCells counts UTF-16 code units, not
    // graphemes: combining marks occupy one cell and each surrogate one.
    let mut buffer = [0; 2];
    value
        .encode_utf16(&mut buffer)
        .iter()
        .copied()
        .map(code_unit_width)
        .sum()
}

fn display_width(value: &str) -> usize {
    value.chars().map(character_width).sum()
}

fn last_write_time(time: SystemTime) -> Result<String, EngineError> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }

        #[repr(C)]
        #[derive(Default)]
        struct DateTime {
            year: u16,
            month: u16,
            weekday: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            millisecond: u16,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn FileTimeToSystemTime(file: *const FileTime, time: *mut DateTime) -> i32;
            fn SystemTimeToTzSpecificLocalTime(
                zone: *const std::ffi::c_void,
                utc: *const DateTime,
                local: *mut DateTime,
            ) -> i32;
        }
        let ticks = match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => 116_444_736_000_000_000u64
                .checked_add(duration.as_secs().saturating_mul(10_000_000))
                .and_then(|value| value.checked_add(u64::from(duration.subsec_nanos() / 100))),
            Err(error) => 116_444_736_000_000_000u64.checked_sub(
                error
                    .duration()
                    .as_secs()
                    .saturating_mul(10_000_000)
                    .saturating_add(u64::from(error.duration().subsec_nanos() / 100)),
            ),
        }
        .ok_or_else(|| EngineError::new("Filesystem display time out of range"))?;
        let file = FileTime {
            low: ticks as u32,
            high: (ticks >> 32) as u32,
        };
        let mut utc = DateTime::default();
        let mut local = DateTime::default();
        // SAFETY: all pointers reference initialized, correctly laid out native structures; null selects the current time zone.
        if unsafe { FileTimeToSystemTime(&file, &mut utc) } == 0
            || unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } == 0
        {
            return Err(EngineError::new("Cannot convert filesystem display time"));
        }
        let date = format!("{}/{}/{}", local.month, local.day, local.year);
        let hour = match local.hour % 12 {
            0 => 12,
            value => value,
        };
        let clock = format!(
            "{hour}:{} {}",
            format_args!("{:02}", local.minute),
            if local.hour < 12 { "AM" } else { "PM" }
        );
        Ok(format!("{date:>10} {clock:>8}"))
    }
    #[cfg(not(windows))]
    {
        let _ = time;
        Err(EngineError::new(
            "Native filesystem display requires Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(ansi: bool) -> Context {
        let mut context = Context::current().unwrap();
        context.rendering = RenderingProfile {
            width: 120,
            ansi,
            supported: true,
        };
        context
    }

    fn object(kind: ObjectKind, fields: &[(&str, Value)]) -> Value {
        Value::Object(NativeObject::new(
            kind,
            fields
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        ))
    }

    fn rendered(values: &[Value], ansi: bool) -> String {
        let mut session = OutputSession::new(&context(ansi));
        let mut bytes = session.render(values).unwrap();
        bytes.extend(session.finish_bytes().unwrap());
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn path_view_ansi_and_plain_match_captured_host() {
        let values = [object(
            ObjectKind::PathInfo,
            &[("Path", Value::String("C:\\work".into()))],
        )];
        assert_eq!(
            rendered(&values, false),
            format!("{NL}Path{NL}----{NL}C:\\work{NL}{NL}")
        );
        assert_eq!(
            rendered(&values, true),
            format!("{NL}{HEADER}Path{RESET}{NL}{HEADER}----{RESET}{NL}C:\\work{NL}{NL}")
        );
    }

    #[test]
    fn selected_lists_reject_oversized_labels_and_wrapping_before_buffering() {
        for long_label in [false, true] {
            let mut context = context(false);
            context.limits.max_output_bytes = 128;
            let names = (0..5)
                .map(|index| {
                    if index == 0 && long_label {
                        "x".repeat(1024)
                    } else {
                        format!("field{index}")
                    }
                })
                .collect::<Vec<_>>();
            let fields = names
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    (
                        name.clone(),
                        if index == 0 && !long_label {
                            Value::String("x".repeat(4096))
                        } else {
                            Value::Int(1)
                        },
                    )
                })
                .collect();
            let value = Value::Object(
                NativeObject::new(ObjectKind::Selected, fields).with_display(ObjectDisplay::Json {
                    property_order: names,
                }),
            );
            let mut session = OutputSession::new(&context);
            let error = session.render(&[value]).unwrap_err();
            assert!(error.message.contains("byte limit"));
            assert!(
                session.pending.is_empty(),
                "list formatting must not defer an unbounded allocation"
            );
        }
    }

    #[test]
    fn selected_autosizing_and_scalar_order_persist_across_emissions() {
        let row = |a: &str, b: i64| {
            let Value::Object(object) = object(
                ObjectKind::Selected,
                &[("A", Value::String(a.into())), ("B", Value::Int(b))],
            ) else {
                unreachable!()
            };
            Value::Object(object.with_display(ObjectDisplay::Selected {
                property_order: vec!["A".into(), "B".into()],
            }))
        };
        let mut session = OutputSession::new(&context(false));
        let mut bytes = session.render(&[row("x", 1)]).unwrap();
        bytes.extend(
            session
                .render(&[Value::String("between".into()), row("long", 22)])
                .unwrap(),
        );
        bytes.extend(session.finish_bytes().unwrap());
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("{NL}A     B{NL}-     -{NL}x     1{NL}between{NL}long 22{NL}{NL}")
        );
    }

    #[test]
    fn match_view_emphasizes_only_first_literal_match_and_plain_has_no_ansi() {
        let Value::Object(object) = object(
            ObjectKind::Match,
            &[
                ("Line", Value::String("a b a".into())),
                ("LineNumber", Value::Int(1)),
                ("Path", Value::String("InputStream".into())),
            ],
        ) else {
            unreachable!()
        };
        let value = Value::Object(object.with_display(ObjectDisplay::Match {
            pattern: "a".into(),
            is_file: false,
        }));
        assert_eq!(
            rendered(std::slice::from_ref(&value), true),
            format!("{NL}\x1b[7ma{RESET} b a{NL}{NL}")
        );
        assert_eq!(rendered(&[value], false), format!("{NL}a b a{NL}{NL}"));
    }

    #[test]
    fn measure_view_uses_list_and_null_fields() {
        let value = object(
            ObjectKind::Measure,
            &[("Count", Value::Int(2)), ("Sum", Value::Int(3))],
        );
        let expected=format!("{NL}Count             : 2{NL}Average           : {NL}Sum               : 3{NL}Maximum           : {NL}Minimum           : {NL}StandardDeviation : {NL}Property          : {NL}{NL}");
        assert_eq!(rendered(&[value], false), expected);
    }

    #[test]
    fn long_directory_words_hard_wrap_without_treating_ascii_hyphens_as_delimiters() {
        let value = format!("    Directory: C:\\{}", "segment-with-hyphens".repeat(8));
        assert_eq!(
            wrap_words(&value, 120),
            vec![value[..120].to_owned(), value[120..].to_owned()]
        );
    }

    #[test]
    fn selected_cells_use_display_width_and_abbreviate_embedded_newlines() {
        let row = |a: &str, b: i64| {
            let Value::Object(object) = object(
                ObjectKind::Selected,
                &[("A", Value::String(a.into())), ("B", Value::Int(b))],
            ) else {
                unreachable!()
            };
            Value::Object(object.with_display(ObjectDisplay::Selected {
                property_order: vec!["A".into(), "B".into()],
            }))
        };
        assert_eq!(
            rendered(&[row("雪", 1), row("x", 2)], false),
            format!("{NL}A  B{NL}-  -{NL}雪 1{NL}x  2{NL}{NL}")
        );
        assert_eq!(
            rendered(&[row("a\nb", 1)], false),
            format!("{NL}A   B{NL}-   -{NL}a…  1{NL}{NL}")
        );
    }

    #[test]
    fn unicode_widths_follow_console_host_utf16_cells_not_graphemes_or_bytes() {
        for (text, width) in [("é", 1), ("e\u{301}", 2), ("雪", 2), ("😀", 2), ("👨‍👩‍👧‍👦", 11)]
        {
            assert_eq!(display_width(text), width, "text={text:?}");
        }
        assert_eq!(
            wrap_words(&format!("{}雪.txt", "a".repeat(68)), 69),
            vec!["a".repeat(68), "雪.txt".into()]
        );
        assert_eq!(
            wrap_words(&format!("{}😀.txt", "a".repeat(68)), 69),
            vec![format!("{}�", "a".repeat(68)), "�.txt".into()]
        );
        assert_eq!(
            wrap_words(&format!("{}😀.txt", "a".repeat(68)), 70),
            vec![format!("{}😀", "a".repeat(68)), ".txt".into()]
        );
    }

    #[test]
    fn selected_alignment_uses_first_object_type_even_when_first_value_is_null() {
        let row = |name: &str, length: Value| {
            let Value::Object(object) = object(
                ObjectKind::Selected,
                &[("Name", Value::String(name.into())), ("Length", length)],
            ) else {
                unreachable!()
            };
            Value::Object(object.with_display(ObjectDisplay::Selected {
                property_order: vec!["Name".into(), "Length".into()],
            }))
        };
        assert_eq!(
            rendered(&[row("資料", Value::Null), row("a", Value::Int(1))], false),
            format!("{NL}Name Length{NL}---- ------{NL}資料 {NL}a    1{NL}{NL}")
        );
    }

    #[test]
    fn ordinary_console_widths_render_filesystem_and_generic_objects_without_mutating_console() {
        for width in [80, 100, 120, 160, 240, 2048] {
            for ansi in [false, true] {
                let mut context = context(ansi);
                context.rendering.width = width;
                assert!(supports_profile(&context.rendering), "width={width}");
                assert!(
                    crate::plan("Get-Location | Select-Object -Property Path", &context).is_ok(),
                    "width={width}"
                );
                let parent = format!("C:\\{}", "segment-with-hyphens".repeat(width / 10 + 1));
                let name = format!("{}.txt", "界".repeat(width));
                let full_name = format!("{parent}\\{name}");
                let Value::Object(object) = object(
                    ObjectKind::FileSystem,
                    &[
                        ("Name", Value::String(name)),
                        ("FullName", Value::String(full_name.clone())),
                        ("Length", Value::Int(1)),
                    ],
                ) else {
                    unreachable!()
                };
                let value = Value::Object(object.with_display(ObjectDisplay::FileSystem {
                    attributes: 0x20,
                    modified: UNIX_EPOCH,
                }));
                let mut host = OutputSession::new(&context);
                let mut bytes = host.render(std::slice::from_ref(&value)).unwrap();
                bytes.extend(host.finish_bytes().unwrap());
                let text = String::from_utf8(bytes).unwrap();
                let group = text
                    .split(NL)
                    .skip(1)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                assert_eq!(group.concat(), format!("    Directory: {parent}"));
                assert!(
                    group.iter().all(|line| display_width(line) < width),
                    "width={width}"
                );

                let mut file = OutputSession::plain(&context);
                let mut bytes = file.render(&[value]).unwrap();
                bytes.extend(file.finish_bytes().unwrap());
                let text = String::from_utf8(bytes).unwrap();
                assert!(text.starts_with(&format!("{NL}    Directory: {parent}{NL}{NL}")));
                assert!(!text.contains('\x1b'));

                let selected = Value::Object(
                    NativeObject::new(
                        ObjectKind::Selected,
                        BTreeMap::from([("FullName".into(), Value::String(full_name))]),
                    )
                    .with_display(ObjectDisplay::Selected {
                        property_order: vec!["FullName".into()],
                    }),
                );
                let mut session = OutputSession::new(&context);
                let mut bytes = session.render(&[selected]).unwrap();
                bytes.extend(session.finish_bytes().unwrap());
                let text = String::from_utf8(bytes).unwrap();
                let row = text
                    .split(NL)
                    .find(|line| line.starts_with("C:\\"))
                    .unwrap();
                assert_eq!(display_width(row), width - 1);
                assert!(row.ends_with('…'));
            }
        }
    }

    #[test]
    fn startup_styles_follow_term_and_no_color_without_changing_process_environment() {
        for (term, no_color, ansi) in [
            (None, None, true),
            (Some("dumb"), None, false),
            (Some("xterm-mono"), None, false),
            (Some("xtermm"), None, false),
            (Some("xterm-256color"), None, true),
            (None, Some(""), false),
        ] {
            let mut environment = BTreeMap::new();
            if let Some(term) = term {
                environment.insert(OsString::from("TERM"), OsString::from(term));
            }
            if let Some(no_color) = no_color {
                environment.insert(OsString::from("NO_COLOR"), OsString::from(no_color));
            }
            assert_eq!(capture_profile(&environment).ansi, ansi);
        }
    }
}
