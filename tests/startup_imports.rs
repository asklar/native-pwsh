// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(all(windows, target_env = "msvc"))]

#[test]
fn clipboard_dependencies_are_not_eager_one_shot_imports() {
    let data = std::fs::read(env!("CARGO_BIN_EXE_native-pwsh")).unwrap();
    let u16_at = |offset| u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap());
    let u32_at = |offset| u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
    let pe = u32_at(0x3c) as usize;
    let optional = pe + 24;
    let directories = optional + if u16_at(optional) == 0x20b { 112 } else { 96 };
    let sections = optional + u16_at(pe + 20) as usize;
    let offset = |rva: u32| -> usize {
        for index in 0..u16_at(pe + 6) as usize {
            let section = sections + 40 * index;
            let start = u32_at(section + 12);
            let size = u32_at(section + 8).max(u32_at(section + 16));
            if rva >= start && rva - start < size {
                return (u32_at(section + 20) + rva - start) as usize;
            }
        }
        panic!("invalid import RVA");
    };
    let mut entry = offset(u32_at(directories + 8));
    while u32_at(entry + 12) != 0 {
        let name = offset(u32_at(entry + 12));
        let end = data[name..].iter().position(|byte| *byte == 0).unwrap() + name;
        let name = std::str::from_utf8(&data[name..end])
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            !matches!(name.as_str(), "user32.dll" | "advapi32.dll"),
            "interactive DLL loaded eagerly: {name}"
        );
        entry += 20;
    }
}
