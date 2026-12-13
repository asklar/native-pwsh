// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(not(windows))]
use native_pwsh::Context;
use native_pwsh::EngineError;

#[cfg(not(windows))]
#[path = "../repl/src/editor.rs"]
mod editor;
#[cfg(not(windows))]
use super::StandardOutput;

#[cfg(not(windows))]
pub(super) fn run(no_logo: bool) -> Result<i32, EngineError> {
    editor::run(Context::current()?, no_logo)
}

#[cfg(windows)]
#[cold]
#[inline(never)]
pub(super) fn run(no_logo: bool) -> Result<i32, EngineError> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(path: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }
    let path = std::env::current_exe()?.with_file_name("native_pwsh_repl.dll");
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // Load only the adjacent component and its system dependencies, never PATH/cwd.
    const SEARCH_DLL_LOAD_DIRECTORY: u32 = 0x100;
    const SEARCH_SYSTEM32: u32 = 0x800;
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            SEARCH_DLL_LOAD_DIRECTORY | SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(EngineError::new(format!(
            "cannot load interactive component {}: {}; keep native-pwsh.exe and native_pwsh_repl.dll together",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    // Keep this module loaded until process exit: editor/TLS callbacks live in it.
    let entry = unsafe { GetProcAddress(module, c"native_pwsh_repl_v1".as_ptr().cast()) };
    if entry.is_null() {
        return Err(EngineError::new(format!(
            "interactive component has no compatible v1 entrypoint: {}",
            std::io::Error::last_os_error()
        )));
    }
    // The exported v1 interface exchanges only a C integer and an exit status.
    let run: unsafe extern "C" fn(i32) -> i32 = unsafe { std::mem::transmute(entry) };
    Ok(unsafe { run(i32::from(no_logo)) })
}
