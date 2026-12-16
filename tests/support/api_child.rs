// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

fn publish_pid(root: &std::path::Path, name: &str) {
    let staging=root.join(format!("{name}.{}.tmp",std::process::id()));
    std::fs::write(&staging,std::process::id().to_string()).unwrap();
    // Existence must mean the complete PID is readable, not merely that the
    // writer has created the file. The observer may run on another CPU.
    std::fs::rename(staging,root.join(name)).unwrap();
}

fn main() {
    let root = std::path::PathBuf::from(std::env::var_os("NPWSH_API_OWNED_ROOT").unwrap());
    assert!(root.is_absolute());
    assert_eq!(std::fs::read(root.join("owner")).unwrap(), b"native-api-test-owned");
    let args: Vec<_> = std::env::args().skip(1).collect();
    if std::env::var("NPWSH_PIPE_HELPER").as_deref()==Ok("1") {
        use std::io::{Read,Write};
        publish_pid(&root,&format!("{}.pid",args[0]));
        let code=args.get(1).and_then(|value|value.parse::<i32>().ok()).unwrap_or(0);
        match args[0].as_str() {
            "emit"=>{
                let bytes=std::fs::read(root.join("emit-bytes")).unwrap();
                for chunk in bytes.chunks(3) {std::io::stdout().write_all(chunk).unwrap();std::io::stdout().flush().unwrap();}
                if root.join("error-bytes").exists(){std::io::stderr().write_all(&std::fs::read(root.join("error-bytes")).unwrap()).unwrap();}
            }
            "copy"=>{
                let mut input=std::io::stdin().lock();
                let mut output=std::io::stdout().lock();
                let mut buffer=[0;8192];
                loop {
                    let count=input.read(&mut buffer).unwrap();
                    if count==0 {break;}
                    output.write_all(&buffer[..count]).unwrap();
                    output.flush().unwrap();
                }
            }
            "record"=>{let mut bytes=Vec::new();std::io::stdin().read_to_end(&mut bytes).unwrap();std::fs::write(root.join("received-bytes"),bytes).unwrap();}
            "duplex"=>{
                std::io::stdout().write_all(&std::fs::read(root.join("emit-bytes")).unwrap()).unwrap();
                std::io::stdout().flush().unwrap();
                let mut bytes=Vec::new();
                if args.get(2).map(String::as_str)==Some("observe") {
                    let mut first=[0u8;1];
                    std::io::stdin().read_exact(&mut first).unwrap();
                    bytes.extend_from_slice(&first);
                    std::fs::write(root.join("first-input"),b"ready").unwrap();
                }
                std::io::stdin().read_to_end(&mut bytes).unwrap();
                std::fs::write(root.join("received-bytes"),bytes).unwrap();
            }
            "gated-lines"=>{
                let deadline=std::time::Instant::now()+std::time::Duration::from_secs(10);
                for (marker,line) in [("input-ack",b"first\r\n".as_slice()),("first-input",b"second\r\n")] {
                    while !root.join(marker).exists() {
                        assert!(std::time::Instant::now()<deadline,"native group handshake timed out");
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    std::io::stdout().write_all(line).unwrap();
                    std::io::stdout().flush().unwrap();
                }
            }
            "gated-eof"=>{
                std::io::stdout().write_all(b"first\r\nsecond\r\n").unwrap();
                std::io::stdout().flush().unwrap();
                #[cfg(windows)]
                {
                    #[link(name="kernel32")]
                    extern "system" {fn GetStdHandle(kind:u32)->*mut std::ffi::c_void;fn CloseHandle(handle:*mut std::ffi::c_void)->i32;}
                    // SAFETY: close only this fixture child's two captured output handles.
                    unsafe {CloseHandle(GetStdHandle(-11i32 as u32));CloseHandle(GetStdHandle(-12i32 as u32));}
                }
                let deadline=std::time::Instant::now()+std::time::Duration::from_secs(10);
                while !root.join("input-ack").exists() {
                    assert!(std::time::Instant::now()<deadline,"native group completion timed out");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            "witness"=>{
                let mut first=[0u8;1];
                std::io::stdin().read_exact(&mut first).unwrap();
                std::fs::write(root.join("first-input"),b"ready").unwrap();
                std::io::stdout().write_all(b"!").unwrap();
                std::io::stdout().flush().unwrap();
                let deadline=std::time::Instant::now()+std::time::Duration::from_secs(10);
                while !root.join("input-ack").exists() {
                    assert!(std::time::Instant::now()<deadline,"input acknowledgement timed out");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let mut bytes=first.to_vec();
                std::io::stdin().read_to_end(&mut bytes).unwrap();
                std::fs::write(root.join("received-bytes"),bytes).unwrap();
            }
            "delayed-lines"=>{
                std::io::stdout().write_all(b"first\r\n").unwrap();
                std::io::stdout().flush().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(150));
                std::io::stderr().write_all(b"prefix problem\n").unwrap();
                std::fs::write(root.join("prefix-completed"),b"completed").unwrap();
            }
            "wait-lines" | "wait-partial" => {
                std::io::stdout().write_all(if args[0]=="wait-lines"{b"first\r\n"}else{b"first"}).unwrap();
                std::io::stdout().flush().unwrap();
                if args[0]=="wait-partial" {
                    #[cfg(windows)]
                    {
                        #[link(name="kernel32")]
                        extern "system" {fn GetStdHandle(kind:u32)->*mut std::ffi::c_void;fn CloseHandle(handle:*mut std::ffi::c_void)->i32;}
                        // SAFETY: this test child closes only its own stdout pipe.
                        unsafe {CloseHandle(GetStdHandle(-11i32 as u32))};
                    }
                }
                loop{std::thread::sleep(std::time::Duration::from_secs(1));}
            }
            _=>panic!("unknown test-only pipeline helper mode"),
        }
        std::process::exit(code);
    }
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
        publish_pid(&root,"ready");
        loop { std::thread::sleep(std::time::Duration::from_secs(1)); }
    }
    std::process::exit(37);
}
