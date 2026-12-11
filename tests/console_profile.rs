// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(windows)]

use native_pwsh::{process::resolve_fallback, Context};
use std::ffi::{c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HELPER: &str = "private_console_profile_helper";
const MARKER: &str = "__native_pwsh_private_console_root=";
const TIMEOUT_MS: u32 = 120_000;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..100 {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "native-pwsh-console-{}-{nonce}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            assert!(root.is_absolute());
            match std::fs::create_dir(&root) {
                Ok(()) => return Self(root),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create private console fixture: {error}"),
            }
        }
        panic!("cannot allocate an exclusively owned private console fixture");
    }

    fn file(&self, name: &str) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.0.join(name))
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for _ in 0..100 {
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        if std::thread::panicking() {
            eprintln!(
                "failed to remove owned console fixture {}",
                self.0.display()
            );
        } else {
            panic!(
                "failed to remove owned console fixture {}",
                self.0.display()
            );
        }
    }
}

#[test]
fn redirected_stdout_uses_the_actual_private_console_buffer_width() {
    let fixture = Fixture::new();
    let helper = PrivateChild::start(&fixture);
    let status = helper.wait();
    // Drop kills and reaps the private job on every path, before the fixture is removed.
    drop(helper);
    let stdout = std::fs::read_to_string(fixture.0.join("helper.stdout")).unwrap();
    let stderr = std::fs::read_to_string(fixture.0.join("helper.stderr")).unwrap();
    assert_eq!(
        status, 0,
        "private console helper failed; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["widths"], serde_json::json!([80, 240]));
    assert_eq!(report["private_console"], true);
    assert_eq!(report["stdout_redirected"], true);
    assert_eq!(report["matched_runs"], 2);
    eprintln!(
        "Private hidden-console qualification: widths 80/240, pwsh {} at {}",
        report["pwsh_version"], report["pwsh_executable"]
    );
}

#[test]
#[ignore = "launched only by the isolated hidden-console test"]
fn private_console_profile_helper() {
    let arguments: Vec<_> = std::env::args_os().collect();
    let owner = arguments
        .windows(2)
        .find_map(|pair| {
            (pair[0] == "--skip")
                .then(|| pair[1].to_str()?.strip_prefix(MARKER).map(PathBuf::from))
                .flatten()
        })
        .expect("private launcher marker is required; do not run this helper directly");
    assert!(owner.is_absolute() && owner.is_dir());
    let console = Console::open_private();
    assert_eq!(console_processes(), vec![std::process::id()]);
    assert_hidden();
    let mut mode = 0u32;
    // SAFETY: query only this helper's redirected stdout handle.
    assert_eq!(
        unsafe { GetConsoleMode(GetStdHandle(-11i32 as u32), &mut mode) },
        0
    );

    let context = Context::current().unwrap();
    let pinned = std::env::var_os("NATIVE_PWSH_TEST_PWSH").map(PathBuf::from);
    let pwsh = resolve_fallback(&context, pinned.as_deref()).unwrap();
    let version_fixture = Listing::new(&owner, 0);
    let version = command(&pwsh, &version_fixture)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$PSVersionTable.PSVersion.ToString()",
        ])
        .output()
        .unwrap();
    assert!(
        version.status.success() && version.stderr.is_empty(),
        "{version:?}"
    );
    let version = String::from_utf8(version.stdout).unwrap().trim().to_owned();
    assert_eq!(
        version,
        std::env::var("NATIVE_PWSH_TEST_VERSION").unwrap_or_else(|_| "7.7.1".into()),
        "pin the actual reference version explicitly if this host uses another build"
    );

    let native = PathBuf::from(env!("CARGO_BIN_EXE_native-pwsh"));
    let mut profiles = Vec::new();
    for (index, width) in [80i16, 240].into_iter().enumerate() {
        console.set_width(width);
        let explanation_fixture = Listing::new(&owner, index * 3 + 1);
        let explained = command(&native, &explanation_fixture)
            .args([
                "--mode",
                "native-only",
                "--explain",
                "-nop",
                "-noni",
                "-Command",
                "Get-ChildItem",
            ])
            .output()
            .unwrap();
        assert!(
            explained.status.success() && explained.stderr.is_empty(),
            "width {width}: {explained:?}"
        );
        let metadata: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
        assert_eq!(metadata["mode"], "native", "width {width}: {metadata}");
        assert_eq!(metadata["execution"], false);
        assert_eq!(metadata["rendering"]["width"], width, "{metadata}");
        assert_eq!(metadata["rendering"]["supported"], true, "{metadata}");
        assert_eq!(
            PathBuf::from(metadata["executable"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            native.canonicalize().unwrap()
        );
        assert_eq!(
            PathBuf::from(metadata["cwd"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            explanation_fixture.root.canonicalize().unwrap()
        );

        let native_fixture = Listing::new(&owner, index * 3 + 2);
        let actual = command(&native, &native_fixture)
            .args([
                "--mode",
                "native-only",
                "-nop",
                "-noni",
                "-Command",
                "Get-ChildItem",
            ])
            .output()
            .unwrap();
        let oracle_fixture = native_fixture.recreate();
        let expected = command(&pwsh, &oracle_fixture)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-ChildItem",
            ])
            .output()
            .unwrap();
        compare_listing(width, &actual, &expected);
        profiles.push(metadata["rendering"].clone());
    }
    // No resize/visibility API is used anywhere outside this independently owned console.
    std::fs::write(
        owner.join("report.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "private_console": true,
            "stdout_redirected": true,
            "widths": [80, 240],
            "profiles": profiles,
            "matched_runs": 2,
            "pwsh_executable": pwsh,
            "pwsh_version": version,
        }))
        .unwrap(),
    )
    .unwrap();
}

struct Listing {
    root: PathBuf,
}

impl Listing {
    fn new(owner: &Path, sequence: usize) -> Self {
        Self::create(owner.join(format!("case-{sequence:04}")))
    }

    fn recreate(self) -> Self {
        // A fresh directory instance at the same exclusively owned absolute slot
        // makes even wrapped Directory headers directly comparable, without normalization.
        std::fs::remove_dir_all(&self.root).unwrap();
        Self::create(self.root)
    }

    fn create(root: PathBuf) -> Self {
        std::fs::create_dir(&root).unwrap();
        let directory = root.join("subdir");
        std::fs::create_dir(&directory).unwrap();
        let alpha = root.join("alpha.txt");
        let long = root.join(format!("{}.txt", "long-name-".repeat(18)));
        std::fs::write(&alpha, b"alpha").unwrap();
        std::fs::write(&long, b"long").unwrap();
        let modified = UNIX_EPOCH + Duration::from_secs(1_704_164_645);
        for path in [&directory, &alpha, &long] {
            OpenOptions::new()
                .read(true)
                .access_mode(0x100) // FILE_WRITE_ATTRIBUTES
                .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS for the directory
                .open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
        Self { root }
    }
}

fn command(executable: &Path, fixture: &Listing) -> Command {
    let mut command = Command::new(executable);
    command.current_dir(&fixture.root).stdin(Stdio::null());
    command
}

fn compare_listing(width: i16, actual: &Output, expected: &Output) {
    assert!(
        expected.status.success(),
        "width {width}: reference failed: {expected:?}"
    );
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "width {width}: {actual:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "width {width}");
    assert!(actual.stderr.is_empty(), "width {width}");
    assert_eq!(
        actual.stdout, expected.stdout,
        "width {width}: actual vs real pinned pwsh"
    );
}

fn console_processes() -> Vec<u32> {
    let mut processes = [0u32; 128];
    // SAFETY: the initialized writable buffer holds the advertised number of process ids.
    let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
    assert!(
        count > 0 && count <= processes.len() as u32,
        "GetConsoleProcessList: {}",
        std::io::Error::last_os_error()
    );
    processes[..count as usize].to_vec()
}

fn assert_hidden() {
    // SAFETY: these APIs only query this process's console window.
    let window = unsafe { GetConsoleWindow() };
    assert!(!window.is_null(), "private console has no queryable window");
    assert_eq!(
        unsafe { IsWindowVisible(window) },
        0,
        "private console must remain hidden"
    );
}

struct Console(Handle);

impl Console {
    fn open_private() -> Self {
        assert_eq!(console_processes(), vec![std::process::id()]);
        assert_hidden();
        let name = wide(OsStr::new("CONOUT$"));
        // SAFETY: NUL-terminated device name, null optional pointers, owned returned handle.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                0xc000_0000,
                3,
                std::ptr::null(),
                3,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            handle as isize,
            -1,
            "open private CONOUT$: {}",
            std::io::Error::last_os_error()
        );
        Self(Handle(handle))
    }

    fn info(&self) -> ScreenBuffer {
        let mut info = ScreenBuffer::default();
        // SAFETY: valid owned console handle and correctly sized writable C structure.
        assert_ne!(
            unsafe { GetConsoleScreenBufferInfo(self.0 .0, &mut info) },
            0,
            "GetConsoleScreenBufferInfo: {}",
            std::io::Error::last_os_error()
        );
        info
    }

    fn set_width(&self, width: i16) {
        // Refuse to change anything if another process is attached. This is checked
        // again before every resize, not just when the isolated helper starts.
        assert_eq!(console_processes(), vec![std::process::id()]);
        assert_hidden();
        let info = self.info();
        let rectangle = Rectangle {
            left: 0,
            top: 0,
            right: (info.window.right - info.window.left).min(width - 1),
            bottom: (info.window.bottom - info.window.top).min(24),
        };
        // Shrink the private window first so an 80-column buffer is always legal.
        // At width 240 the window stays <=80, also catching window-vs-buffer confusion.
        // SAFETY: ownership/privacy proved above; rectangle is within this private buffer.
        assert_ne!(
            unsafe { SetConsoleWindowInfo(self.0 .0, 1, &rectangle) },
            0,
            "SetConsoleWindowInfo: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: new buffer encloses that window; no user/shared console can reach this call.
        assert_ne!(
            unsafe {
                SetConsoleScreenBufferSize(
                    self.0 .0,
                    Coord {
                        x: width,
                        y: info.size.y,
                    },
                )
            },
            0,
            "SetConsoleScreenBufferSize: {}",
            std::io::Error::last_os_error()
        );
        let updated = self.info();
        assert_eq!(updated.size.x, width);
        assert!(updated.window.right - updated.window.left < 80);
        assert_hidden();
    }
}

type RawHandle = *mut c_void;

struct Handle(RawHandle);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: every instance owns a valid non-null handle closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

struct PrivateChild {
    process: Handle,
    _thread: Handle,
    job: Handle,
}

impl PrivateChild {
    fn start(fixture: &Fixture) -> Self {
        let stdin = fixture.file("helper.stdin");
        let stdout = fixture.file("helper.stdout");
        let stderr = fixture.file("helper.stderr");
        let mut handles = [
            stdin.as_raw_handle(),
            stdout.as_raw_handle(),
            stderr.as_raw_handle(),
        ];
        for handle in handles {
            // SAFETY: change inheritance only on these newly owned fixture-file handles.
            assert_ne!(unsafe { SetHandleInformation(handle, 1, 1) }, 0);
        }
        let mut attributes = Attributes::new(&mut handles);
        let mut startup = StartupInfoEx {
            startup: StartupInfo {
                size: std::mem::size_of::<StartupInfoEx>() as u32,
                flags: 0x101, // STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW
                show: 0,      // SW_HIDE
                stdin: handles[0],
                stdout: handles[1],
                stderr: handles[2],
                ..StartupInfo::default()
            },
            attributes: attributes.pointer(),
        };
        let executable = std::env::current_exe().unwrap();
        let application = wide(executable.as_os_str());
        let marker = format!("{MARKER}{}", fixture.0.to_str().unwrap());
        let args = [
            executable.into_os_string(),
            "--ignored".into(),
            "--exact".into(),
            HELPER.into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
            "--skip".into(),
            marker.into(),
        ];
        let mut line = args
            .iter()
            .map(|arg| quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let cwd = wide(fixture.0.as_os_str());
        // SAFETY: null optional security/name pointers; creates an owned unnamed job.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        assert!(
            !job.is_null(),
            "CreateJobObjectW: {}",
            std::io::Error::last_os_error()
        );
        let job = Handle(job);
        let mut limits = ExtendedLimits::default();
        limits.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                                     // SAFETY: C layout and byte count match JobObjectExtendedLimitInformation.
        assert_ne!(
            unsafe {
                SetInformationJobObject(
                    job.0,
                    9,
                    (&limits as *const ExtendedLimits).cast(),
                    std::mem::size_of::<ExtendedLimits>() as u32,
                )
            },
            0,
            "SetInformationJobObject: {}",
            std::io::Error::last_os_error()
        );
        let mut process = ProcessInfo::default();
        // SAFETY: all pointers/attribute buffers stay valid through CreateProcessW.
        // The helper inherits only the three owned file handles, not the caller's console handles.
        assert_ne!(
            unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                    0x0008_0014, // EXTENDED_STARTUPINFO_PRESENT | CREATE_NEW_CONSOLE | CREATE_SUSPENDED
                    std::ptr::null(),
                    cwd.as_ptr(),
                    &mut startup,
                    &mut process,
                )
            },
            0,
            "CreateProcessW(hidden private console): {}",
            std::io::Error::last_os_error()
        );
        let child = Self {
            process: Handle(process.process),
            _thread: Handle(process.thread),
            job,
        };
        // SAFETY: helper is still suspended: no descendants can escape assignment.
        assert_ne!(
            unsafe { AssignProcessToJobObject(child.job.0, child.process.0) },
            0,
            "AssignProcessToJobObject: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: PROCESS_INFORMATION gives the owned primary thread handle.
        assert_ne!(
            unsafe { ResumeThread(child._thread.0) },
            u32::MAX,
            "ResumeThread: {}",
            std::io::Error::last_os_error()
        );
        child
    }

    fn wait(&self) -> u32 {
        // SAFETY: valid process handle; wait is bounded even if a regression hangs the helper.
        assert_eq!(
            unsafe { WaitForSingleObject(self.process.0, TIMEOUT_MS) },
            0,
            "private console helper timed out or wait failed: {}",
            std::io::Error::last_os_error()
        );
        let mut code = 0;
        // SAFETY: process is signaled and output code points to writable storage.
        assert_ne!(unsafe { GetExitCodeProcess(self.process.0, &mut code) }, 0);
        code
    }
}

impl Drop for PrivateChild {
    fn drop(&mut self) {
        // SAFETY: only the exclusively owned job/process are targeted, including on panic.
        unsafe {
            TerminateJobObject(self.job.0, 1);
            TerminateProcess(self.process.0, 1);
            WaitForSingleObject(self.process.0, 5000);
        }
    }
}

struct Attributes {
    storage: Vec<usize>,
    initialized: bool,
}

impl Attributes {
    fn new(handles: &mut [RawHandle; 3]) -> Self {
        let mut bytes = 0;
        // SAFETY: documented initial sizing call; no attribute list exists yet.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut bytes) };
        assert!(
            bytes > 0,
            "InitializeProcThreadAttributeList sizing: {}",
            std::io::Error::last_os_error()
        );
        let mut result = Self {
            storage: vec![0; bytes.div_ceil(std::mem::size_of::<usize>())],
            initialized: false,
        };
        // SAFETY: word-aligned storage covers the exact requested byte count.
        assert_ne!(
            unsafe { InitializeProcThreadAttributeList(result.pointer(), 1, 0, &mut bytes) },
            0
        );
        result.initialized = true;
        // SAFETY: list initialized above; the handle array outlives CreateProcessW.
        assert_ne!(
            unsafe {
                UpdateProcThreadAttribute(
                    result.pointer(),
                    0,
                    0x0002_0002,
                    handles.as_mut_ptr().cast(),
                    std::mem::size_of_val(handles),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
            "UpdateProcThreadAttribute(handle list): {}",
            std::io::Error::last_os_error()
        );
        result
    }

    fn pointer(&mut self) -> RawHandle {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: list was initialized in this owned aligned allocation.
            unsafe { DeleteProcThreadAttributeList(self.pointer()) };
        }
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn quote(value: &OsStr) -> String {
    let value = value.to_str().unwrap();
    let mut result = String::from("\"");
    let mut slashes = 0;
    for character in value.chars() {
        match character {
            '\\' => slashes += 1,
            '"' => {
                result.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                result.push('"');
                slashes = 0;
            }
            _ => {
                result.extend(std::iter::repeat_n('\\', slashes));
                result.push(character);
                slashes = 0;
            }
        }
    }
    result.extend(std::iter::repeat_n('\\', slashes * 2));
    result.push('"');
    result
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Coord {
    x: i16,
    y: i16,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rectangle {
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
}
#[repr(C)]
#[derive(Default)]
struct ScreenBuffer {
    size: Coord,
    cursor: Coord,
    attributes: u16,
    window: Rectangle,
    maximum: Coord,
}
#[repr(C)]
#[derive(Default)]
struct StartupInfo {
    size: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_chars: u32,
    y_chars: u32,
    fill: u32,
    flags: u32,
    show: u16,
    reserved_bytes: u16,
    reserved_pointer: *mut u8,
    stdin: RawHandle,
    stdout: RawHandle,
    stderr: RawHandle,
}
#[repr(C)]
struct StartupInfoEx {
    startup: StartupInfo,
    attributes: RawHandle,
}
#[repr(C)]
#[derive(Default)]
struct ProcessInfo {
    process: RawHandle,
    thread: RawHandle,
    pid: u32,
    tid: u32,
}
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
    fn CreateProcessW(
        application: *const u16,
        command: *mut u16,
        process_attributes: *const c_void,
        thread_attributes: *const c_void,
        inherit: i32,
        flags: u32,
        environment: *const c_void,
        cwd: *const u16,
        startup: *mut StartupInfoEx,
        process: *mut ProcessInfo,
    ) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const c_void,
        creation: u32,
        flags: u32,
        template: RawHandle,
    ) -> RawHandle;
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> RawHandle;
    fn SetInformationJobObject(
        job: RawHandle,
        class: i32,
        information: *const c_void,
        bytes: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
    fn TerminateJobObject(job: RawHandle, code: u32) -> i32;
    fn TerminateProcess(process: RawHandle, code: u32) -> i32;
    fn ResumeThread(thread: RawHandle) -> u32;
    fn GetExitCodeProcess(process: RawHandle, code: *mut u32) -> i32;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    fn CloseHandle(handle: RawHandle) -> i32;
    fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    fn InitializeProcThreadAttributeList(
        list: RawHandle,
        count: u32,
        flags: u32,
        bytes: *mut usize,
    ) -> i32;
    fn UpdateProcThreadAttribute(
        list: RawHandle,
        flags: u32,
        attribute: usize,
        value: RawHandle,
        bytes: usize,
        previous: RawHandle,
        returned_bytes: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(list: RawHandle);
    fn GetConsoleProcessList(processes: *mut u32, count: u32) -> u32;
    fn GetConsoleWindow() -> RawHandle;
    fn GetStdHandle(kind: u32) -> RawHandle;
    fn GetConsoleMode(handle: RawHandle, mode: *mut u32) -> i32;
    fn GetConsoleScreenBufferInfo(handle: RawHandle, info: *mut ScreenBuffer) -> i32;
    fn SetConsoleScreenBufferSize(handle: RawHandle, size: Coord) -> i32;
    fn SetConsoleWindowInfo(handle: RawHandle, absolute: i32, rectangle: *const Rectangle) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn IsWindowVisible(window: RawHandle) -> i32;
}
