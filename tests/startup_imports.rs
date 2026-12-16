// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(all(windows, target_env = "msvc"))]

mod support;

#[test]
fn clipboard_and_uuid_dependencies_are_not_eager_one_shot_imports() {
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
            !matches!(
                name.as_str(),
                "user32.dll"
                    | "advapi32.dll"
                    | "native_pwsh_repl.dll"
                    | "rpcrt4.dll"
                    | "ole32.dll"
                    | "combase.dll"
            ),
            "interactive or UUID DLL loaded eagerly: {name}"
        );
        entry += 20;
    }
}

#[test]
fn command_mode_works_without_loading_an_adjacent_editor_component() {
    let fixture = support::FreshWorkingDirectory::new().unwrap();
    let root = fixture.path();
    let executable = root.join("native-pwsh.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_native-pwsh"), &executable).unwrap();
    std::fs::create_dir(root.join("native-pwsh")).unwrap();
    std::fs::write(
        root.join("native-pwsh").join("repl.conf"),
        "animate=invalid\n",
    )
    .unwrap();
    for invalid_component in [false, true] {
        if invalid_component {
            std::fs::write(root.join("native_pwsh_repl.dll"), b"not a PE image").unwrap();
        }

        let output = std::process::Command::new(&executable)
            .current_dir(root)
            .env("LOCALAPPDATA", root)
            .env("TEMP", root)
            .env("TMP", root)
            .args(["--mode", "native-only", "-nop", "-noni", "-c", "'ready'"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stdout, b"ready\r\n");
        assert!(output.stderr.is_empty(), "{output:?}");

        let version = std::process::Command::new(&executable)
            .current_dir(root)
            .env("LOCALAPPDATA", root)
            .args(["-Version"])
            .output()
            .unwrap();
        assert_eq!(version.status.code(), Some(0), "{version:?}");
        assert_eq!(
            String::from_utf8_lossy(&version.stdout).trim(),
            format!("native-pwsh {}", env!("CARGO_PKG_VERSION"))
        );
        assert!(version.stderr.is_empty(), "{version:?}");
    }
}

#[test]
fn editor_dependency_graph_does_not_link_another_engine() {
    let target = format!("{}-pc-windows-msvc", std::env::consts::ARCH);
    let output = std::process::Command::new("cargo")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "metadata",
            "--offline",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            &target,
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = metadata["packages"].as_array().unwrap();
    let editor = packages
        .iter()
        .find(|p| p["name"] == "native-pwsh-repl")
        .unwrap();
    let engine = packages
        .iter()
        .find(|p| p["name"] == "native-pwsh")
        .unwrap();
    let mut pending = vec![editor["id"].as_str().unwrap()];
    let mut visited = std::collections::BTreeSet::new();
    while let Some(package) = pending.pop() {
        if !visited.insert(package) {
            continue;
        }
        assert_ne!(
            package,
            engine["id"].as_str().unwrap(),
            "editor must call the host, not link the engine"
        );
        let node = metadata["resolve"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == package)
            .unwrap();
        pending.extend(
            node["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap()),
        );
    }
}
