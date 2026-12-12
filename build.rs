// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // Rustyline's clipboard path is interactive-only. Do not initialize
        // Windows GUI/security DLLs when starting an ordinary native command.
        println!("cargo:rustc-link-arg-bin=native-pwsh=/DELAYLOAD:USER32.dll");
        println!("cargo:rustc-link-arg-bin=native-pwsh=/DELAYLOAD:advapi32.dll");
        println!("cargo:rustc-link-arg-bin=native-pwsh=delayimp.lib");
    }
}
