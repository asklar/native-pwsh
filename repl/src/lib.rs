// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(windows)]
mod editor;

#[cfg(windows)]
struct StandardOutput;

#[cfg(windows)]
impl native_pwsh::Output for StandardOutput {
    fn write(
        &mut self,
        stream: native_pwsh::Stream,
        bytes: &[u8],
    ) -> Result<(), native_pwsh::EngineError> {
        use std::io::Write;
        match stream {
            native_pwsh::Stream::Output => {
                let mut output = std::io::stdout().lock();
                output.write_all(bytes)?;
                output.flush()?;
            }
            native_pwsh::Stream::Error => {
                let mut output = std::io::stderr().lock();
                output.write_all(bytes)?;
                output.flush()?;
            }
        }
        Ok(())
    }
}

/// Primitive-only ABI: no Rust-owned values or allocators cross the DLL boundary.
#[cfg(windows)]
#[no_mangle]
pub extern "C" fn native_pwsh_repl_v1(no_logo: i32) -> i32 {
    match native_pwsh::Context::current().and_then(|context| editor::run(context, no_logo != 0)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}
