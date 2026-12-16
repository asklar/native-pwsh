// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(windows)]
use native_pwsh::process;
use native_pwsh::{Context, EngineError, Output, Session, Stream};
use std::ffi::c_void;
use std::io::Write;
use std::ptr::NonNull;

#[path = "../repl/src/abi.rs"]
mod abi;
#[cfg(not(windows))]
#[path = "../repl/src/editor.rs"]
mod editor;

#[derive(Default)]
struct Reply {
    bytes: Vec<u8>,
    invalid: bool,
}

unsafe extern "C" fn receive(output: *mut c_void, text: abi::Text) {
    // Both the callback context and borrowed text remain live for this call only.
    let reply = unsafe { &mut *output.cast::<Reply>() };
    match unsafe { text.as_str() } {
        Ok(text) => reply.bytes.extend_from_slice(text.as_bytes()),
        Err(_) => reply.invalid = true,
    }
}

unsafe extern "C" fn validate(text: abi::Text) -> i32 {
    std::panic::catch_unwind(|| match unsafe { text.as_str() } {
        Ok(text) => i32::from(Session::needs_more_input(text)),
        Err(_) => abi::ERROR,
    })
    .unwrap_or(abi::ERROR)
}

impl Reply {
    fn context(&mut self) -> *mut c_void {
        (self as *mut Self).cast()
    }
    fn text(self) -> Result<String, EngineError> {
        if self.invalid {
            return Err(EngineError::new(
                "interactive component returned invalid text",
            ));
        }
        String::from_utf8(self.bytes)
            .map_err(|_| EngineError::new("interactive component returned invalid UTF-8"))
    }
    fn error(self) -> EngineError {
        match self.text() {
            Ok(text) if !text.is_empty() => EngineError::new(text),
            Ok(_) => EngineError::new("interactive editor operation failed"),
            Err(error) => error,
        }
    }
}

struct Editor {
    api: abi::Api,
    handle: NonNull<c_void>,
}

impl Editor {
    fn new(maximum: usize) -> Result<Self, EngineError> {
        let api = load()?;
        if api.version != abi::VERSION || api.size != std::mem::size_of::<abi::Api>() {
            return Err(EngineError::new(
                "interactive component ABI mismatch; use the matching executable and editor DLL",
            ));
        }
        let mut reply = Reply::default();
        let handle = unsafe { (api.create)(maximum, validate, receive, reply.context()) };
        Ok(Self {
            api,
            handle: NonNull::new(handle).ok_or_else(|| reply.error())?,
        })
    }

    fn read(&mut self, prompt: &str, session: &Session) -> Result<Input, EngineError> {
        let mut commands: Vec<String> = session.command_names().map(str::to_owned).collect();
        commands.sort_by_key(|name| name.to_ascii_lowercase());
        commands.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        let mut variables: Vec<String> = session
            .variable_names()
            .map(|name| format!("${name}"))
            .chain(
                session
                    .environment_names()
                    .map(|name| format!("$env:{name}")),
            )
            .collect();
        variables.sort_by_key(|name| name.to_lowercase());
        variables.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        let command_text: Vec<_> = commands.iter().map(|value| abi::Text::new(value)).collect();
        let variable_text: Vec<_> = variables
            .iter()
            .map(|value| abi::Text::new(value))
            .collect();
        let request = abi::Request {
            prompt: abi::Text::new(prompt),
            cwd: abi::Text::new(
                session
                    .context
                    .cwd
                    .to_str()
                    .ok_or_else(|| EngineError::new("interactive session cwd must be UTF-8"))?,
            ),
            commands: command_text.as_ptr(),
            command_count: command_text.len(),
            variables: variable_text.as_ptr(),
            variable_count: variable_text.len(),
        };
        let mut reply = Reply::default();
        // The DLL copies completion names and emits input synchronously. Nothing
        // borrowed here is retained by it after read returns.
        match unsafe { (self.api.read)(self.handle.as_ptr(), &request, receive, reply.context()) } {
            abi::LINE => reply.text().map(Input::Line),
            abi::INTERRUPTED => Ok(Input::Interrupted),
            abi::EOF => Ok(Input::Eof),
            abi::ERROR => Err(reply.error()),
            _ => Err(EngineError::new(
                "interactive component returned an invalid input status",
            )),
        }
    }

    fn clear(&mut self) -> Result<(), EngineError> {
        let mut reply = Reply::default();
        match unsafe { (self.api.clear)(self.handle.as_ptr(), receive, reply.context()) } {
            abi::LINE => Ok(()),
            _ => Err(reply.error()),
        }
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        // Only the allocating component destroys its opaque editor handle.
        unsafe {
            (self.api.destroy)(self.handle.as_ptr());
        }
    }
}

enum Input {
    Line(String),
    Interrupted,
    Eof,
}

struct InteractiveOutput<'a>(&'a mut Editor);
impl Output for InteractiveOutput<'_> {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        Output::write(&mut super::StandardOutput, stream, bytes)
    }
    fn clear_host(&mut self) -> Result<(), EngineError> {
        self.0.clear()
    }
}

#[cold]
#[inline(never)]
pub(super) fn run(no_logo: bool) -> Result<i32, EngineError> {
    let mut context = Context::current()?;
    context.shell_filesystem_streaming = true;
    context.clear_host = true;
    context.native_console = true;
    let mut editor = Editor::new(context.limits.max_source_bytes)?;
    let mut session = Session::new(context);
    if !no_logo {
        writeln!(
            std::io::stdout().lock(),
            "native-pwsh: native-only interactive session; no profiles or pwsh fallback."
        )?;
    }
    loop {
        session
            .context
            .cancelled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let prompt = format!("native-pwsh {}> ", session.context.cwd.display());
        let source = match editor.read(&prompt, &session)? {
            Input::Line(source) => source,
            Input::Interrupted => {
                writeln!(std::io::stdout().lock(), "^C")?;
                continue;
            }
            Input::Eof => return Ok(0),
        };
        if source.trim().is_empty() {
            continue;
        }
        // Rustyline owns raw mode/Ctrl+C only during read; execution and process
        // cancellation stay entirely in this host after the editor returns.
        #[cfg(windows)]
        let _console = process::ConsoleCancellation::install(&session.context)?;
        match session.execute(&source, &mut InteractiveOutput(&mut editor)) {
            Ok(result) if result.exited => return Ok(result.completion.exit_code),
            Ok(_) => {}
            Err(error) => eprintln!("{error}"),
        }
    }
}

#[cfg(not(windows))]
fn load() -> Result<abi::Api, EngineError> {
    Ok(editor::API)
}

#[cfg(windows)]
fn load() -> Result<abi::Api, EngineError> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(path: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn SetThreadErrorMode(mode: u32, previous: *mut u32) -> i32;
    }
    let path = std::env::current_exe()?.with_file_name("native_pwsh_repl.dll");
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // A corrupt/missing optional editor is a terminal error, never a modal
    // Windows loader dialog. Change only this thread and restore its exact mode.
    let mut previous = 0;
    if unsafe { SetThreadErrorMode(0x0001 | 0x8000, &mut previous) } == 0 {
        return Err(EngineError::new(format!(
            "cannot configure interactive component loading: {}",
            std::io::Error::last_os_error()
        )));
    }
    // Adjacent component plus system dependencies only: never search PATH/cwd.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0x100 | 0x800) };
    let load_error = std::io::Error::last_os_error();
    if unsafe { SetThreadErrorMode(previous, std::ptr::null_mut()) } == 0 {
        return Err(EngineError::new(format!(
            "cannot restore thread mode after loading interactive component: {}",
            std::io::Error::last_os_error()
        )));
    }
    if module.is_null() {
        return Err(EngineError::new(format!("cannot load interactive component {}: {load_error}; keep native-pwsh.exe and native_pwsh_repl.dll together",path.display())));
    }
    // Keep loaded through process exit: function pointers and editor TLS live here.
    let entry = unsafe { GetProcAddress(module, c"native_pwsh_editor_v3".as_ptr().cast()) };
    if entry.is_null() {
        return Err(EngineError::new("interactive component has no editor v3 interface; use the matching executable and editor DLL"));
    }
    let get: unsafe extern "C" fn(u32, usize) -> *const abi::Api =
        unsafe { std::mem::transmute(entry) };
    unsafe { get(abi::VERSION, std::mem::size_of::<abi::Api>()).as_ref() }
        .copied()
        .ok_or_else(|| EngineError::new("interactive component returned no editor interface"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_callbacks_own_received_text_and_validate_multiline_without_execution() {
        let mut reply = Reply::default();
        {
            let source = String::from("雪-$env:PATH");
            unsafe {
                receive(reply.context(), abi::Text::new(&source));
            }
        }
        assert_eq!(reply.text().unwrap(), "雪-$env:PATH");
        assert_eq!(unsafe { validate(abi::Text::new("if ($true) {")) }, 1);
        assert_eq!(unsafe { validate(abi::Text::new("'complete'")) }, 0);
        let invalid = abi::Text {
            data: std::ptr::null(),
            len: 1,
        };
        assert_eq!(unsafe { validate(invalid) }, abi::ERROR);
        let mut reply = Reply::default();
        unsafe {
            receive(reply.context(), invalid);
        }
        assert!(reply.text().is_err());
    }
}
