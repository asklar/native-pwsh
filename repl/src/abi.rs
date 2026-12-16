// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Versioned editor-only interface. All slices are borrowed for one synchronous
//! call. Each component allocates and frees its own memory; handles stay opaque.

use std::ffi::c_void;

pub const VERSION: u32 = 3;
pub const LINE: i32 = 0;
pub const INTERRUPTED: i32 = 1;
pub const EOF: i32 = 2;
pub const ERROR: i32 = -1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Text {
    pub data: *const u8,
    pub len: usize,
}

impl Text {
    pub fn new(value: &str) -> Self {
        Self {
            data: value.as_ptr(),
            len: value.len(),
        }
    }

    /// The caller must provide a live slice for the duration of this call.
    pub unsafe fn as_str<'a>(self) -> Result<&'a str, &'static str> {
        if self.len == 0 {
            return Ok("");
        }
        if self.data.is_null() || self.len > isize::MAX as usize {
            return Err("invalid editor text slice");
        }
        std::str::from_utf8(unsafe { std::slice::from_raw_parts(self.data, self.len) })
            .map_err(|_| "editor text must be UTF-8")
    }
}

pub type Emit = unsafe extern "C" fn(*mut c_void, Text);
pub type Validate = unsafe extern "C" fn(Text) -> i32;

#[repr(C)]
pub struct Request {
    pub prompt: Text,
    pub cwd: Text,
    pub commands: *const Text,
    pub command_count: usize,
    pub variables: *const Text,
    pub variable_count: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Api {
    pub version: u32,
    pub size: usize,
    pub create: unsafe extern "C" fn(usize, Validate, Emit, *mut c_void) -> *mut c_void,
    pub read: unsafe extern "C" fn(*mut c_void, *const Request, Emit, *mut c_void) -> i32,
    pub clear: unsafe extern "C" fn(*mut c_void, Emit, *mut c_void) -> i32,
    pub destroy: unsafe extern "C" fn(*mut c_void),
}
