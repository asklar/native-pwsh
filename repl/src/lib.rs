// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(windows)]
mod abi;
#[cfg(windows)]
mod editor;

#[cfg(windows)]
#[no_mangle]
pub extern "C" fn native_pwsh_editor_v3(version: u32, size: usize) -> *const abi::Api {
    if version != abi::VERSION || size != std::mem::size_of::<abi::Api>() {
        return std::ptr::null();
    }
    &editor::API
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn incompatible_interface_requests_fail_before_returning_function_pointers() {
        assert!(native_pwsh_editor_v3(2, std::mem::size_of::<abi::Api>()).is_null());
        assert!(native_pwsh_editor_v3(abi::VERSION, 0).is_null());
        assert!(!native_pwsh_editor_v3(abi::VERSION, std::mem::size_of::<abi::Api>()).is_null());
    }
}
