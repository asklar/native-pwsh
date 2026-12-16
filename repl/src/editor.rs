// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::abi::{self, Api, Emit, Request, Text, Validate};
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::MemHistory;
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{Behavior, CompletionType, Config, Editor, Helper};
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;

#[path = "completion.rs"]
mod completion;
#[path = "controls.rs"]
mod controls;
#[path = "prompt.rs"]
mod prompt;
#[path = "settings.rs"]
mod settings;

struct ReplHelper {
    commands: Vec<String>,
    variables: Vec<String>,
    maximum: usize,
    validate: Validate,
    cwd: PathBuf,
    sweep: prompt::Sweep,
    settings: settings::Settings,
}

impl Helper for ReplHelper {
    fn clear_on_escape(&self) -> bool {
        true
    }
}
impl Highlighter for ReplHelper {
    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        default: bool,
    ) -> std::borrow::Cow<'b, str> {
        self.sweep.highlight(prompt, default)
    }

    fn refresh_interval(&self) -> Option<std::time::Duration> {
        self.sweep.interval()
    }

    fn highlight_finish(&self) {
        self.sweep.finish();
    }

    fn highlight_prompt_prefix(&self) -> Option<std::borrow::Cow<'_, str>> {
        self.sweep.prefix()
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> std::borrow::Cow<'h, str> {
        if prompt::colors_allowed() {
            std::borrow::Cow::Owned(format!("\x1b[90m{hint}\x1b[39m"))
        } else {
            std::borrow::Cow::Borrowed(hint)
        }
    }
}
impl Hinter for ReplHelper {
    type Hint = controls::Hint;

    fn hint(&self, line: &str, position: usize, _: &rustyline::Context<'_>) -> Option<Self::Hint> {
        controls::hint(line, position)
    }

    fn hint_completion_on_tab(&self, line: &str, position: usize) -> bool {
        controls::hint(line, position).is_some_and(|hint| hint.completion.is_some())
    }
}

impl Completer for ReplHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        position: usize,
        _: &rustyline::Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        if let Some(choices) = controls::complete(line, position) {
            return Ok(choices);
        }
        let Some(before) = line.get(..position) else {
            return Ok((position, Vec::new()));
        };
        if let Some(start) = before.rfind('$') {
            let prefix = &before[start..];
            if !before[..start].contains(['\'', '`', '#'])
                && prefix.chars().all(|ch| {
                    ch == '$' || ch == ':' || ch == '_' || ch == '?' || ch.is_alphanumeric()
                })
            {
                let prefix = prefix.to_lowercase();
                return Ok((
                    start,
                    self.variables
                        .iter()
                        .filter(|name| name.to_lowercase().starts_with(&prefix))
                        .map(|name| Pair {
                            display: name.clone(),
                            replacement: name.clone(),
                        })
                        .collect(),
                ));
            }
        }
        completion::complete(&self.cwd, &self.commands, line, position)
    }
}

impl Validator for ReplHelper {
    fn validate(&self, context: &mut ValidationContext<'_>) -> rustyline::Result<ValidationResult> {
        let source = context.input();
        Ok(if source.len() > self.maximum {
            ValidationResult::Invalid(Some("interactive source limit exceeded".into()))
        } else {
            match unsafe { (self.validate)(Text::new(source)) } {
                0 => ValidationResult::Valid(None),
                1 => ValidationResult::Incomplete,
                _ => {
                    return Err(ReadlineError::Io(std::io::Error::other(
                        "host input validation failed",
                    )))
                }
            }
        })
    }
}

type LineEditor = Editor<ReplHelper, MemHistory>;

fn create(maximum: usize, validate: Validate) -> Result<LineEditor, String> {
    if maximum == 0 || maximum > isize::MAX as usize {
        return Err("invalid interactive source limit".into());
    }
    let settings = settings::Settings::load()?;
    let config = Config::builder()
        .behavior(Behavior::PreferTerm)
        .max_history_size(100)
        .map_err(|e| e.to_string())?
        .completion_type(CompletionType::Circular)
        .keyseq_timeout(Some(50))
        .bell_style(rustyline::config::BellStyle::None)
        .build();
    let mut editor = LineEditor::with_config(config).map_err(|e| e.to_string())?;
    editor.set_helper(Some(ReplHelper {
        commands: Vec::new(),
        variables: Vec::new(),
        maximum,
        validate,
        cwd: PathBuf::new(),
        sweep: prompt::Sweep::default(),
        settings,
    }));
    Ok(editor)
}

unsafe fn names(data: *const Text, count: usize, maximum: usize) -> Result<Vec<String>, String> {
    if count > 65536 || (count != 0 && data.is_null()) {
        return Err("invalid editor completion list".into());
    }
    let list = if count == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(data, count) }
    };
    let mut bytes = 0usize;
    list.iter()
        .map(|value| {
            let value = unsafe { value.as_str() }?;
            bytes = bytes
                .checked_add(value.len())
                .filter(|n| *n <= maximum)
                .ok_or("editor completion byte limit exceeded")?;
            Ok(value.to_owned())
        })
        .collect()
}

fn boundary<T>(
    emit: Emit,
    output: *mut c_void,
    operation: impl FnOnce() -> Result<T, String>,
) -> Option<T> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation))
        .unwrap_or_else(|_| Err("interactive editor panicked".into()));
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            unsafe {
                emit(output, Text::new(&error));
            }
            None
        }
    }
}

unsafe extern "C" fn create_api(
    maximum: usize,
    validate: Validate,
    emit: Emit,
    output: *mut c_void,
) -> *mut c_void {
    boundary(emit, output, || create(maximum, validate)).map_or(std::ptr::null_mut(), |editor| {
        Box::into_raw(Box::new(editor)).cast()
    })
}

unsafe extern "C" fn read_api(
    handle: *mut c_void,
    request: *const Request,
    emit: Emit,
    output: *mut c_void,
) -> i32 {
    boundary(emit, output, || {
        let editor =
            unsafe { handle.cast::<LineEditor>().as_mut() }.ok_or("missing editor handle")?;
        let request = unsafe { request.as_ref() }.ok_or("missing editor request")?;
        let maximum = editor.helper().unwrap().maximum;
        let prompt = unsafe { request.prompt.as_str() }?;
        if prompt.len() > maximum {
            return Err("interactive prompt limit exceeded".into());
        }
        let helper = editor.helper_mut().unwrap();
        let cwd = unsafe { request.cwd.as_str() }?;
        if cwd.len() > maximum || !std::path::Path::new(cwd).is_absolute() {
            return Err("invalid editor session cwd".into());
        }
        helper.cwd = PathBuf::from(cwd);
        helper.commands = unsafe { names(request.commands, request.command_count, maximum) }?;
        helper.variables = unsafe { names(request.variables, request.variable_count, maximum) }?;
        loop {
            let helper = editor.helper().unwrap();
            helper.sweep.begin(helper.settings.animate);
            match editor.readline(prompt) {
                Ok(source) => {
                    if source.len() > maximum {
                        return Err("interactive source limit exceeded".into());
                    }
                    if !source.trim().is_empty() && source.len() <= 16 * 1024 {
                        editor
                            .add_history_entry(source.as_str())
                            .map_err(|e| e.to_string())?;
                    }
                    if let Some(command) = controls::parse(&source) {
                        let result = command.map_err(str::to_string).and_then(|command| {
                            controls::run(command, &mut editor.helper_mut().unwrap().settings)
                        });
                        match result {
                            Ok(message) => writeln!(std::io::stdout().lock(), "{message}"),
                            Err(error) => writeln!(std::io::stderr().lock(), "REPL: {error}"),
                        }
                        .map_err(|error| error.to_string())?;
                        continue;
                    }
                    unsafe {
                        emit(output, Text::new(&source));
                    }
                    return Ok(abi::LINE);
                }
                Err(ReadlineError::Interrupted) => return Ok(abi::INTERRUPTED),
                Err(ReadlineError::Eof) => return Ok(abi::EOF),
                Err(error) => return Err(format!("interactive input: {error}")),
            }
        }
    })
    .unwrap_or(abi::ERROR)
}

unsafe extern "C" fn clear_api(handle: *mut c_void, emit: Emit, output: *mut c_void) -> i32 {
    boundary(emit, output, || {
        let editor =
            unsafe { handle.cast::<LineEditor>().as_mut() }.ok_or("missing editor handle")?;
        editor.clear_screen().map_err(|e| e.to_string())?;
        Ok(abi::LINE)
    })
    .unwrap_or(abi::ERROR)
}

unsafe extern "C" fn destroy_api(handle: *mut c_void) {
    if !handle.is_null() {
        // This handle was allocated by create_api in this same component.
        drop(unsafe { Box::from_raw(handle.cast::<LineEditor>()) });
    }
}

pub(super) static API: Api = Api {
    version: abi::VERSION,
    size: std::mem::size_of::<Api>(),
    create: create_api,
    read: read_api,
    clear: clear_api,
    destroy: destroy_api,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_completes_command_tokens_without_rewriting_arguments_or_quotes() {
        let helper = ReplHelper {
            commands: vec!["Get-Content".into(), "Get-ChildItem".into(), "greet".into()],
            variables: vec!["$local".into(), "$env:NATIVE_TEST".into()],
            maximum: 1024,
            validate: complete,
            cwd: std::env::temp_dir().join("native-editor-absent-completion-fixture"),
            sweep: prompt::Sweep::default(),
            settings: settings::Settings::test_settings(),
        };
        let history = MemHistory::new();
        let context = rustyline::Context::new(&history);
        let (start, choices) = helper.complete("Get-Con", 7, &context).unwrap();
        assert_eq!(start, 0);
        assert_eq!(choices[0].replacement, "Get-Content");
        let (start, choices) = helper.complete("1 | Get-Con", 11, &context).unwrap();
        assert_eq!(start, 4);
        assert_eq!(choices[0].replacement, "Get-Content");
        for line in [
            "Write-Output Get-Con",
            "'Get-Con",
            "\"Get-Con",
            "",
            "'text; Get-Con",
            "\"text | Get-Con",
            "# ignored; Get-Con",
        ] {
            assert!(
                helper
                    .complete(line, line.len(), &context)
                    .unwrap()
                    .1
                    .is_empty(),
                "{line}"
            );
        }
        assert_eq!(
            helper.complete("gre", 3, &context).unwrap().1[0].replacement,
            "greet"
        );
        assert_eq!(
            helper.complete("$lo", 3, &context).unwrap().1[0].replacement,
            "$local"
        );
        assert_eq!(
            helper.complete("$env:NAT", 8, &context).unwrap().1[0].replacement,
            "$env:NATIVE_TEST"
        );
        assert!(helper.complete("'$lo", 4, &context).unwrap().1.is_empty());
    }

    unsafe extern "C" fn complete(_: Text) -> i32 {
        0
    }

    #[test]
    fn completion_lists_are_copied_and_checked_before_use() {
        let source = String::from("$env:雪");
        let list = [Text::new(&source)];
        let names = unsafe { super::names(list.as_ptr(), 1, 128) }.unwrap();
        drop(source);
        assert_eq!(names, ["$env:雪"]);
        assert!(unsafe { super::names(std::ptr::null(), 1, 128) }.is_err());
        let source = "too long";
        assert!(unsafe { super::names([Text::new(source)].as_ptr(), 1, 2) }.is_err());
        let invalid = [Text {
            data: std::ptr::null(),
            len: 1,
        }];
        assert!(unsafe { super::names(invalid.as_ptr(), 1, 128) }.is_err());
    }

    unsafe extern "C" fn capture(output: *mut c_void, text: Text) {
        unsafe { &mut *output.cast::<String>() }.push_str(unsafe { text.as_str() }.unwrap());
    }

    #[test]
    fn interface_errors_and_panics_return_diagnostics_without_unwinding_into_host() {
        let mut error = String::new();
        let output = (&mut error as *mut String).cast();
        assert_eq!(
            unsafe { read_api(std::ptr::null_mut(), std::ptr::null(), capture, output) },
            abi::ERROR
        );
        assert!(error.contains("missing editor handle"));
        error.clear();
        assert!(boundary::<()>(capture, output, || panic!("test-only editor fault")).is_none());
        assert_eq!(error, "interactive editor panicked");
        error.clear();
        assert!(unsafe { create_api(0, complete, capture, output) }.is_null());
        assert!(error.contains("invalid interactive source limit"));
        unsafe {
            destroy_api(std::ptr::null_mut());
        }
    }
}
