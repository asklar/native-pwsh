// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{Context, Unsupported};
#[cfg(windows)]
use std::path::Path;

pub(super) fn check(context: &Context) -> Result<(), Unsupported> {
    #[cfg(windows)]
    {
        windows_policy(context)
    }
    #[cfg(not(windows))]
    {
        let _ = context;
        Ok(())
    }
}

#[cfg(any(windows, test))]
fn permitted(policy: &str) -> bool {
    ["Bypass", "Unrestricted", "RemoteSigned"]
        .iter()
        .any(|supported| policy.eq_ignore_ascii_case(supported))
}

#[cfg(windows)]
fn windows_policy(context: &Context) -> Result<(), Unsupported> {
    use std::ffi::c_void;
    type OpenKey =
        unsafe extern "system" fn(*mut c_void, *const u16, u32, u32, *mut *mut c_void) -> i32;
    type CloseKey = unsafe extern "system" fn(*mut c_void) -> i32;
    type Folder = unsafe extern "system" fn(*mut c_void, i32, *mut c_void, u32, *mut u16) -> i32;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }
    struct Library(*mut c_void);
    impl Library {
        fn load(name: &str) -> Result<Self, Unsupported> {
            let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
            // SAFETY: the terminated name remains live; search System32 only.
            let module = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), 0x800) };
            if module.is_null() {
                Err(Unsupported::new(format!(
                    "script policy library: {}",
                    std::io::Error::last_os_error()
                )))
            } else {
                Ok(Self(module))
            }
        }
        fn symbol(&self, name: &[u8]) -> Result<*mut c_void, Unsupported> {
            // SAFETY: these callers supply static NUL-terminated export names.
            let address = unsafe { GetProcAddress(self.0, name.as_ptr().cast()) };
            if address.is_null() {
                Err(Unsupported::new("script policy system API unavailable"))
            } else {
                Ok(address)
            }
        }
    }
    impl Drop for Library {
        fn drop(&mut self) {
            // SAFETY: this object owns the LoadLibrary reference.
            unsafe { FreeLibrary(self.0) };
        }
    }
    let registry = Library::load("advapi32.dll")?;
    let shell = Library::load("shell32.dll")?;
    // SAFETY: fixed Windows SDK signatures match these named system exports;
    // both modules outlive all uses of the returned pointers.
    let open_key: OpenKey = unsafe { std::mem::transmute(registry.symbol(b"RegOpenKeyExW\0")?) };
    let close_key: CloseKey = unsafe { std::mem::transmute(registry.symbol(b"RegCloseKey\0")?) };
    let folder: Folder = unsafe { std::mem::transmute(shell.symbol(b"SHGetFolderPathW\0")?) };
    for hive in [0x80000002u32, 0x80000001] {
        for name in [
            r"Software\Policies\Microsoft\PowerShellCore",
            r"Software\Policies\Microsoft\Windows\PowerShell",
        ] {
            let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
            let mut handle = std::ptr::null_mut();
            // SAFETY: predefined registry hive and writable handle are valid;
            // query-only access, and any returned key is closed immediately.
            let status = unsafe {
                open_key(
                    hive as i32 as isize as *mut c_void,
                    name.as_ptr(),
                    0,
                    0x20019,
                    &mut handle,
                )
            };
            if status == 0 {
                unsafe { close_key(handle) };
                return Err(Unsupported::new(
                    "configured PowerShell group policy requires fallback for script files",
                ));
            }
            if status != 2 {
                return Err(Unsupported::new(format!(
                    "cannot inspect PowerShell group policy: registry status {status}"
                )));
            }
        }
    }
    let mut documents = [0u16; 260];
    // SAFETY: the Windows known-folder API receives its required MAX_PATH buffer.
    let status = unsafe {
        folder(
            std::ptr::null_mut(),
            5,
            std::ptr::null_mut(),
            0,
            documents.as_mut_ptr(),
        )
    };
    if status < 0 {
        return Err(Unsupported::new(
            "cannot resolve per-user PowerShell policy directory",
        ));
    }
    let length = documents
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(documents.len());
    let documents = String::from_utf16(&documents[..length])
        .map_err(|_| Unsupported::new("non-Unicode PowerShell policy directory"))?;
    let user = config(
        &Path::new(&documents)
            .join("PowerShell")
            .join("powershell.config.json"),
    )?;
    let executable =
        crate::process::resolve_fallback(context, context.script_policy_host.as_deref()).map_err(
            |error| {
                Unsupported::new(format!(
                    "script authorization requires a discoverable policy host: {error}"
                ))
            },
        )?;
    let system = config(&executable.with_file_name("powershell.config.json"))?;
    let process = context
        .env("PSExecutionPolicyPreference")
        .and_then(|value| value.to_str());
    let policy = process
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("Undefined"))
        .or(user.as_deref())
        .or(system.as_deref())
        .unwrap_or("Restricted");
    if permitted(policy) {
        Ok(())
    } else {
        Err(Unsupported::new(format!(
            "script execution policy {policy} requires PowerShell authorization"
        )))
    }
}

#[cfg(windows)]
fn config(path: &Path) -> Result<Option<String>, Unsupported> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Unsupported::new(format!(
                "cannot read PowerShell policy configuration: {error}"
            )))
        }
    };
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            Unsupported::new(format!(
                "cannot read PowerShell policy configuration: {error}"
            ))
        })?;
    if bytes.len() > 64 * 1024 {
        return Err(Unsupported::new(
            "PowerShell policy configuration exceeds native inspection limit",
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(
        bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes),
    )
    .map_err(|error| {
        Unsupported::new(format!(
            "PowerShell policy configuration requires fallback: {error}"
        ))
    })?;
    let fields = value
        .as_object()
        .ok_or_else(|| Unsupported::new("invalid PowerShell policy configuration"))?;
    if fields
        .keys()
        .any(|key| key.eq_ignore_ascii_case("PowerShellPolicies"))
    {
        return Err(Unsupported::new(
            "configured PowerShell policies require fallback for script files",
        ));
    }
    match fields
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("Microsoft.PowerShell:ExecutionPolicy"))
    {
        Some((_, value)) => {
            let policy = value
                .as_str()
                .ok_or_else(|| Unsupported::new("invalid PowerShell execution policy"))?;
            Ok(
                (!policy.is_empty() && !policy.eq_ignore_ascii_case("Undefined"))
                    .then(|| policy.into()),
            )
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_unsigned_local_script_policies_qualify() {
        for policy in ["Bypass", "remotesigned", "Unrestricted"] {
            assert!(permitted(policy));
        }
        for policy in ["Restricted", "AllSigned", "Undefined", "", "Unknown"] {
            assert!(!permitted(policy));
        }
    }
}
