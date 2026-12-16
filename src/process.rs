// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::{Context, EngineError, Output, Stream, Unsupported, Value};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::Duration;

pub(crate) mod pipeline;

/// Opt-in, stderr-only phase diagnostics. No source, arguments, or environment values are logged.
pub struct PhaseTimer {
    phase: &'static str,
    started: Option<std::time::Instant>,
}

impl PhaseTimer {
    pub fn start(phase: &'static str) -> Self {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled = *ENABLED.get_or_init(|| {
            std::env::var_os("NATIVE_PWSH_PHASE_TIMINGS").is_some_and(|value| value == "1")
        });
        Self {
            phase,
            started: enabled.then(std::time::Instant::now),
        }
    }
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        use std::io::Write;
        if let Some(started) = self.started {
            let _ = writeln!(
                std::io::stderr().lock(),
                "{{\"native_pwsh_phase\":\"{}\",\"elapsed_us\":{}}}",
                self.phase,
                started.elapsed().as_micros()
            );
        }
    }
}

fn executable(path: PathBuf) -> Result<PathBuf, Unsupported> {
    #[cfg(windows)]
    let path = windows::application_alias_target(&path).unwrap_or(path);
    let extension = path.extension().and_then(OsStr::to_str).unwrap_or("");
    if cfg!(windows)
        && !extension.eq_ignore_ascii_case("exe")
        && !extension.eq_ignore_ascii_case("com")
    {
        return Err(Unsupported::new(
            "only native .exe/.com targets are supported",
        ));
    }
    let path = path
        .canonicalize()
        .map_err(|error| Unsupported::new(format!("cannot resolve executable: {error}")))?;
    if !path.is_file() {
        return Err(Unsupported::new("executable is not a file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path
            .metadata()
            .map_or(true, |m| m.permissions().mode() & 0o111 == 0)
        {
            return Err(Unsupported::new("target is not executable"));
        }
    }
    if std::env::current_exe()
        .ok()
        .and_then(|current| current.canonicalize().ok())
        .is_some_and(|current| same_path(&current, &path))
    {
        return Err(Unsupported::new("refusing recursive self invocation"));
    }
    Ok(path)
}

fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    if windows::same_file(left, right) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(left), Ok(right)) = (left.metadata(), right.metadata()) {
            return left.dev() == right.dev() && left.ino() == right.ino();
        }
    }
    if cfg!(windows) {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    } else {
        left == right
    }
}

/// Resolve against the supplied snapshot, without consulting the process cwd or environment.
/// PowerShell does not implicitly search the current directory for bare command names.
pub fn resolve_executable(name: &str, context: &Context) -> Result<PathBuf, Unsupported> {
    // Rust canonicalize returns this form on Windows. Accept only the unambiguous
    // extended drive spelling, not arbitrary device namespace paths.
    let name = if cfg!(windows) {
        name.strip_prefix("\\\\?\\")
            .filter(|tail| {
                let bytes = tail.as_bytes();
                bytes.first().is_some_and(u8::is_ascii_alphabetic)
                    && bytes.get(1) == Some(&b':')
                    && bytes.get(2) == Some(&b'\\')
            })
            .unwrap_or(name)
    } else {
        name
    };
    if name.is_empty() || name.contains(['\0', '"', '*', '?']) {
        return Err(Unsupported::new("invalid or wildcard executable name"));
    }
    if cfg!(windows) {
        let bytes = name.as_bytes();
        if name.starts_with("\\\\")
            || name.starts_with("//")
            || (bytes.get(1) == Some(&b':') && !matches!(bytes.get(2), Some(b'\\' | b'/')))
            || name.starts_with(['\\', '/'])
            || (name.contains(':')
                && (bytes.get(1) != Some(&b':') || name.matches(':').count() != 1))
        {
            return Err(Unsupported::new(
                "ambiguous drive or device executable path",
            ));
        }
    }

    let path = Path::new(name);
    let explicit = path.is_absolute() || name.contains(['\\', '/']);
    let extensions: Vec<String> = if cfg!(windows) && path.extension().is_none() {
        context
            .env("PATHEXT")
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|extension| {
                extension.starts_with('.')
                    && extension[1..]
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric())
                    && extension.len() > 1
            })
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    let directories: Vec<PathBuf> = if explicit {
        vec![context.cwd.clone()]
    } else {
        context
            .env("PATH")
            .map(|value| {
                std::env::split_paths(value)
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(|path| {
                        if path.is_absolute() {
                            path
                        } else {
                            context.cwd.join(path)
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    for directory in directories {
        if cfg!(windows) && !directory.is_absolute() {
            return Err(Unsupported::new("ambiguous PATH directory"));
        }
        for extension in &extensions {
            let candidate = directory.join(format!("{name}{extension}"));
            if candidate.is_file() || std::fs::symlink_metadata(&candidate).is_ok() {
                // Never skip an earlier .cmd/.bat match in favor of a later native target.
                return executable(candidate);
            }
        }
    }
    Err(Unsupported::new(format!(
        "native executable not found: {name}"
    )))
}

pub fn resolve_fallback(context: &Context, pinned: Option<&Path>) -> Result<PathBuf, EngineError> {
    if let Some(path) = pinned {
        if !path.is_absolute() {
            return Err(EngineError::new(
                "--fallback-pwsh requires an absolute path",
            ));
        }
        return executable(path.to_path_buf()).map_err(|reason| EngineError::new(reason.reason));
    }
    resolve_executable(if cfg!(windows) { "pwsh.exe" } else { "pwsh" }, context)
        .map_err(|reason| EngineError::new(format!("cannot resolve fallback pwsh: {reason}")))
}

fn command(path: &Path, context: &Context) -> Command {
    let mut command = Command::new(path);
    command
        .current_dir(&context.cwd)
        .env_clear()
        .envs(&context.environment)
        .stdin(Stdio::inherit());
    command
}

/// The caller must only invoke this after whole-source preflight has rejected the invocation.
pub fn run_fallback(
    source: &str,
    context: &Context,
    pinned: Option<&Path>,
) -> Result<i32, EngineError> {
    let arguments = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        source,
    ]
    .map(std::ffi::OsString::from);
    run_fallback_arguments(&arguments, context, pinned)
}

/// Delegate an unsupported invocation without adding, removing or reinterpreting pwsh flags.
pub fn run_fallback_arguments(
    arguments: &[std::ffi::OsString],
    context: &Context,
    pinned: Option<&Path>,
) -> Result<i32, EngineError> {
    context.check_cancelled()?;
    let resolution = PhaseTimer::start("fallback.resolve");
    let path = resolve_fallback(context, pinned)?;
    drop(resolution);
    let mut command = command(&path, context);
    command
        .args(arguments)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut child = ManagedChild::spawn(&mut command)?;
    exit_code(child.wait(context)?)
}

/// Execute a preflight-approved native command, preserving output bytes and nonzero status.
pub fn run_native(
    name: &str,
    args: &[String],
    context: &Context,
    output: &mut dyn Output,
) -> Result<i32, EngineError> {
    run_native_input(name, args, context, output, None, false)
}

pub fn run_native_input(
    name: &str,
    args: &[String],
    context: &Context,
    output: &mut dyn Output,
    input: Option<&[u8]>,
    inherit_output: bool,
) -> Result<i32, EngineError> {
    context.check_cancelled()?;
    #[cfg(windows)]
    let console = if inherit_output {
        Some(console_mode::ConsoleModeGuard::capture()?)
    } else {
        None
    };
    if args.iter().any(|arg| arg.contains(['"', '\0'])) {
        return Err(EngineError::new(
            "embedded quotes or NUL in native arguments are unsupported",
        ));
    }
    let path =
        resolve_executable(name, context).map_err(|reason| EngineError::new(reason.reason))?;
    let mut command = command(&path, context);
    command.args(args);
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    if inherit_output {
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = ManagedChild::spawn(&mut command)?;
    let stdin = child.child.stdin.take();
    if inherit_output {
        let result = std::thread::scope(|scope| {
            let writer = input
                .zip(stdin)
                .map(|(input, stdin)| scope.spawn(move || native_stdin(stdin, input)));
            let status = child.wait(context);
            if status.is_err() {
                child.terminate();
            }
            if let Some(writer) = writer {
                writer
                    .join()
                    .map_err(|_| EngineError::new("native stdin writer panicked"))??;
            }
            exit_code(status?)
        });
        #[cfg(windows)]
        if let Some(console) = console {
            if let Err(cleanup) = console.restore() {
                return Err(match result {
                    Err(error) => {
                        EngineError::new(format!("{error}; console restoration failed: {cleanup}"))
                    }
                    Ok(_) => cleanup,
                });
            }
        }
        return result;
    }
    let stdout = child.child.stdout.take().expect("piped stdout");
    let stderr = child.child.stderr.take().expect("piped stderr");
    let (sender, receiver) = mpsc::sync_channel(8);
    let result = std::thread::scope(|scope| {
        let writer = input
            .zip(stdin)
            .map(|(input, stdin)| scope.spawn(move || native_stdin(stdin, input)));
        let stdout_sender = sender.clone();
        scope.spawn(move || drain(stdout, Stream::Output, stdout_sender));
        scope.spawn(move || drain(stderr, Stream::Error, sender));
        let mut written = 0usize;
        let result = (|| {
            loop {
                context.check_cancelled()?;
                let message = match receiver.recv_timeout(Duration::from_millis(20)) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let (stream, bytes) = message?;
                written = written
                    .checked_add(bytes.len())
                    .ok_or_else(|| EngineError::new("native output limit exceeded"))?;
                if written > context.limits.max_output_bytes {
                    return Err(EngineError::new("native output limit exceeded"));
                }
                output.write(stream, &bytes)?;
            }
            Ok(())
        })();
        if result.is_err() {
            child.terminate();
        }
        // Release blocked senders before scoped threads are joined on callback failure.
        drop(receiver);
        let status = if result.is_ok() {
            child.wait(context)
        } else {
            child.terminate();
            child.child.wait().map_err(EngineError::from)
        };
        if status.is_err() {
            child.terminate();
        }
        if let Some(writer) = writer {
            writer
                .join()
                .map_err(|_| EngineError::new("native stdin writer panicked"))??;
        }
        result?;
        status
    });
    exit_code(result?)
}

fn native_stdin(mut stdin: impl std::io::Write, input: &[u8]) -> Result<(), EngineError> {
    for chunk in input.chunks(8192) {
        match stdin.write_all(chunk) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

type Chunk = Result<(Stream, Vec<u8>), EngineError>;

fn drain(mut pipe: impl Read, stream: Stream, sender: SyncSender<Chunk>) {
    let mut buffer = [0; 8192];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) => {
                if sender
                    .send(Ok((stream, buffer[..length].to_vec())))
                    .is_err()
                {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let _ = sender.send(Err(error.into()));
                break;
            }
        }
    }
}

fn exit_code(status: ExitStatus) -> Result<i32, EngineError> {
    if let Some(code) = status.code() {
        return Ok(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Ok(128 + signal);
        }
    }
    Err(EngineError::new("child terminated without an exit status"))
}

struct ManagedChild {
    child: Child,
    completed: bool,
    #[cfg(windows)]
    job: windows::Job,
}

pub(crate) struct OwnedProcess {
    child: ManagedChild,
    exit: Option<i32>,
    name: String,
}

impl OwnedProcess {
    pub(crate) fn start(config: &Value, context: &Context) -> Result<Self, EngineError> {
        context.check_cancelled()?;
        let text = |name| -> Result<&str, EngineError> {
            match config.property(name) {
                Some(Value::String(value)) => Ok(value),
                _ => Err(EngineError::new("invalid ProcessStartInfo field")),
            }
        };
        let path = resolve_executable(text("FileName")?, context)
            .map_err(|why| EngineError::new(why.reason))?;
        let mut command = command(&path, context);
        let cwd = text("WorkingDirectory")?;
        if !cwd.is_empty() {
            command.current_dir(crate::intrinsics::content::literal_path(cwd, context)?);
        } else {
            command.current_dir(std::env::current_dir()?);
        }
        let Some(Value::Array(arguments)) = config.property("ArgumentList") else {
            return Err(EngineError::new("invalid process argument list"));
        };
        for argument in arguments {
            let Value::String(argument) = argument else {
                return Err(EngineError::new("invalid process argument"));
            };
            command.arg(argument);
        }
        let no_window = config.property("CreateNoWindow") == Some(&Value::Bool(true));
        let child =
            ManagedChild::spawn_with_flags(&mut command, if no_window { 0x0800_0000 } else { 0 })?;
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| EngineError::new("process name is not Unicode"))?
            .into();
        Ok(Self {
            child,
            exit: None,
            name,
        })
    }

    pub(crate) fn member(&mut self, name: &str) -> Result<Value, EngineError> {
        match name.to_ascii_lowercase().as_str() {
            "id" => Ok(Value::Int32(self.child.child.id() as i32)),
            "processname" => Ok(Value::String(self.name.clone())),
            "hasexited" => {
                if self.exit.is_none() {
                    if let Some(status) = self.child.child.try_wait()? {
                        self.exit = Some(exit_code(status)?);
                    }
                }
                Ok(Value::Bool(self.exit.is_some()))
            }
            "exitcode" => self
                .exit
                .map(Value::Int32)
                .ok_or_else(|| EngineError::new("process has not exited; call WaitForExit first")),
            _ => Err(EngineError::new("unsupported process property")),
        }
    }

    pub(crate) fn wait(&mut self, context: &Context) -> Result<(), EngineError> {
        match self.child.wait(context) {
            Ok(status) => {
                self.exit = Some(exit_code(status)?);
                Ok(())
            }
            Err(error) => {
                self.child.terminate();
                let _ = self.child.child.wait();
                Err(error)
            }
        }
    }

    pub(crate) fn cancel(&mut self) -> Result<(), EngineError> {
        if self.child.completed {
            return Ok(());
        }
        self.child.terminate();
        let status = self.child.child.wait()?;
        self.exit = Some(exit_code(status)?);
        self.child.completed = true;
        Ok(())
    }
}

impl ManagedChild {
    fn spawn(command: &mut Command) -> Result<Self, EngineError> {
        Self::spawn_with_flags(command, 0)
    }

    fn spawn_with_flags(command: &mut Command, flags: u32) -> Result<Self, EngineError> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Assign the suspended process before any user code can spawn descendants.
            command.creation_flags(0x0000_0004 | flags); // CREATE_SUSPENDED
            let job_creation = PhaseTimer::start("process.job_create");
            let job = windows::Job::new()?;
            drop(job_creation);
            let creation = PhaseTimer::start("process.create");
            let mut child = command.spawn()?;
            drop(creation);
            let containment = PhaseTimer::start("process.contain_resume");
            if let Err(error) = job.attach_and_resume(&child) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
            drop(containment);
            Ok(Self {
                child,
                completed: false,
                job,
            })
        }
        #[cfg(not(windows))]
        {
            if flags != 0 {
                return Err(EngineError::new(
                    "Windows process creation flags are unsupported on this platform",
                ));
            }
            Ok(Self {
                child: command.spawn()?,
                completed: false,
            })
        }
    }

    fn terminate(&mut self) {
        #[cfg(windows)]
        self.job.terminate();
        let _ = self.child.kill();
    }

    fn wait(&mut self, context: &Context) -> Result<ExitStatus, EngineError> {
        self.wait_with(context, || Ok(()))
    }

    fn wait_with(
        &mut self,
        context: &Context,
        mut idle: impl FnMut() -> Result<(), EngineError>,
    ) -> Result<ExitStatus, EngineError> {
        let _wait = PhaseTimer::start("process.wait");
        #[cfg(windows)]
        windows::wait_for_exit(&self.child, context, &mut idle)?;
        loop {
            context.check_cancelled()?;
            if let Some(status) = self.child.try_wait()? {
                #[cfg(windows)]
                self.job.release()?;
                self.completed = true;
                return Ok(status);
            }
            #[cfg(not(windows))]
            {
                idle()?;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.completed {
            self.terminate();
            let _ = self.child.wait();
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle as EventHandle};
    use std::os::windows::process::ChildExt;
    use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    static CONSOLE_ACTIVE: AtomicBool = AtomicBool::new(false);
    static CONSOLE_REGISTRATION: Mutex<()> = Mutex::new(());
    static CONSOLE_EVENT: OnceLock<EventHandle> = OnceLock::new();

    #[repr(C)]
    #[derive(Default)]
    struct FileInformation {
        attributes: u32,
        creation: [u32; 2],
        access: [u32; 2],
        write: [u32; 2],
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    pub(super) fn same_file(left: &Path, right: &Path) -> bool {
        fn identity(path: &Path) -> Option<(u32, u32, u32)> {
            let file = std::fs::File::open(path).ok()?;
            let mut info = FileInformation::default();
            // SAFETY: handle and correctly sized output structure stay alive for this call.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return None;
            }
            Some((info.volume, info.index_high, info.index_low))
        }
        matches!((identity(left), identity(right)), (Some(left), Some(right)) if left == right)
    }

    pub(super) fn application_alias_target(path: &Path) -> Option<PathBuf> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(7)
            .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
            .open(path)
            .ok()?;
        let mut bytes = [0u8; 16 * 1024];
        let mut length = 0u32;
        // SAFETY: the handle and writable output buffer remain valid throughout the call.
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                0x0009_00a8, // FSCTL_GET_REPARSE_POINT
                std::ptr::null(),
                0,
                bytes.as_mut_ptr().cast(),
                bytes.len() as u32,
                &mut length,
                std::ptr::null_mut(),
            )
        } == 0
            || length < 12
            || u32::from_le_bytes(bytes[..4].try_into().ok()?) != 0x8000_001b
        {
            return None;
        }
        // AppExecLink's third UTF-16 string is the installed executable, not the
        // zero-byte alias (which canonicalize cannot open with ordinary semantics).
        let units: Vec<u16> = bytes[12..length as usize]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let target = units.split(|unit| *unit == 0).nth(2)?;
        let target = PathBuf::from(std::ffi::OsString::from_wide(target));
        target.is_absolute().then_some(target)
    }

    unsafe extern "system" fn control_handler(event: u32) -> i32 {
        if event == 0 || event == 1 {
            INTERRUPTED.store(true, Ordering::Relaxed);
            if let Some(event) = CONSOLE_EVENT.get() {
                // SAFETY: the OnceLock owns this event for the process lifetime.
                unsafe { SetEvent(event.as_raw_handle()) };
            }
            1
        } else {
            0
        }
    }

    pub(super) fn console_interrupted() -> bool {
        CONSOLE_ACTIVE.load(Ordering::Acquire) && INTERRUPTED.load(Ordering::Relaxed)
    }

    /// Bridges Ctrl+C/Break to cancellation checks; not a sandbox boundary.
    pub struct ConsoleCancellation {
        registered: bool,
        _registration: MutexGuard<'static, ()>,
    }

    impl ConsoleCancellation {
        pub fn install(_context: &Context) -> Result<Self, EngineError> {
            let registration = CONSOLE_REGISTRATION
                .try_lock()
                .map_err(|_| EngineError::new("console cancellation is already installed"))?;
            if CONSOLE_EVENT.get().is_none() {
                // SAFETY: unnamed manual-reset event; null optional security/name arguments.
                let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
                if handle.is_null() {
                    return Err(std::io::Error::last_os_error().into());
                }
                // SAFETY: CreateEventW returned a new, exclusively owned event handle.
                let event = unsafe { EventHandle::from_raw_handle(handle) };
                let _ = CONSOLE_EVENT.set(event);
            }
            // SAFETY: the event was initialized above and remains owned by the OnceLock.
            if unsafe { ResetEvent(CONSOLE_EVENT.get().unwrap().as_raw_handle()) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            INTERRUPTED.store(false, Ordering::Relaxed);
            // SAFETY: the callback only uses process-lifetime atomics and an owned event.
            let registered = unsafe { SetConsoleCtrlHandler(Some(control_handler), 1) } != 0;
            if !registered {
                let error = std::io::Error::last_os_error();
                // A service or redirected host may have no console to register with.
                if error.raw_os_error() != Some(6) {
                    return Err(error.into());
                }
            }
            CONSOLE_ACTIVE.store(registered, Ordering::Release);
            Ok(Self {
                registered,
                _registration: registration,
            })
        }
    }

    impl Drop for ConsoleCancellation {
        fn drop(&mut self) {
            if self.registered {
                // SAFETY: unregister the same permanent callback registered above.
                unsafe { SetConsoleCtrlHandler(Some(control_handler), 0) };
            }
            CONSOLE_ACTIVE.store(false, Ordering::Release);
        }
    }

    pub(super) fn wait_for_exit(
        child: &Child,
        context: &Context,
        mut idle: impl FnMut() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let mut handles = [child.as_raw_handle(), std::ptr::null_mut()];
        let count = if CONSOLE_ACTIVE.load(Ordering::Acquire) {
            handles[1] = CONSOLE_EVENT.get().unwrap().as_raw_handle();
            2
        } else {
            1
        };
        loop {
            context.check_cancelled()?;
            idle()?;
            // Retain bounded checks for callers using Context's public atomic token.
            // Process exit and console cancellation wake immediately, without a polling tax.
            // SAFETY: the child and process-lifetime event handles remain live for this call.
            match unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, 20) } {
                0 => return context.check_cancelled(),
                1 if count == 2 => {
                    return Err(EngineError::new("execution cancelled"));
                }
                258 => continue, // WAIT_TIMEOUT
                u32::MAX => return Err(std::io::Error::last_os_error().into()),
                _ => return Err(EngineError::new("unexpected process wait result")),
            }
        }
    }

    type Handle = *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        process_time: i64,
        job_time: i64,
        flags: u32,
        minimum_working_set: usize,
        maximum_working_set: usize,
        active_processes: u32,
        affinity: usize,
        priority: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: Handle, information: *mut FileInformation) -> i32;
        fn DeviceIoControl(
            device: Handle,
            code: u32,
            input: *const c_void,
            input_size: u32,
            output: *mut c_void,
            output_size: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        fn CreateEventW(
            attributes: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> Handle;
        fn SetEvent(event: Handle) -> i32;
        fn ResetEvent(event: Handle) -> i32;
        fn WaitForMultipleObjects(
            count: u32,
            handles: *const Handle,
            wait_all: i32,
            millis: u32,
        ) -> u32;
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, size: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn ResumeThread(thread: Handle) -> u32;
    }

    pub(super) struct Job(std::os::windows::io::OwnedHandle);

    impl Job {
        pub(super) fn new() -> Result<Self, EngineError> {
            // SAFETY: null optional security/name pointers; no borrowed data outlives this call.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }

            // SAFETY: CreateJobObjectW returned a new, exclusively owned handle.
            let job = Self(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) });
            let mut limits = ExtendedLimits::default();
            limits.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                                         // SAFETY: the C layout and byte count match JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
            if unsafe {
                SetInformationJobObject(
                    handle,
                    9,
                    &limits as *const _ as *const c_void,
                    std::mem::size_of::<ExtendedLimits>() as u32,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(job)
        }

        pub(super) fn attach_and_resume(&self, child: &Child) -> Result<(), EngineError> {
            // SAFETY: both handles remain alive throughout this call.
            if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) }
                == 0
            {
                return Err(EngineError::new(format!(
                    "cannot contain child in Windows job: {}",
                    std::io::Error::last_os_error()
                )));
            }
            // SAFETY: the live child owns this initial thread; it is still suspended
            // and has been assigned to the private job before any source can execute.
            if unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } == u32::MAX {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        }

        pub(super) fn terminate(&self) {
            // SAFETY: the job handle is alive; termination is idempotent.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 130) };
        }

        pub(super) fn release(&self) -> Result<(), EngineError> {
            let limits = ExtendedLimits::default();
            // A successful shell invocation may intentionally leave background children.
            // Keep kill-on-close only while this invocation is active, not after normal exit.
            // SAFETY: the C layout and byte count match the information class.
            if unsafe {
                SetInformationJobObject(
                    self.0.as_raw_handle(),
                    9,
                    &limits as *const _ as *const c_void,
                    std::mem::size_of::<ExtendedLimits>() as u32,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn console_cancellation_is_immediate_scoped_and_resettable() {
            const HELPER: &str = "NATIVE_PWSH_CONSOLE_TEST_HELPER";
            if std::env::var_os(HELPER).is_none() {
                let result = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "process::windows::tests::console_cancellation_is_immediate_scoped_and_resettable",
                        "--nocapture",
                    ])
                    .env(HELPER, "1")
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stdout)
                );
                return;
            }
            let context = Context::current().unwrap();
            let console = ConsoleCancellation::install(&context).unwrap();
            assert!(ConsoleCancellation::install(&context).is_err());
            assert!(context.check_cancelled().is_ok());
            // Invoke only this process's callback, never broadcast a shared console event.
            unsafe {
                assert_eq!(control_handler(2), 0);
                assert_eq!(control_handler(0), 1);
            }
            // A redirected test host may not have a console handler registration.
            if console.registered {
                assert!(context.check_cancelled().is_err());
            }
            let event = [CONSOLE_EVENT.get().unwrap().as_raw_handle()];
            // SAFETY: this test borrows a process-lifetime event handle.
            assert_eq!(
                unsafe { WaitForMultipleObjects(1, event.as_ptr(), 0, 0) },
                0
            );
            drop(console);
            assert!(context.check_cancelled().is_ok());

            let _console = ConsoleCancellation::install(&context).unwrap();
            assert!(context.check_cancelled().is_ok());
            // SAFETY: reinstall reset the same process-lifetime event.
            assert_eq!(
                unsafe { WaitForMultipleObjects(1, event.as_ptr(), 0, 0) },
                258
            );
        }
    }
}

#[cfg(windows)]
pub use windows::ConsoleCancellation;

#[cfg(windows)]
pub(crate) fn console_interrupted() -> bool {
    windows::console_interrupted()
}
#[cfg(windows)]
mod console_mode {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleMode(handle: *mut std::ffi::c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut std::ffi::c_void, mode: u32) -> i32;
    }

    pub(super) struct ConsoleModeGuard {
        handles: Option<[(std::fs::File, u32); 2]>,
    }

    impl ConsoleModeGuard {
        pub(super) fn capture() -> Result<Self, EngineError> {
            let capture = |name| -> Result<_, EngineError> {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(name)?;
                let mut mode = 0;
                // SAFETY: the owned file handle names this process's console.
                if unsafe { GetConsoleMode(file.as_raw_handle(), &mut mode) } == 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                Ok((file, mode))
            };
            Ok(Self {
                handles: Some([capture("CONIN$")?, capture("CONOUT$")?]),
            })
        }

        pub(super) fn restore(mut self) -> Result<(), EngineError> {
            let mut failure = None;
            for (file, mode) in self.handles.take().unwrap() {
                // SAFETY: each owned console handle remains live through restoration.
                if unsafe { SetConsoleMode(file.as_raw_handle(), mode) } == 0 {
                    failure = Some(std::io::Error::last_os_error());
                }
            }
            failure.map_or(Ok(()), |error| Err(error.into()))
        }
    }

    impl Drop for ConsoleModeGuard {
        fn drop(&mut self) {
            if let Some(handles) = self.handles.take() {
                for (file, mode) in handles {
                    // SAFETY: restore only the live console handle captured by this guard.
                    if unsafe { SetConsoleMode(file.as_raw_handle(), mode) } == 0 {
                        eprintln!(
                            "native console restoration failed: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                }
            }
        }
    }
}
