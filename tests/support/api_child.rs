// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

fn main() {
    let root = std::path::PathBuf::from(std::env::var_os("NPWSH_API_OWNED_ROOT").unwrap());
    assert!(root.is_absolute());
    assert_eq!(std::fs::read(root.join("owner")).unwrap(), b"native-api-test-owned");
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let Ok(mode)=std::env::var("NPWSH_API_STDIN") {
        use std::io::Read;
        let mut bytes=Vec::new();
        if mode=="one" {
            std::io::stdin().take(1).read_to_end(&mut bytes).unwrap();
        } else {
            std::io::stdin().read_to_end(&mut bytes).unwrap();
        }
        std::fs::write(root.join("stdin-bytes"),bytes).unwrap();
        return;
    }
    let observation = format!("{args:?}\n{}\n{}", std::env::current_dir().unwrap().display(),
        std::env::var("NPWSH_API_CHILD_VALUE").unwrap());
    std::fs::write(root.join("observation"), observation).unwrap();
    if std::env::var("NPWSH_API_WAIT").as_deref() == Ok("1") {
        std::fs::write(root.join("ready"), std::process::id().to_string()).unwrap();
        loop { std::thread::sleep(std::time::Duration::from_secs(1)); }
    }
    std::process::exit(37);
}
