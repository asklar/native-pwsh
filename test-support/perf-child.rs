// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::c_void;
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::process::{Command, Stdio};
use std::time::Instant;

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}
impl FileTime {
    fn ticks(&self) -> u64 {
        (u64::from(self.high) << 32) | u64::from(self.low)
    }
}
#[repr(C)]
#[derive(Default)]
struct MemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set: usize,
    working_set: usize,
    quota_peak_paged: usize,
    quota_paged: usize,
    quota_peak_nonpaged: usize,
    quota_nonpaged: usize,
    pagefile: usize,
    peak_pagefile: usize,
}
#[repr(C)]
#[derive(Default)]
struct JobLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    minimum_working_set: usize,
    maximum_working_set: usize,
    active_processes: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}
#[repr(C)]
#[derive(Default)]
struct ExtendedJobLimits {
    basic: JobLimits,
    io_counters: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}
#[link(name = "kernel32")]
extern "system" {
    fn GetProcessTimes(
        process: *mut c_void,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn QueryProcessCycleTime(process: *mut c_void, cycles: *mut u64) -> i32;
    fn GetStdHandle(kind: u32) -> *mut c_void;
    fn SetStdHandle(kind: u32, handle: *mut c_void) -> i32;
    fn FreeConsole() -> i32;
    fn AllocConsole() -> i32;
    fn SetConsoleCP(code: u32) -> i32;
    fn SetConsoleOutputCP(code: u32) -> i32;
    fn GetConsoleOutputCP() -> u32;
    fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(
        job: *mut c_void,
        class: u32,
        data: *const c_void,
        bytes: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}
#[link(name = "psapi")]
extern "system" {
    fn GetProcessMemoryInfo(process: *mut c_void, counters: *mut MemoryCounters, cb: u32) -> i32;
}
fn require_api(success: i32, name: &str) {
    assert_ne!(success, 0, "{name}: {}", std::io::Error::last_os_error());
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
struct OwnedJob(*mut c_void);
impl Drop for OwnedJob {
    fn drop(&mut self) {
        unsafe {
            require_api(CloseHandle(self.0), "CloseHandle owned job");
        }
    }
}
fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let mode = arguments.next().expect("console or metrics mode required");
    let executable = arguments
        .next()
        .expect("explicit child executable required");
    if mode == "console" {
        // Detach before setting a code page: never change another process's console.
        unsafe {
            let kinds = [-10_i32 as u32, -11_i32 as u32, -12_i32 as u32];
            let handles = kinds.map(|kind| GetStdHandle(kind));
            FreeConsole();
            require_api(AllocConsole(), "AllocConsole");
            require_api(SetConsoleCP(65001), "SetConsoleCP");
            require_api(SetConsoleOutputCP(65001), "SetConsoleOutputCP");
            assert_eq!(GetConsoleOutputCP(), 65001);
            for (kind, handle) in kinds.into_iter().zip(handles) {
                require_api(SetStdHandle(kind, handle), "SetStdHandle");
            }
        }
        let status = Command::new(executable)
            .args(arguments)
            .status()
            .expect("launch in exclusively owned console");
        std::process::exit(status.code().expect("Windows exit status"));
    }
    assert_eq!(mode, "metrics", "unknown diagnostic mode");
    unsafe {
        assert_eq!(GetConsoleOutputCP(), 65001, "owned UTF-8 console required");
    }
    // Killing a timed-out wrapper must also terminate only the child it owns.
    let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    assert!(
        !handle.is_null(),
        "CreateJobObjectW: {}",
        std::io::Error::last_os_error()
    );
    let job = OwnedJob(handle);
    let limits = ExtendedJobLimits {
        basic: JobLimits {
            flags: 0x2000,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        require_api(
            SetInformationJobObject(
                job.0,
                9,
                &limits as *const _ as *const c_void,
                std::mem::size_of::<ExtendedJobLimits>() as u32,
            ),
            "SetInformationJobObject kill-on-close",
        );
    }
    let started = Instant::now();
    let mut child = Command::new(executable)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch owned native-only child");
    let spawn_ns = started.elapsed().as_nanos();
    unsafe {
        if AssignProcessToJobObject(job.0, child.as_raw_handle()) == 0 {
            let error = std::io::Error::last_os_error();
            child.kill().expect("stop unassigned owned child");
            child.wait().expect("reap unassigned owned child");
            panic!("AssignProcessToJobObject: {error}");
        }
    }
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let output = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).expect("read owned stdout");
        bytes
    });
    let error = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).expect("read owned stderr");
        bytes
    });
    let status = child.wait().expect("wait owned child");
    let stdout = output.join().expect("stdout reader");
    let stderr = error.join().expect("stderr reader");
    let wall_ns = started.elapsed().as_nanos();
    let (mut creation, mut exit, mut kernel, mut user) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    let mut cycles = 0;
    let mut memory = MemoryCounters {
        cb: std::mem::size_of::<MemoryCounters>() as u32,
        ..Default::default()
    };
    // The retained handle refers only to the child created above, not a PID lookup.
    unsafe {
        require_api(
            GetProcessTimes(
                child.as_raw_handle(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            ),
            "GetProcessTimes",
        );
        require_api(
            QueryProcessCycleTime(child.as_raw_handle(), &mut cycles),
            "QueryProcessCycleTime",
        );
        require_api(
            GetProcessMemoryInfo(child.as_raw_handle(), &mut memory, memory.cb),
            "GetProcessMemoryInfo",
        );
    }
    println!(
        "{{\"status\":{},\"wallNs\":{wall_ns},\"spawnNs\":{spawn_ns},\
        \"creation100ns\":\"{}\",\"exit100ns\":\"{}\",\"kernel100ns\":{},\"user100ns\":{},\
        \"cycles\":\"{cycles}\",\"pageFaults\":{},\"peakWorkingSetBytes\":{},\
        \"workingSetBytes\":{},\"peakPagefileBytes\":{},\"stdoutHex\":\"{}\",\"stderrHex\":\"{}\"}}",
        status.code().expect("Windows exit status"),
        creation.ticks(),
        exit.ticks(),
        kernel.ticks(),
        user.ticks(),
        memory.page_fault_count,
        memory.peak_working_set,
        memory.working_set,
        memory.peak_pagefile,
        hex(&stdout),
        hex(&stderr)
    );
}
