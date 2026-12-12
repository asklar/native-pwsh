// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Differential fixtures require the real Windows pwsh, not a mock or auto-fallback oracle.
//! PATH selects the executable once; NATIVE_PWSH_TEST_PWSH can explicitly pin another path.
//! NATIVE_PWSH_TEST_VERSION must explicitly acknowledge a reference other than 7.7.1.
//! Native cases call plan/execute or use native-only, so fallback cannot hide missing support.
//! Each backend recreates its slot beneath an exclusively owned std::env::temp_dir() parent.

#![cfg(windows)]

use native_pwsh::{execute, plan, CapturedOutput, Context};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

const STATE: &str = "NATIVE_PWSH_CONFORMANCE_STATE";
const INPUT: &str = "NATIVE_PWSH_CONFORMANCE_INPUT";
const EMPTY: &str = "NATIVE_PWSH_CONFORMANCE_EMPTY";
const UNICODE: &str = "雪-café-🦀";

struct Oracle {
    executable: PathBuf,
    version: String,
}

fn oracle() -> &'static Oracle {
    static ORACLE: OnceLock<Oracle> = OnceLock::new();
    ORACLE.get_or_init(|| {
        let executable = std::env::var_os("NATIVE_PWSH_TEST_PWSH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::split_paths(
                    &std::env::var_os("PATH").expect("PATH is required to locate real pwsh"),
                )
                .map(|directory| directory.join("pwsh.exe"))
                .find(|path| path.is_file())
                .expect("Real pwsh is required; set NATIVE_PWSH_TEST_PWSH to its executable")
            });
        assert!(
            executable.is_absolute(),
            "The reference pwsh must be absolute"
        );
        let version_fixture = Fixture::new("oracle-version");
        let result = version_fixture
            .command(&executable)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$PSVersionTable.PSVersion.ToString()",
            ])
            .output()
            .expect("The pinned reference pwsh must launch");
        assert!(
            result.status.success(),
            "Reference pwsh version probe failed"
        );
        assert!(
            result.stderr.is_empty(),
            "Reference pwsh version probe wrote errors"
        );
        let version = String::from_utf8(result.stdout).unwrap().trim().to_owned();
        let expected =
            std::env::var("NATIVE_PWSH_TEST_VERSION").unwrap_or_else(|_| "7.7.1".to_owned());
        assert_eq!(
            version, expected,
            "Reference version changed; explicitly pin NATIVE_PWSH_TEST_VERSION for this host"
        );
        eprintln!("Conformance oracle: {} ({version})", executable.display());
        Oracle {
            executable,
            version,
        }
    })
}

type Snapshot = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn snapshot(root: &Path) -> Snapshot {
    fn visit(root: &Path, directory: &Path, entries: &mut Snapshot) {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let metadata = fs::symlink_metadata(&path).unwrap();
            assert!(!metadata.file_type().is_symlink(), "Fixture created a link");
            if metadata.is_dir() {
                entries.insert(relative, None);
                visit(root, &path, entries);
            } else {
                entries.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

struct Fixture {
    owner: PathBuf,
    root: PathBuf,
    initial: Snapshot,
    fixed_modified: Option<SystemTime>,
    hidden_files: BTreeSet<PathBuf>,
    startup_environment: BTreeMap<OsString, OsString>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let owner = std::env::temp_dir().join(format!(
            "npwsh-{}-{}-{}-{}",
            name,
            std::process::id(),
            nonce,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        assert!(
            owner.is_absolute(),
            "The configured temp directory must be absolute"
        );
        fs::create_dir(&owner).expect("A fresh, exclusively owned fixture parent is required");
        // Preserve the long Directory-header case without depending on the caller's temp path.
        let prefix = "backend-slot-";
        let padding =
            140_usize.saturating_sub(owner.as_os_str().encode_wide().count() + 1 + prefix.len());
        let root = owner.join(format!("{prefix}{}", "w".repeat(padding)));
        let mut fixture = Self {
            owner,
            root,
            initial: BTreeMap::new(),
            fixed_modified: None,
            hidden_files: BTreeSet::new(),
            startup_environment: BTreeMap::new(),
        };
        fs::create_dir(&fixture.root).unwrap();
        fs::create_dir(fixture.root.join("listing")).unwrap();
        fs::create_dir(fixture.root.join("work")).unwrap();
        fs::write(fixture.root.join("listing").join("alpha.txt"), b"alpha\r\n").unwrap();
        fs::write(fixture.root.join("listing").join("beta.log"), b"beta\r\n").unwrap();
        fs::write(fixture.root.join("listing").join("gamma.txt"), b"gamma\r\n").unwrap();
        fixture.initial = snapshot(&fixture.root);
        fixture
    }

    fn reset(&self) {
        fs::remove_dir_all(&self.root).unwrap();
        fs::create_dir(&self.root).unwrap();
        for (path, contents) in &self.initial {
            let path = self.root.join(path);
            match contents {
                Some(contents) => {
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    let mut options = File::options();
                    options.create_new(true).write(true);
                    if self
                        .hidden_files
                        .contains(path.strip_prefix(&self.root).unwrap())
                    {
                        options.attributes(0x2); // FILE_ATTRIBUTE_HIDDEN
                    }
                    options.open(path).unwrap().write_all(contents).unwrap();
                }
                None => fs::create_dir_all(path).unwrap(),
            }
        }
        if let Some(modified) = self.fixed_modified {
            for path in self.initial.keys() {
                // Directory handles need BACKUP_SEMANTICS; only attribute access is requested.
                File::options()
                    .read(true)
                    .access_mode(0x100) // FILE_WRITE_ATTRIBUTES
                    .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
                    .open(self.root.join(path))
                    .unwrap()
                    .set_times(
                        fs::FileTimes::new()
                            .set_accessed(modified)
                            .set_modified(modified),
                    )
                    .unwrap();
            }
        }
    }

    fn command(&self, executable: &Path) -> Command {
        let mut command = Command::new(executable);
        command
            .current_dir(&self.root)
            .env(INPUT, UNICODE)
            .env(EMPTY, "")
            .env(STATE, "inherited")
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .env("TEMP", &self.root)
            .env("TMP", &self.root)
            .env("TMPDIR", &self.root)
            .env("PSModuleAnalysisCachePath", self.root.join("NUL"))
            .env("POWERSHELL_UPDATECHECK", "Off")
            .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
            .envs(&self.startup_environment);
        command
    }

    fn reference(&self, source: &str) -> Command {
        let mut command = self.command(&oracle().executable);
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            source,
        ]);
        command
    }

    fn cli(&self, mode: &str, source: &str) -> Command {
        let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")));
        command
            .args(["--mode", mode, "--fallback-pwsh"])
            .arg(&oracle().executable)
            .args(["-nop", "-noni", "-Command", source]);
        command
    }

    fn context(&self) -> Context {
        let mut context = Context::current().unwrap();
        context.cwd = self.root.clone();
        context.set_env(INPUT, Some(UNICODE.into()));
        context.set_env(EMPTY, Some("".into()));
        context.set_env(STATE, Some("inherited".into()));
        for name in ["TEMP", "TMP", "TMPDIR"] {
            context.set_env(name, Some(self.root.clone().into_os_string()));
        }
        context.set_env(
            "PSModuleAnalysisCachePath",
            Some(self.root.join("NUL").into_os_string()),
        );
        context.set_env("POWERSHELL_UPDATECHECK", Some("Off".into()));
        context.set_env("POWERSHELL_TELEMETRY_OPTOUT", Some("1".into()));
        for (name, value) in &self.startup_environment {
            context.set_env(name.to_str().unwrap(), Some(value.clone()));
        }
        context
    }

    fn paired_native(&self, source: &str) -> Context {
        self.paired_native_with_limits(source, native_pwsh::Limits::default())
    }

    fn paired_native_with_limits(&self, source: &str, limits: native_pwsh::Limits) -> Context {
        self.reset();
        let reference = self.reference(source).output().unwrap();
        let expected_files = snapshot(&self.root);
        self.reset();
        let mut context = self.context();
        context.limits = limits;
        // Fixture::command supplies this same rendering environment to pwsh.
        context.set_env("NO_COLOR", Some("1".into()));
        context.set_env("TERM", Some("dumb".into()));
        context.rendering.ansi = false;
        let native_plan = plan(source, &context)
            .unwrap_or_else(|reason| panic!("Expected native eligibility: {reason}\n{source}"));
        let mut actual = CapturedOutput::default();
        let completion = execute(native_plan, &mut context, &mut actual)
            .unwrap_or_else(|error| panic!("Native execution failed: {error}\n{source}"));
        assert_eq!(
            Some(completion.exit_code),
            reference.status.code(),
            "Exit code differs on pwsh {}: {source}",
            oracle().version
        );
        assert_bytes("stdout", source, &actual.stdout, &reference.stdout);
        assert_bytes("stderr", source, &actual.stderr, &reference.stderr);
        assert_file_effects(source, &self.root, &expected_files);
        context
    }

    fn paired_cli(&self, mode: &str, source: &str) {
        self.reset();
        let reference = self.reference(source).output().unwrap();
        let expected_files = snapshot(&self.root);
        self.reset();
        let actual = self.cli(mode, source).output().unwrap();
        assert_output(source, &actual, &reference);
        assert_file_effects(source, &self.root, &expected_files);
    }

    fn captured_reference(&self, source: &str, cwd: &Path) -> (Output, Snapshot) {
        self.reset();
        let reference = inherited_terminal_environment(self.reference(source))
            .current_dir(cwd)
            .output()
            .unwrap();
        let expected_files = snapshot(&self.root);
        eprintln!(
            "Captured pwsh {source:?}: exit={:?}, stdout={:?}, stderr={:?}",
            reference.status.code(),
            String::from_utf8_lossy(&reference.stdout),
            String::from_utf8_lossy(&reference.stderr)
        );
        for (path, contents) in &expected_files {
            if self.initial.get(path) != Some(contents) {
                match contents {
                    Some(bytes) => eprintln!(
                        "Captured pwsh effect {} ({} bytes): {:?}",
                        path.display(),
                        bytes.len(),
                        String::from_utf8_lossy(bytes)
                    ),
                    None => eprintln!("Captured pwsh directory: {}", path.display()),
                }
            }
        }
        (reference, expected_files)
    }

    fn paired_captured_cli(&self, mode: &str, source: &str, cwd: &Path) {
        let (reference, expected_files) = self.captured_reference(source, cwd);
        self.reset();
        let actual = inherited_terminal_environment(self.cli(mode, source))
            .current_dir(cwd)
            .output()
            .unwrap();
        assert_output(source, &actual, &reference);
        assert_file_effects(source, &self.root, &expected_files);
    }
}

fn inherited_terminal_environment(mut command: Command) -> Command {
    for name in ["NO_COLOR", "TERM"] {
        match std::env::var_os(name) {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.owner) {
            let message = format!(
                "Could not clean owned fixture {}: {error}",
                self.owner.display()
            );
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

fn assert_bytes(stream: &str, source: &str, actual: &[u8], expected: &[u8]) {
    assert!(
        actual == expected,
        "{stream} differs: {source}\nactual ({} bytes): {:?}\nreference ({} bytes): {:?}",
        actual.len(),
        String::from_utf8_lossy(actual),
        expected.len(),
        String::from_utf8_lossy(expected)
    );
}

fn assert_output(source: &str, actual: &Output, expected: &Output) {
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "Exit code: {source}\nactual stderr: {:?}\nreference stderr: {:?}",
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    assert_bytes("stdout", source, &actual.stdout, &expected.stdout);
    assert_bytes("stderr", source, &actual.stderr, &expected.stderr);
}

fn assert_file_effects(source: &str, root: &Path, expected: &Snapshot) {
    let actual = snapshot(root);
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "Created or removed paths differ: {source}"
    );
    for (path, expected_contents) in expected {
        let actual_contents = actual.get(path).unwrap();
        match (actual_contents, expected_contents) {
            (Some(actual), Some(expected)) => {
                assert_bytes(
                    &format!("file {}", path.display()),
                    source,
                    actual,
                    expected,
                );
            }
            _ => assert_eq!(actual_contents, expected_contents, "File kind: {path:?}"),
        }
    }
}

fn explain(fixture: &Fixture, mode: &str, source: &str) -> serde_json::Value {
    fixture.reset();
    let output = fixture
        .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
        .args(["--mode", mode, "--explain", "--fallback-pwsh"])
        .arg(&oracle().executable)
        .args(["-nop", "-noni", "-Command", source])
        .output()
        .unwrap();
    assert!(output.status.success(), "Explain failed: {:?}", output);
    assert!(output.stderr.is_empty(), "Explain contaminated stderr");
    serde_json::from_slice(&output.stdout).expect("Explain must return structured routing metadata")
}

#[test]
fn filesystem_set_location_globs_preserve_cwd_errors_and_status() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    }
    let mut fixture = Fixture::new("filesystem-location-globs");
    for directory in [
        "nav\\One-Dir\\Child",
        "nav\\many-a",
        "nav\\many-b",
        "nav\\mixed-dir",
        "nav\\literal[1]",
        "nav\\雪-dir",
        "nav\\hidden-dir",
        "nav\\tick`dir",
    ] {
        fs::create_dir_all(fixture.root.join(directory)).unwrap();
    }
    for name in [
        "nav\\mixed-file.txt",
        "nav\\many-file.txt",
        "nav\\files-a.txt",
        "nav\\files-b.txt",
        "nav\\One-Dir\\cwd.txt",
    ] {
        fs::write(fixture.root.join(name), b"owned\r\n").unwrap();
    }
    fixture.initial = snapshot(&fixture.root);
    let seed = || {
        fixture.reset();
        let hidden: Vec<_> = fixture
            .root
            .join("nav\\hidden-dir")
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: hidden names an exclusively owned fixture directory.
        assert_ne!(unsafe { SetFileAttributesW(hidden.as_ptr(), 0x12) }, 0);
    };
    for source in [
        r"Set-Location 'nav\One-*'; $?; (Get-Location).Path; $PWD.Path",
        r"$target = 'nav\One-*'; Set-Location $target; $?; $PWD.Path",
        r"cd 'nav\one*'; $?; $PWD.Path",
        r"sl 'nav\One-?ir'; $?; $PWD.Path",
        r"chdir 'nav\[O]ne-*'; $?; $PWD.Path",
        r"Set-Location 'nav\One-*\Ch*'; $?; $PWD.Path",
        r"Set-Location 'nav\One-*\Child'; $?; $PWD.Path",
        r"Set-Location 'nav\雪*'; $?; $PWD.Path",
        r"Set-Location 'NAV\ONE-DIR'; $?; $PWD.Path",
        r"Set-Location 'nav\mixed*'; $?; $PWD.Path",
        r"Set-Location 'nav\many*'; $?; $PWD.Path",
        r"Set-Location 'nav\files-*'; $?; $PWD.Path",
        r"Set-Location 'nav\missing*'; $?; $PWD.Path",
        r"Set-Location 'nav\missing\*'; $?; $PWD.Path",
        r"Set-Location 'NAV\MISSING\*'; $?; $PWD.Path",
        r"Set-Location 'nav\mixed-file.txt\*'; $?; $PWD.Path",
        r"Set-Location 'nav\One-*\missing*'; $?; $PWD.Path",
        r"Set-Location 'nav\One-*\missing'; $?; $PWD.Path",
        r"Set-Location 'nav\missing'; $?; $PWD.Path",
        r"Set-Location 'NAV\MISSING'; $?; $PWD.Path",
        r"Set-Location 'nav\mixed-file.txt'; $?; $PWD.Path",
        r"Set-Location -LiteralPath 'nav\missing'; $?; $PWD.Path",
        r"Set-Location -LiteralPath 'nav\mixed-file.txt'; $?; $PWD.Path",
        r"Set-Location 'nav\literal`[1`]'; $?; $PWD.Path",
        r"Set-Location -LiteralPath 'nav\literal[1]'; $?; $PWD.Path",
        r"Set-Location 'nav\tick``dir'; $?; $PWD.Path",
        r"Set-Location 'nav\tick``*'; $?; $PWD.Path",
        r"Set-Location 'nav\hidden*'; $?; $PWD.Path",
        r"Set-Location 'nav\hidden-dir'; $?; $PWD.Path",
        r"Set-Location 'nav\One-*\'; $?; $PWD.Path",
        r"Set-Location 'nav\One-*'; Set-Location '..'; $?; $PWD.Path",
        r"$env:TEMP; Set-Location 'nav\One-*'; $env:TEMP; $env:NATIVE_PWSH_CONFORMANCE_STATE; $PWD.Path",
        r"Set-Location 'nav\One-*'; Get-Content 'cwd.txt'; $PWD.Path",
        r"'before'; Set-Location 'nav\many*'; 'after'; $PWD.Path",
        r"Set-Location 'nav\many*' 2>$null; $?; $PWD.Path",
        r"Set-Location 'nav\missing*'",
        r"cd 'nav\many*'",
    ] {
        seed();
        let expected = fixture.reference(source).output().unwrap();
        let expected_files = snapshot(&fixture.root);
        seed();
        let actual = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
            .args(["--mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_output(source, &actual, &expected);
        assert_file_effects(source, &fixture.root, &expected_files);
    }
}

#[test]
fn filesystem_set_location_links_preserve_logical_location_without_walking_cycles() {
    let fixture = Fixture::new("filesystem-location-link");
    let seed = || -> std::io::Result<()> {
        fixture.reset();
        fs::create_dir(fixture.root.join("nav-target"))?;
        fs::write(fixture.root.join("nav-target\\owned.txt"), b"owned")?;
        std::os::windows::fs::symlink_dir(
            fixture.root.join("nav-target"),
            fixture.root.join("nav-link"),
        )
    };
    if let Err(error) = seed() {
        if error.raw_os_error() == Some(1314) {
            eprintln!("directory link fixture requires Developer Mode/privilege: {error}");
            return;
        }
        panic!("owned directory link fixture: {error}");
    }
    for source in [
        r"Set-Location -LiteralPath 'nav-link'; $?; $PWD.Path",
        r"Set-Location 'nav-li*'; $?; $PWD.Path",
        r"Set-Location 'nav-*'; $?; $PWD.Path",
    ] {
        seed().unwrap();
        let expected = fixture.reference(source).output().unwrap();
        seed().unwrap();
        let actual = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
            .args(["--mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_output(source, &actual, &expected);
        assert!(fs::symlink_metadata(fixture.root.join("nav-link"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read(fixture.root.join("nav-target\\owned.txt")).unwrap(),
            b"owned"
        );
    }
    seed().unwrap();
    let rejected = fixture
        .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
        .args([
            "--mode",
            "native-only",
            "-nop",
            "-noni",
            "-Command",
            "'before'; Set-Location 'nav-link\\*'",
        ])
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(65));
    assert!(rejected.stdout.is_empty());
}

#[test]
fn filesystem_set_location_glob_races_remain_native_without_replay() {
    for change in ["ambiguous", "missing", "file"] {
        let fixture = Fixture::new("filesystem-location-race");
        fs::create_dir(fixture.root.join("race-one")).unwrap();
        let mut context = fixture.context();
        context.set_env("NO_COLOR", Some("1".into()));
        context.set_env("TERM", Some("dumb".into()));
        context.rendering.ansi = false;
        let host_cwd = std::env::current_dir().unwrap();
        let environment = context.environment.clone();
        let source = "'before'; Set-Location 'race-*'; $?; $PWD.Path";
        let native_plan = plan(source, &context).unwrap();
        match change {
            "ambiguous" => fs::create_dir(fixture.root.join("race-two")).unwrap(),
            "missing" => fs::remove_dir(fixture.root.join("race-one")).unwrap(),
            "file" => {
                fs::remove_dir(fixture.root.join("race-one")).unwrap();
                fs::write(fixture.root.join("race-one"), b"owned").unwrap();
            }
            _ => unreachable!(),
        }
        let expected_files = snapshot(&fixture.root);
        let expected = fixture.reference(source).output().unwrap();
        let mut actual = CapturedOutput::default();
        let completion = execute(native_plan, &mut context, &mut actual).unwrap();
        assert_eq!(
            Some(completion.exit_code),
            expected.status.code(),
            "{change}"
        );
        assert_bytes("stdout", source, &actual.stdout, &expected.stdout);
        assert_bytes("stderr", source, &actual.stderr, &expected.stderr);
        assert_eq!(
            context.cwd.canonicalize().unwrap(),
            fixture.root.canonicalize().unwrap(),
            "{change}"
        );
        assert_eq!(context.environment, environment, "{change}");
        assert_eq!(std::env::current_dir().unwrap(), host_cwd, "{change}");
        assert_eq!(snapshot(&fixture.root), expected_files, "{change}");
    }
}

#[test]
fn filesystem_set_location_unsafe_forms_reject_before_effects() {
    let fixture = Fixture::new("filesystem-location-rejection");
    for body in [
        r"Set-Location 'listing*'",
        r"Set-Location 'listing'; Set-Location '..\listing*'",
        r"'ready' | ForEach-Object { Set-Location 'listing*' }",
        r"Set-Location 'env:*'",
        r"Set-Location '\\server\share\*'",
        r"Set-Location 'C:relative*'",
        r"Set-Location 'listing\['",
        r"Set-Location -LiteralPath 'listing\*'",
        r"Set-Location 'listing','work'",
        r"Set-Location -",
        r"Set-Location 'listing*' -ErrorAction Stop",
        r"$PWD = 'spoof'; Set-Location 'listing*'",
        r"Set-Location 'listing*' 2>&1",
    ] {
        let source = format!("'once' >> 'trace.txt'; {body}");
        fixture.reset();
        let rejected = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
            .args([
                "--mode",
                "native-only",
                "-nop",
                "-noni",
                "-Command",
                &source,
            ])
            .output()
            .unwrap();
        assert_eq!(rejected.status.code(), Some(65), "{body}");
        assert!(rejected.stdout.is_empty(), "{body}");
        assert_eq!(snapshot(&fixture.root), fixture.initial, "{body}");
    }
    for source in [
        r"Set-Location 'listing'; Set-Location '..\listing*'",
        r"'ready' | ForEach-Object { Set-Location 'listing*' }",
        r"$PWD = 'spoof'; Set-Location 'listing*'",
    ] {
        fixture.reset();
        let rejected = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
            .args(["--mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_eq!(rejected.status.code(), Some(65), "{source}");
        assert!(rejected.stdout.is_empty(), "{source}");
        assert_eq!(snapshot(&fixture.root), fixture.initial, "{source}");
    }
}

#[test]
fn scalar_locals_arrays_and_control_flow_match_real_pwsh() {
    let fixture = Fixture::new("language");
    for source in [
        "$word = 'snow'; $number = 7; \"$word-$number\"; $number + 2",
        "$items = @('alpha', 'beta'); foreach ($item in $items) { if ($item -eq 'alpha') { $item } else { 'other' } }",
        "$items = @('first', 'second'); $items[1]; if ($false) { 'wrong' } elseif ($true) { 'right' }",
    ] {
        fixture.paired_native(source);
    }
}

#[test]
fn closed_objects_and_hashtables_use_real_pwsh_member_adapters() {
    let fixture = Fixture::new("member-adapters");
    for source in [
        "$d = Get-Item -LiteralPath 'work'; $d.Length; $d.Count",
        "@(1, 2) | Measure-Object | Select-Object -ExpandProperty Count",
        "$h = @{a=1; b=2}; $h.Length; $h.Count",
    ] {
        fixture.paired_native(source);
    }
    fixture.paired_captured_cli(
        "native-only",
        "$d = Get-Item -LiteralPath 'work'; $d.Length; $d.Count; $d | Select-Object Name,Length,Count",
        &fixture.root,
    );
}

#[test]
fn short_initial_directory_matches_pwsh_without_rewriting_observations() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetShortPathNameW(long: *const u16, short: *mut u16, length: u32) -> u32;
    }
    let fixture = Fixture::new("short-initial-directory");
    let wide: Vec<_> = fixture
        .owner
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: input is NUL terminated and output has the advertised writable capacity.
    let length =
        unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    assert!(length > 0 && (length as usize) < buffer.len());
    let short_owner = PathBuf::from(String::from_utf16(&buffer[..length as usize]).unwrap());
    let cwd = short_owner.join(fixture.root.file_name().unwrap());
    let source = "$PWD.Path; Get-Location | Select-Object -ExpandProperty Path; Get-Item -LiteralPath 'listing' | Select-Object -ExpandProperty FullName";
    fixture.paired_captured_cli("native-only", source, &cwd);
    fixture.reset();
    let reference = fixture
        .reference(source)
        .current_dir(&cwd)
        .output()
        .unwrap();
    let mut context = fixture.context();
    context.cwd = cwd.clone();
    let native_plan = plan(source, &context).unwrap();
    assert_eq!(context.cwd, cwd, "Planning mutated the caller's snapshot");
    let mut actual = CapturedOutput::default();
    let completion = execute(native_plan, &mut context, &mut actual).unwrap();
    assert_eq!(Some(completion.exit_code), reference.status.code());
    assert_bytes("stdout", source, &actual.stdout, &reference.stdout);
    assert_bytes("stderr", source, &actual.stderr, &reference.stderr);
    assert_file_effects(source, &fixture.root, &fixture.initial);
}

#[test]
fn environment_empty_unicode_deletion_and_relative_cwd_match_real_pwsh() {
    let fixture = Fixture::new("state");
    let caller_cwd = std::env::current_dir().unwrap();
    let caller_env = std::env::var_os(STATE);
    let source = r#"
        $env:NATIVE_PWSH_CONFORMANCE_INPUT
        $null -eq $env:NATIVE_PWSH_CONFORMANCE_EMPTY
        $env:NATIVE_PWSH_CONFORMANCE_EMPTY -eq ''
        $env:NATIVE_PWSH_CONFORMANCE_STATE = '雪-café-🦀'
        $env:NATIVE_PWSH_CONFORMANCE_STATE
        $env:NATIVE_PWSH_CONFORMANCE_STATE = ''
        $null -eq $env:NATIVE_PWSH_CONFORMANCE_STATE
        $env:NATIVE_PWSH_CONFORMANCE_STATE -eq ''
        $env:NATIVE_PWSH_CONFORMANCE_STATE = $null
        $null -eq $env:NATIVE_PWSH_CONFORMANCE_STATE
        Set-Location 'work'
        'relative' > 'relative.txt'
        Get-Location | Select-Object -ExpandProperty Path
    "#;
    let context = fixture.paired_native(source);
    assert_eq!(
        context.cwd.canonicalize().unwrap(),
        fixture.root.join("work").canonicalize().unwrap()
    );
    assert_eq!(context.env(STATE), None);
    assert_eq!(context.env(INPUT), Some(&OsString::from(UNICODE)));
    assert_eq!(std::env::current_dir().unwrap(), caller_cwd);
    assert_eq!(std::env::var_os(STATE), caller_env);
}

#[test]
fn directory_names_filter_foreach_and_projection_match_real_pwsh() {
    let fixture = Fixture::new("directory");
    for source in [
        "Get-ChildItem 'listing' -Name",
        "Get-ChildItem 'listing' -File | Where-Object { $_.Name -ne 'beta.log' } | % { $_.Name }",
        "Get-ChildItem 'listing' -File | Where-Object { $_.Name -ne 'beta.log' } | Select-Object -ExpandProperty Name",
    ] {
        fixture.paired_native(source);
    }
}

#[test]
fn filesystem_recursive_and_extension_queries_require_native_exact_output() {
    let mut fixture = Fixture::new("filesystem-recursion");
    for directory in [
        "listing\\a-dir\\deep",
        "listing\\case-ext",
        "listing\\資料",
        "listing\\z.txt",
        "listing\\a_b",
        "listing\\a-b",
    ] {
        fs::create_dir_all(fixture.root.join(directory)).unwrap();
    }
    for name in [
        "listing\\a-dir\\child.txt",
        "listing\\a-dir\\deep\\last.txt",
        "listing\\a-dir\\skip.log",
        "listing\\a_b\\underscore.txt",
        "listing\\a-b\\hyphen.txt",
        "listing\\資料\\雪.txt",
        "listing\\z.txt\\inside.txt",
        "listing\\é.txt",
        "listing\\🦀.TXT",
        "listing\\literal[1].txt",
        "listing\\wide.ＴＸＴ",
        "listing\\hidden.txt",
        "listing\\case-ext\\ascii.i",
        "listing\\case-ext\\dotless.ı",
        "listing\\case-ext\\dotted.İ",
        "listing\\case-ext\\ascii.s",
        "listing\\case-ext\\long.ſ",
        "listing\\case-ext\\ascii.k",
        "listing\\case-ext\\kelvin.K",
    ] {
        fs::write(fixture.root.join(name), b"payload").unwrap();
    }
    fixture.hidden_files.insert("listing\\hidden.txt".into());
    fixture.fixed_modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_704_164_640));
    fixture.initial = snapshot(&fixture.root);
    for (source, expected) in [
        (
            r"Get-ChildItem 'listing\a-dir' -Recurse -Name",
            "deep\r\nchild.txt\r\nskip.log\r\ndeep\\last.txt\r\n",
        ),
        (
            r"Get-ChildItem 'listing\a-dir' -Recurse -File -Name",
            "child.txt\r\nskip.log\r\ndeep\\last.txt\r\n",
        ),
        (
            r"Get-ChildItem 'listing\a-dir' -Recurse -Directory -Name",
            "deep\r\n",
        ),
        (
            r"Get-ChildItem 'listing\a-dir' -Recurse -Filter '*.txt' -Name",
            "child.txt\r\ndeep\\last.txt\r\n",
        ),
        (
            r"Get-ChildItem 'listing\a-dir\*.txt' -Recurse -Name",
            "child.txt\r\ndeep\\last.txt\r\n",
        ),
        (
            r"Get-ChildItem 'listing\a-dir\*.txt' -Name",
            "child.txt\r\n",
        ),
        (
            r"Get-ChildItem 'listing\a-dir\child.txt' -Filter '*.log' -Name",
            "child.txt\r\n",
        ),
        (
            r"Get-Item 'listing\a-dir\*.txt' | Select-Object -ExpandProperty Name",
            "child.txt\r\n",
        ),
        (r"Get-ChildItem 'listing\資料\*.txt' -Name", "雪.txt\r\n"),
        (
            r"Get-ChildItem 'listing\a-dir\*' -Name",
            "deep\r\nchild.txt\r\nskip.log\r\n",
        ),
        (
            r"Get-ChildItem -LiteralPath 'listing\a-dir' -Filter '*' -Name",
            "deep\r\nchild.txt\r\nskip.log\r\n",
        ),
        (
            r"Get-Item 'listing\a-dir\*' | Select-Object -ExpandProperty Name",
            "deep\r\nchild.txt\r\nskip.log\r\n",
        ),
        (
            r"Test-Path 'listing\missing\*.txt'; Test-Path 'listing\alpha.txt\*.txt'",
            "False\r\nFalse\r\n",
        ),
        (r"Get-ChildItem 'listing\case-ext\*.i' -Name", "ascii.i\r\n"),
        (
            r"Get-ChildItem 'listing\case-ext' -Filter '*.i' -Name",
            "ascii.i\r\n",
        ),
        (r"Get-ChildItem 'listing\case-ext\*.s' -Name", "ascii.s\r\n"),
        (
            r"Get-ChildItem 'listing\case-ext' -Filter '*.s' -Name",
            "ascii.s\r\n",
        ),
        (r"Get-ChildItem 'listing\case-ext\*.k' -Name", "ascii.k\r\n"),
        (
            r"Get-ChildItem 'listing\case-ext' -Filter '*.k' -Name",
            "ascii.k\r\n",
        ),
        (r"Get-ChildItem 'listing\*.absent' -Name", ""),
        (
            r"Get-Item 'listing\*.absent' | Select-Object -ExpandProperty Name",
            "",
        ),
        (
            r"Test-Path 'listing\*.txt'; Test-Path 'listing\*.absent'",
            "True\r\nFalse\r\n",
        ),
        (
            r"Get-ChildItem -LiteralPath 'listing\literal[1].txt' -Name; Get-Item -LiteralPath 'listing\literal[1].txt' | Select-Object -ExpandProperty Name; Test-Path -LiteralPath 'listing\literal[1].txt'",
            "literal[1].txt\r\nliteral[1].txt\r\nTrue\r\n",
        ),
        (
            r"Get-ChildItem 'listing\*.txt' -Hidden -Name",
            "hidden.txt\r\n",
        ),
    ] {
        fixture.reset();
        let reference = fixture.reference(source).output().unwrap();
        assert_eq!(reference.status.code(), Some(0), "{source}");
        assert!(
            reference.stderr.is_empty(),
            "{source}: {:?}",
            reference.stderr
        );
        assert_eq!(reference.stdout, expected.as_bytes(), "oracle: {source}");
        fixture.reset();
        let actual = fixture.cli("native-only", source).output().unwrap();
        assert_output(source, &actual, &reference);
        assert_eq!(actual.stdout, expected.as_bytes(), "native: {source}");
        assert_eq!(snapshot(&fixture.root), fixture.initial);
    }
    for source in [
        "Get-ChildItem 'listing' -Recurse",
        "Get-ChildItem 'listing' -Recurse -File",
        "Get-ChildItem 'listing' -Recurse -Filter '*.txt'",
        "Get-ChildItem 'listing' -Recurse -Force -Name",
        r"Get-ChildItem 'listing\*.txt'",
        r"Get-ChildItem 'listing\*.txt' -Recurse -Name",
        r"Get-ChildItem 'listing\*.txt' -Force -Name",
        r"Get-Item 'listing\*.txt' | Select-Object Name,Length",
        r"Get-ChildItem 'listing' -Filter '*.txt' | Select-Object Name,Length",
    ] {
        fixture.paired_cli("native-only", source);
    }
}

#[test]
fn filesystem_unproven_forms_delegate_in_dead_branches_before_effects() {
    let fixture = Fixture::new("filesystem-upfront");
    for command in [
        "Get-ChildItem 'listing' -Depth -1",
        "Get-ChildItem 'listing' -FollowSymlink -Recurse",
        r"Get-Item 'listing\[z-a]*.txt'",
        r"Get-Item 'listing\missing\*.txt'",
    ] {
        let source = format!("'once' >> 'trace.txt'; if ($false) {{ {command} }}; 'done'");
        fixture.reset();
        assert_eq!(explain(&fixture, "auto", &source)["mode"], "fallback");
        let rejected = fixture.cli("native-only", &source).output().unwrap();
        assert_eq!(rejected.status.code(), Some(65), "{source}");
        assert!(rejected.stdout.is_empty(), "{source}");
        assert_eq!(snapshot(&fixture.root), fixture.initial);
        fixture.paired_cli("auto", &source);
        assert_eq!(
            fs::read(fixture.root.join("trace.txt")).unwrap(),
            b"once\r\n"
        );
    }
    for source in [
        "'once' >> 'trace.txt'; Set-Content 'listing\\added.txt' 'new'; Get-Item 'listing\\*.txt' | Select-Object -ExpandProperty Name",
        "'once' >> 'trace.txt'; Set-Location 'listing'; Test-Path '*.txt'",
    ] {
        fixture.reset();
        assert_eq!(explain(&fixture, "auto", source)["mode"], "fallback");
        let rejected = fixture.cli("native-only", source).output().unwrap();
        assert_eq!(rejected.status.code(), Some(65), "{source}");
        assert!(rejected.stdout.is_empty(), "{source}");
        assert_eq!(snapshot(&fixture.root), fixture.initial);
        fixture.paired_cli("auto", source);
        assert_eq!(fs::read(fixture.root.join("trace.txt")).unwrap(), b"once\r\n");
    }
}

#[test]
fn filesystem_depth_patterns_and_arrays_match_distinct_provider_semantics() {
    let mut fixture = Fixture::new("filesystem-v1-patterns");
    for directory in ["listing\\first\\deep", "listing\\second"] {
        fs::create_dir_all(fixture.root.join(directory)).unwrap();
    }
    for name in [
        "listing\\a.txt",
        "listing\\ab.txt",
        "listing\\abc.txt",
        "listing\\literal[1].txt",
        "listing\\first\\a.txt",
        "listing\\first\\deep\\last.txt",
        "listing\\second\\b.txt",
        "listing\\extensionless",
        "listing\\a.log",
    ] {
        fs::write(fixture.root.join(name), b"payload").unwrap();
    }
    fixture.initial = snapshot(&fixture.root);
    for source in [
        r"Get-ChildItem 'listing' -Depth 0 -Name",
        r"Get-ChildItem 'listing' -Depth 1 -Name",
        r"Get-ChildItem 'listing' -Depth 2 -File -Name",
        r"Get-ChildItem 'listing' -Depth 0 -Recurse -Name",
        r"Get-ChildItem 'listing' -Depth 1 | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Depth 1 -Directory -Name",
        r"Get-ChildItem 'listing' -Depth 0 -Filter '*.txt' -Name",
        r"Get-ChildItem 'listing\a*.txt' -Name",
        r"Get-ChildItem 'listing\a?.txt' -Name",
        r"Get-ChildItem 'listing\[a-b]*.txt' -Name",
        r"Get-ChildItem 'listing\literal[[]1].txt' -Name",
        r"Get-ChildItem 'listing' -Filter 'a?.txt' -Name",
        r"Get-ChildItem 'listing' -Filter 'a??.txt' -Name",
        r"Get-ChildItem 'listing' -Filter 'extensionless.??' -Name",
        r"Get-ChildItem 'listing' -Filter 'a*.txt' -Name",
        r"Get-ChildItem 'listing' -Filter '*.*' -Name",
        r"Get-ChildItem 'listing' -Filter '' -Name",
        r"Get-ChildItem 'listing' -Filter 'literal[1].txt' -Name",
        r"Get-ChildItem 'listing' -Include '*.txt' -Name",
        r"Get-ChildItem 'listing' -Include '*.txt','*.log' -Exclude 'ab*' -Name",
        r"Get-ChildItem 'listing' -Recurse -Include '*.txt' -Name",
        r"Get-ChildItem 'listing' -Recurse -Exclude 'first' -Name",
        r"Get-ChildItem 'listing' -Depth 1 -Include '*.txt' -Name",
        r"Get-ChildItem -LiteralPath 'listing' -Include '*.txt' -Name",
        r"Get-ChildItem -LiteralPath 'listing' -Recurse -Include '*.txt' -Name",
        r"Get-ChildItem 'listing\a.txt' -Exclude '*.txt' -Name",
        r"Get-ChildItem -LiteralPath 'listing\a.txt' -Exclude '*.txt' -Name",
        r"Get-ChildItem -Path 'listing\a.txt','listing\first' -Name",
        r"Get-Item -Path 'listing\a?.txt','listing\second\b.txt' | Select-Object -ExpandProperty Name",
        r"Test-Path -Path 'listing\a?.txt','listing\absent*.txt'",
        r"Test-Path 'listing\*.txt' -PathType Leaf; Test-Path 'listing\*.txt' -PathType Container",
        r"Test-Path 'listing\*' -PathType Container",
        r"Test-Path 'listing\*' -PathType Leaf",
        r"Get-ChildItem 'listing\f*\*.txt' -Name",
        r"Get-ChildItem 'listing\*\*.txt' -Name",
        r"Get-ChildItem 'listing\f*\d*\*.txt' -Name",
        r"Get-Item 'listing\*\*.txt' | Select-Object -ExpandProperty Name",
        r"Test-Path 'listing\f*\*.txt'; Test-Path 'listing\none*\*.txt'",
        r"Test-Path 'listing\*\*.txt' -PathType Leaf",
        r"Get-ChildItem 'listing' -Include '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Exclude '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Recurse -Include '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Recurse -Exclude 'first' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Depth 1 -Include '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem -LiteralPath 'listing' -Include '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem -LiteralPath 'listing' -Recurse -Include '*.txt' | Select-Object -ExpandProperty Name",
    ] {
        fixture.reset();
        let reference = fixture.reference(source).output().unwrap();
        let expected_files = snapshot(&fixture.root);
        fixture.reset();
        let actual = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
            .args(["--mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_output(source, &actual, &reference);
        assert_file_effects(source, &fixture.root, &expected_files);
    }
}

#[test]
fn filesystem_v1_unqualified_patterns_reject_upfront_without_effects() {
    let mut fixture = Fixture::new("filesystem-v1-pattern-rejection");
    fs::write(fixture.root.join("listing\\雪.txt"), b"owned").unwrap();
    fixture.initial = snapshot(&fixture.root);
    for command in [
        r"Get-ChildItem 'listing' -Depth -1",
        r"Get-ChildItem 'listing' -Depth 4294967296",
        r"Get-ChildItem 'listing' -Depth 'one'",
        r"Get-Item 'listing\[z-a]*'",
        r"Get-ChildItem 'listing`a\*\*.txt' -Name",
        r"Test-Path -Path 'listing',7",
        r"Get-Item -Path 'listing\alpha.txt','listing\missing.txt'",
        r"Get-ChildItem 'listing' -ErrorAction Stop",
    ] {
        let source = format!("'once' >> 'trace.txt'; if ($false) {{ {command} }}; 'done'");
        fixture.reset();
        let rejected = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
            .args([
                "--mode",
                "native-only",
                "-nop",
                "-noni",
                "-Command",
                &source,
            ])
            .output()
            .unwrap();
        assert_eq!(rejected.status.code(), Some(65), "{command}");
        assert!(rejected.stdout.is_empty(), "{command}");
        assert_eq!(snapshot(&fixture.root), fixture.initial, "{command}");
    }
}

#[test]
fn filesystem_unicode_escapes_binding_and_manual_order_match_pwsh() {
    let mut fixture = Fixture::new("filesystem-v1-unicode-patterns");
    for directory in [
        "listing\\first\\deep",
        "listing\\é-dir",
        "listing\\literal[1]",
    ] {
        fs::create_dir_all(fixture.root.join(directory)).unwrap();
    }
    for name in [
        "listing\\é.txt",
        "listing\\e\u{301}.txt",
        "listing\\雪.txt",
        "listing\\🦀.txt",
        "listing\\ascii.k",
        "listing\\kelvin.K",
        "listing\\ascii.i",
        "listing\\dotless.ı",
        "listing\\dotted.İ",
        "listing\\literal[1].txt",
        "listing\\tick`name.txt",
        "listing\\extensionless",
        "listing\\first\\a.txt",
        "listing\\first\\deep\\last.txt",
        "listing\\é-dir\\child.txt",
        "listing\\literal[1]\\inside.txt",
    ] {
        fs::write(fixture.root.join(name), b"payload").unwrap();
    }
    fixture.initial = snapshot(&fixture.root);
    for source in [
        r"Get-ChildItem 'listing\é*' -Name",
        r"Get-ChildItem 'listing\*é*' -Name",
        r"Get-ChildItem 'listing\?.txt' -Name",
        r"Get-ChildItem 'listing\??.txt' -Name",
        r"Get-ChildItem 'listing\[é雪]*' -Name",
        r"Get-ChildItem 'listing' -Include 'é*' -Name",
        r"Get-ChildItem 'listing' -Include '*.k','*.i' -Name",
        r"Get-ChildItem 'listing\*.k' -Name",
        r"Get-ChildItem 'listing' -Filter '*.k' -Name",
        r"Get-ChildItem 'listing' -Filter 'é*' -Name",
        r"Get-ChildItem 'listing' -Filter '?.txt' -Name",
        r"Get-ChildItem 'listing' -Filter '*.' -Name",
        r"Get-ChildItem 'listing' -Filter 'extensionless.*' -Name",
        r"Get-ChildItem 'listing\literal`[1`].txt' -Name",
        r"Get-Item 'listing\literal`[1`].txt' | Select-Object -ExpandProperty Name",
        r"Test-Path 'listing\literal`[1`].txt'",
        r"Get-ChildItem 'listing\literal`[1`]\*.txt' -Name",
        r"Get-ChildItem 'listing\tick``*.txt' -Name",
        r"Get-ChildItem 'listing\tick`name.txt' -Name",
        r"Get-ChildItem 'listing\tick``name.txt' -Name",
        r"Get-ChildItem 'listing\tick``*.txt' -Recurse -Name",
        r"Get-ChildItem 'listing\literal`[?`].txt' -Recurse -Name",
        r"Get-ChildItem 'listing' -Include 'tick``*.txt' -Name",
        r"Get-ChildItem 'listing\literal`[?`].txt' -Name",
        r"Get-ChildItem 'listing' -Depth 1 -Recurse:$false -Name",
        r"Get-ChildItem 'listing' -Recurse:$false -Depth 1 -Name",
        r"gci 'listing' -Recurse:$false -Depth 1 -Name",
        r"Get-ChildItem 'listing' -Depth 1 -Recurse:$false | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Recurse:$false -Depth 1 | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*' -Include '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*' -Exclude '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Recurse -Include '*' -File | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing' -Recurse -Exclude '*.txt' -Directory | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*.txt' -Recurse | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\f*' -Recurse | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*' -Recurse | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*.txt' -Depth 1 | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*\*.txt' -Recurse -Name",
        r"Get-ChildItem 'listing\*\*.txt' -Recurse | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*' -Recurse -Filter '*.txt' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*.txt' -Recurse -Include 'a*' | Select-Object -ExpandProperty Name",
        r"Get-ChildItem 'listing\*.[k]' -Name",
        r"Get-ChildItem 'listing' -Include 'é.txt','e*' -Name",
        r"Get-ChildItem 'listing\*\..\*.txt' -Name",
        r"Get-ChildItem 'listing\*\.\*.txt' -Name",
        r"Get-ChildItem 'listing\f*\' -Name",
        r"Get-ChildItem 'listing\f*\deep' -Name",
        r"Get-ChildItem 'listing\f*\deep' -Recurse | Select-Object -ExpandProperty Name",
    ] {
        fixture.reset();
        let expected = fixture.reference(source).output().unwrap();
        let expected_files = snapshot(&fixture.root);
        fixture.reset();
        let actual = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")))
            .args(["--mode", "native-only", "-nop", "-noni", "-Command", source])
            .output()
            .unwrap();
        assert_output(source, &actual, &expected);
        assert_file_effects(source, &fixture.root, &expected_files);
    }
}

#[test]
fn filesystem_hidden_directories_and_link_cycles_have_paired_native_semantics() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    }
    let mut fixture = Fixture::new("filesystem-links-hidden");
    for directory in ["listing\\hidden-dir", "listing\\visible-dir"] {
        fs::create_dir(fixture.root.join(directory)).unwrap();
        for name in ["child.txt", "secret.txt"] {
            fs::write(fixture.root.join(directory).join(name), b"payload").unwrap();
        }
        fixture
            .hidden_files
            .insert(PathBuf::from(directory).join("secret.txt"));
    }
    fixture.initial = snapshot(&fixture.root);
    let seed = || {
        fixture.reset();
        let hidden: Vec<_> = fixture
            .root
            .join("listing\\hidden-dir")
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: hidden is a live NUL-terminated owned fixture path.
        assert_ne!(unsafe { SetFileAttributesW(hidden.as_ptr(), 0x12) }, 0);
    };
    for (source, expected) in [
        ("Get-ChildItem 'listing' -Recurse -Name", "visible-dir\r\nalpha.txt\r\nbeta.log\r\ngamma.txt\r\nvisible-dir\\child.txt\r\n"),
        ("Get-ChildItem 'listing' -Recurse -Hidden -Name", "hidden-dir\r\nhidden-dir\\secret.txt\r\nvisible-dir\\secret.txt\r\n"),
        ("Get-ChildItem 'listing' -Recurse -Hidden -File -Name", "hidden-dir\\secret.txt\r\nvisible-dir\\secret.txt\r\n"),
        ("Get-ChildItem 'listing' -Recurse -Hidden -Include '*' | Select-Object -ExpandProperty Name", "hidden-dir\r\nsecret.txt\r\nsecret.txt\r\n"),
        ("Get-ChildItem 'listing' -Recurse -Hidden -Force -Name", "hidden-dir\r\nhidden-dir\\secret.txt\r\nvisible-dir\\secret.txt\r\n"),
        ("Get-ChildItem 'listing' -Recurse -Force -Name", "hidden-dir\r\nvisible-dir\r\nalpha.txt\r\nbeta.log\r\ngamma.txt\r\nhidden-dir\\child.txt\r\nhidden-dir\\secret.txt\r\nvisible-dir\\child.txt\r\nvisible-dir\\secret.txt\r\n"),
    ] {
        seed();
        let reference = fixture.reference(source).output().unwrap();
        assert_eq!(reference.stdout, expected.as_bytes(), "oracle: {source}");
        assert_eq!(reference.status.code(), Some(0), "{source}");
        assert!(reference.stderr.is_empty(), "{source}");
        seed();
        let actual = fixture.cli("native-only", source).output().unwrap();
        assert_output(source, &actual, &reference);
    }
    let seed_links = || -> std::io::Result<()> {
        fixture.reset();
        std::os::windows::fs::symlink_dir(
            fixture.root.join("listing"),
            fixture.root.join("listing\\visible-dir\\cycle"),
        )?;
        std::os::windows::fs::symlink_dir(
            fixture.root.join("listing\\visible-dir"),
            fixture.root.join("listing\\directory-link"),
        )
    };
    if let Err(error) = seed_links() {
        if error.raw_os_error() == Some(1314) {
            eprintln!("link fixture unavailable without Developer Mode/privilege: {error}");
            return;
        }
        panic!("cannot create exclusively owned link fixture: {error}");
    }
    for (source, expected) in [
        ("Get-ChildItem 'listing' -Directory -Name", "directory-link\r\nhidden-dir\r\nvisible-dir\r\n"),
        ("Get-ChildItem 'listing' -Recurse -Directory | Select-Object -ExpandProperty Name", "directory-link\r\nhidden-dir\r\nvisible-dir\r\ncycle\r\n"),
        ("Get-ChildItem 'listing' -Recurse -File | Select-Object -ExpandProperty Name", "alpha.txt\r\nbeta.log\r\ngamma.txt\r\nchild.txt\r\nchild.txt\r\n"),
        ("Test-Path -LiteralPath 'listing\\directory-link' -PathType Container; Get-Item -LiteralPath 'listing\\directory-link' | Select-Object -ExpandProperty Name", "True\r\ndirectory-link\r\n"),
    ] {
        seed_links().unwrap();
        let reference = fixture.reference(source).output().unwrap();
        assert_eq!(reference.status.code(), Some(0), "{source}");
        assert_eq!(reference.stdout, expected.as_bytes(), "oracle: {source}");
        assert!(reference.stderr.is_empty(), "{source}");
        seed_links().unwrap();
        let actual = fixture.cli("native-only", source).output().unwrap();
        assert_output(source, &actual, &reference);
        assert_eq!(fs::read(fixture.root.join("listing\\visible-dir\\child.txt")).unwrap(), b"payload");
    }
    for command in [
        "Get-ChildItem 'listing' -Recurse",
        "Get-ChildItem 'listing' -Recurse -Name",
        "Get-ChildItem -LiteralPath 'listing\\directory-link' -Name",
    ] {
        seed_links().unwrap();
        let source = format!("'once' >> 'trace.txt'; {command}");
        let rejected = fixture.cli("native-only", &source).output().unwrap();
        assert_eq!(rejected.status.code(), Some(65), "{source}");
        assert!(rejected.stdout.is_empty(), "{source}");
        assert!(!fixture.root.join("trace.txt").exists());
    }
}

#[test]
fn bare_directory_objects_render_natively_with_captured_host_style() {
    let mut fixture = Fixture::new("bare-directory");
    let listing = fixture.root.join("listing");
    fs::create_dir(listing.join("nested")).unwrap();
    fs::write(listing.join("empty.dat"), b"").unwrap();
    fs::write(listing.join("payload.bin"), vec![b'x'; 1234]).unwrap();
    fs::write(listing.join("hidden.txt"), b"hidden").unwrap();
    fixture
        .hidden_files
        .insert(PathBuf::from("listing\\hidden.txt"));
    fixture.fixed_modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_704_164_640));
    fixture.initial = snapshot(&fixture.root);
    for source in ["Get-ChildItem", "gci", "Get-ChildItem -Force"] {
        fixture.paired_captured_cli("native-only", source, &listing);
    }
    fixture.paired_captured_cli("native-only", "gci", &fixture.root.join("work"));
}

#[test]
fn unicode_directory_names_and_display_match_pinned_pwsh_without_normalization() {
    let mut fixture = Fixture::new("unicode-directory");
    let listing = fixture.root.join("listing");
    for name in [
        "café.txt".to_owned(),
        "cafe\u{301}.txt".to_owned(),
        "漢字.txt".to_owned(),
        "🦀.txt".to_owned(),
        "AB.txt".to_owned(),
        "ＡＢ.txt".to_owned(),
        "かな.txt".to_owned(),
        "カナ.txt".to_owned(),
        "ｶﾅ.txt".to_owned(),
    ] {
        File::options()
            .create_new(true)
            .write(true)
            .open(listing.join(name))
            .unwrap()
            .write_all(b"unicode")
            .unwrap();
    }
    fs::create_dir(listing.join("資料")).unwrap();
    fixture.fixed_modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_704_164_640));
    fixture.initial = snapshot(&fixture.root);
    for source in [
        "Get-ChildItem -Name",
        "gci",
        "Get-ChildItem -File | Select-Object Name,Length",
    ] {
        fixture.paired_captured_cli("native-only", source, &listing);
    }
    for name in [
        format!("{}x.txt", "界".repeat(32)),
        format!("{}xy.txt", "界".repeat(32)),
        format!("{}x.txt", "🦀".repeat(32)),
        format!("{}xy.txt", "🦀".repeat(32)),
    ] {
        File::options()
            .create_new(true)
            .write(true)
            .open(listing.join(name))
            .unwrap()
            .write_all(b"unicode")
            .unwrap();
    }
    fixture.initial = snapshot(&fixture.root);
    for source in [
        "gci",
        "Get-ChildItem -File | Select-Object Name,Length",
        "Get-ChildItem > '..\\unicode-table.txt'",
    ] {
        fixture.paired_captured_cli("native-only", source, &listing);
    }
}

#[test]
fn directory_ascii_collation_profile_is_exact_or_rejected_before_output() {
    let source = "'before-listing'; Get-ChildItem 'listing' -Name";
    for outside_profile in [None, Some("a b.txt"), Some("a'b.txt")] {
        let mut fixture = Fixture::new("ascii-name-profile");
        for name in ["a-b.txt", "ab.txt", "a_b.txt", "a.b.txt", "A.txt", "b.txt"]
            .into_iter()
            .chain(outside_profile)
        {
            fs::write(fixture.root.join("listing").join(name), b"fixture").unwrap();
        }
        fixture.initial = snapshot(&fixture.root);
        let route = explain(&fixture, "auto", source);
        assert_eq!(snapshot(&fixture.root), fixture.initial);
        match route["mode"].as_str() {
            Some("native") => fixture.paired_cli("native-only", source),
            Some("fallback") => {
                let reason = route["reason"]
                    .as_str()
                    .expect("Missing profile gate reason");
                assert!(!reason.is_empty());
                eprintln!("GCI ASCII profile {outside_profile:?}: {reason}");
                assert!(plan(source, &fixture.context()).is_err());
                fixture.reset();
                let rejected = fixture.cli("native-only", source).output().unwrap();
                assert!(!rejected.status.success(), "Native-only silently delegated");
                assert!(
                    rejected.stdout.is_empty(),
                    "Profile rejection occurred after partial output: {outside_profile:?}"
                );
                assert_eq!(
                    snapshot(&fixture.root),
                    fixture.initial,
                    "Profile rejection changed the filesystem"
                );
            }
            other => panic!("Unexpected GCI profile route: {other:?}"),
        }
        fixture.paired_cli("auto", source);
    }
}

#[test]
fn content_pull_source_matches_pwsh_with_bounded_prefix_and_decoding() {
    let mut fixture = Fixture::new("content-pull-source");
    let text = "\r\nalpha\rbeta\n\n雪🦀\r\n\u{feff}end";
    let mut large = b"\r\nfirst\r\n".to_vec();
    large.resize(256 * 1024, b'x');
    let mut utf8_bom = vec![0xef, 0xbb, 0xbf];
    utf8_bom.extend_from_slice(text.as_bytes());
    let mut utf16_le = vec![0xff, 0xfe];
    let mut utf16_be = vec![0xfe, 0xff];
    for unit in text.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
        utf16_be.extend_from_slice(&unit.to_be_bytes());
    }
    let unicode_no_bom = utf16_le[2..].to_vec();
    let mut boundary_le = vec![0xff, 0xfe];
    let mut boundary_be = vec![0xfe, 0xff];
    for unit in format!("{}🦀\r\nnext", "a".repeat(4094)).encode_utf16() {
        boundary_le.extend_from_slice(&unit.to_le_bytes());
        boundary_be.extend_from_slice(&unit.to_be_bytes());
    }
    let boundary = format!("{}雪🦀\r\nnext\rlast\n", "a".repeat(8190));
    let mut invalid_tail = b"first\r\n".to_vec();
    invalid_tail.resize(32 * 1024, 0xff);
    for (name, bytes) in [
        ("large.txt", large),
        ("text.txt", text.as_bytes().to_vec()),
        ("utf8-bom.txt", utf8_bom),
        ("utf16-le.txt", utf16_le),
        ("utf16-be.txt", utf16_be),
        ("unicode-no-bom.txt", unicode_no_bom),
        ("boundary.txt", boundary.into_bytes()),
        ("boundary-le.txt", boundary_le),
        ("boundary-be.txt", boundary_be),
        ("invalid-tail.txt", invalid_tail),
        ("alias.txt", b"truncated before source opens\n".to_vec()),
    ] {
        fixture.initial.insert(PathBuf::from(name), Some(bytes));
    }
    for source in [
        "Get-Content 'large.txt' | Where-Object { $_ } | ForEach-Object { $_ } | Select-Object -First 1; $?",
        "Get-Content 'large.txt' -TotalCount 1; $?",
        "Get-Content 'large.txt' -TotalCount 0; $?; 'done'",
        "Get-Content 'invalid-tail.txt' | Select-Object -First 1; $?",
        "Get-Content -LiteralPath 'text.txt','never-opened.txt' | Select-Object -First 1; $?",
        "Get-Content -LiteralPath 'text.txt','listing' | Select-Object -First 1; $?",
        "Get-Content -LiteralPath 'text.txt','never-opened.txt' -TotalCount 0; $?",
        "Get-Content 'not-found.txt' 2> 'missing.txt'; $?; Get-Content 'missing.txt' -Raw",
        "Get-Content -LiteralPath 'text.txt','never-opened.txt' | Select-Object -First 1 2> 'last.txt'; $?; Get-Content 'last.txt' -Raw",
        "Get-Content 'text.txt' | ForEach-Object { $_; Write-Error 'catalog boom' -ErrorAction Stop }; 'not-run'",
        "Get-Content 'text.txt'",
        "Get-Content 'utf8-bom.txt' | ForEach-Object { $_ }",
        "Get-Content 'utf16-le.txt' | Where-Object { $_ } | ForEach-Object { $_ }",
        "Get-Content 'utf16-be.txt' | ForEach-Object { $_ }",
        "Get-Content 'unicode-no-bom.txt' -Encoding Unicode | ForEach-Object { $_ }",
        "Get-Content 'utf8-bom.txt' -Encoding Unicode | ForEach-Object { $_ }",
        "Get-Content 'text.txt','utf8-bom.txt' -TotalCount 2 | ForEach-Object { $_ }",
        "Get-Content 'text.txt' | Select-Object -First 3 > 'prefix.txt'; Get-Content 'prefix.txt' -Raw",
        "Get-Content 'alias.txt' > 'alias.txt'; $?",
    ] {
        fixture.paired_native_with_limits(
            source,
            native_pwsh::Limits { max_output_bytes: 16 * 1024, ..native_pwsh::Limits::default() },
        );
    }
    fixture.paired_native("Get-Content 'boundary.txt' | ForEach-Object { $_ }");
    fixture.paired_native("Get-Content 'boundary-le.txt' | ForEach-Object { $_ }");
    fixture.paired_native("Get-Content 'boundary-be.txt' | ForEach-Object { $_ }");
}

#[test]
fn content_raw_append_and_source_redirection_match_real_pwsh_bytes() {
    let fixture = Fixture::new("content");
    for source in [
        "Set-Content 'content.txt' -Value '雪'; Add-Content 'content.txt' -Value 'café'; Get-Content 'content.txt'; Get-Content 'content.txt' -Raw",
        "'雪' > 'redirect.txt'; 'café' >> 'redirect.txt'; Get-Content 'redirect.txt' -Raw",
    ] {
        fixture.paired_native(source);
    }
}

#[test]
fn explicit_exit_preserves_prior_effects_and_prevents_later_effects() {
    let fixture = Fixture::new("exit");
    let source = "'before' > 'before.txt'; '雪'; exit 23; 'after' > 'after.txt'";
    fixture.paired_native(source);
    fixture.paired_cli("native-only", source);
}

#[test]
fn native_nonterminating_and_stopping_errors_match_captured_pwsh() {
    let fixture = Fixture::new("error-status");
    for source in [
        "Write-Error 'boom'",
        "Write-Error 'boom'; $?; 'continued'",
        "Write-Error 'boom' 2>$null; $?; 'continued'",
        "Write-Error 'boom' -EA Stop; 'unreachable'",
        "Write-Error 'boom' -EA Stop 2>$null; 'unreachable'",
        "Write-Error 'boom'; $?; exit 23",
        "$r = Write-Error 'boom' 2>$null; $?; $null -eq $r",
        "$r = Write-Error 'boom' -EA Stop 2>&1; 'unreachable'",
    ] {
        fixture.paired_captured_cli("native-only", source, &fixture.root);
    }
}

#[test]
fn native_error_records_preserve_explicit_and_default_destinations() {
    let fixture = Fixture::new("error-destinations");
    let sources = [
        "Write-Error 'boom' 2>&1",
        "$r = Write-Error 'boom' 2>&1; $r",
        "$r = Write-Error 'boom' 2>&1; Write-Output $r",
        "$r = Write-Error 'boom' 2>&1; $r 2>&1",
        "$r = Write-Error 'boom' 2>&1; $r > 'error-record.txt'",
        "$r = Write-Error 'boom' 2>&1; $r 2>$null",
        "$r = Write-Error 'boom' 2>&1; $r 2> 'error-record-stderr.txt'",
        "$r = Write-Error 'boom' 2>&1; $?; \"$r\"; $r",
    ];
    // Capture every separate-handle oracle result before a native mismatch can stop the matrix.
    let references: Vec<_> = sources
        .iter()
        .map(|source| (source, fixture.captured_reference(source, &fixture.root)))
        .collect();
    for (source, (reference, expected_files)) in references {
        fixture.reset();
        let actual = inherited_terminal_environment(fixture.cli("native-only", source))
            .output()
            .unwrap();
        assert_output(source, &actual, &reference);
        assert_file_effects(source, &fixture.root, &expected_files);
    }
}

#[test]
fn native_child_status_and_explicit_last_exit_code_match_pwsh() {
    let mut fixture = Fixture::new("native-status");
    let executable = PathBuf::from(
        std::env::var_os("SystemRoot").expect("SystemRoot is required for the native exit fixture"),
    )
    .join("System32")
    .join("where.exe");
    assert!(executable.is_file(), "The Windows native helper must exist");
    let missing = "guaranteed-missing-command.exe";
    assert!(!fixture.root.join(missing).exists());
    assert!(!fixture.root.join("work").join(missing).exists());
    fixture
        .startup_environment
        .insert("PATH".into(), fixture.root.join("work").into_os_string());
    let invocation = format!(
        "& '{}' /q '{}'",
        executable.to_str().unwrap().replace('\'', "''"),
        missing
    );
    for tail in [
        "",
        "; $LASTEXITCODE",
        "; $?; $LASTEXITCODE",
        "; exit $LASTEXITCODE",
        "; if ($?) { exit 99 } else { exit 23 }",
    ] {
        fixture.paired_captured_cli("native-only", &format!("{invocation}{tail}"), &fixture.root);
    }
}

#[test]
fn thrown_exception_is_explicitly_fallback_and_matches_captured_pwsh() {
    let fixture = Fixture::new("fallback-throw");
    let source = "'before'; throw 'boom'; 'unreachable'";
    assert_eq!(explain(&fixture, "auto", source)["mode"], "fallback");
    fixture.reset();
    let rejected = fixture.cli("native-only", source).output().unwrap();
    assert!(!rejected.status.success());
    assert!(
        rejected.stdout.is_empty(),
        "Native-only executed a fallback exception"
    );
    assert_eq!(snapshot(&fixture.root), fixture.initial);
    fixture.paired_captured_cli("auto", source, &fixture.root);
}

#[test]
fn cli_native_routing_and_explain_do_not_execute_source() {
    let fixture = Fixture::new("explain");
    let source = "'native' >> 'trace.txt'; '雪'";
    let initial = snapshot(&fixture.root);
    let route = explain(&fixture, "auto", source);
    assert_eq!(route["mode"], "native");
    assert_eq!(route["execution"], false);
    assert_eq!(snapshot(&fixture.root), initial, "Explain executed source");
    fixture.paired_cli("native-only", source);
    fixture.paired_cli("auto", source);

    let unsupported = "'not executed' >> 'trace.txt'; [int]::Parse('7')";
    fixture.reset();
    let route = explain(&fixture, "auto", unsupported);
    assert_eq!(route["mode"], "fallback");
    assert_eq!(route["execution"], false);
    assert!(route["reason"]
        .as_str()
        .is_some_and(|reason| !reason.is_empty()));
    assert_eq!(snapshot(&fixture.root), fixture.initial);

    fixture.reset();
    let mut no_host = fixture.command(Path::new(env!("CARGO_BIN_EXE_native-pwsh")));
    no_host
        .args(["--mode", "auto", "--fallback-pwsh"])
        .arg(fixture.root.join("does-not-exist.exe"))
        .args(["--explain", "-nop", "-noni", "-Command", unsupported]);
    let output = no_host.output().unwrap();
    assert!(
        output.status.success(),
        "Explain must not launch or resolve pwsh"
    );
    assert_eq!(snapshot(&fixture.root), fixture.initial);
}

#[test]
fn unsupported_later_and_nested_source_falls_back_once_before_any_effect() {
    let fixture = Fixture::new("atomic-fallback");
    for source in [
        "'once' >> 'trace.txt'; 'visible'; [int]::Parse('7')",
        "'once' >> 'trace.txt'; if ($true) { [int]::Parse('7') }",
        "'once' >> 'trace.txt'; if ($false) { [int]::Parse('7') }; 'done'",
        "$env:NATIVE_PWSH_CONFORMANCE_STATE = $env:NATIVE_PWSH_CONFORMANCE_STATE + '-changed'; Set-Location 'work'; 'once' >> 'trace.txt'; [int]::Parse('7'); $env:NATIVE_PWSH_CONFORMANCE_STATE; $env:NATIVE_PWSH_CONFORMANCE_INPUT; $null -eq $env:NATIVE_PWSH_CONFORMANCE_EMPTY; $env:NATIVE_PWSH_CONFORMANCE_EMPTY -eq ''",
    ] {
        fixture.reset();
        let route = explain(&fixture, "auto", source);
        assert_eq!(route["mode"], "fallback", "Entire source must be preflighted");
        assert_eq!(snapshot(&fixture.root), fixture.initial);
        fixture.reset();
        let rejected = fixture.cli("native-only", source).output().unwrap();
        assert!(!rejected.status.success(), "Native-only silently delegated source");
        assert!(rejected.stdout.is_empty(), "Partial native output before rejection");
        assert_eq!(snapshot(&fixture.root), fixture.initial, "Partial source effects");
        assert!(plan(source, &fixture.context()).is_err());
        fixture.paired_cli("auto", source);
    }
}

fn with_input(mut command: Command, input: &[u8]) -> Output {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let result = child.stdin.take().unwrap().write_all(input);
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        panic!("Could not supply fixture stdin: {error}");
    }
    child.wait_with_output().unwrap()
}

fn caller_redirected(
    mut command: Command,
    root: &Path,
    source: &str,
    merge_error: bool,
) -> (i32, Vec<u8>, Vec<u8>) {
    let mut stdout = File::create(root.join("caller-stdout.txt")).unwrap();
    let mut stderr = File::create(root.join("caller-stderr.txt")).unwrap();
    stdout.write_all(b"prefix:").unwrap();
    stderr.write_all(b"error-prefix:").unwrap();
    command
        .stdin(File::open(root.join("stdin.txt")).unwrap())
        .stdout(stdout.try_clone().unwrap())
        .stderr(if merge_error {
            stdout.try_clone().unwrap()
        } else {
            stderr.try_clone().unwrap()
        });
    let status = command.status().unwrap();
    stdout.write_all(b":suffix").unwrap();
    stderr.write_all(b":error-suffix").unwrap();
    drop((stdout, stderr));
    assert!(status.code().is_some(), "No process exit code: {source}");
    (
        status.code().unwrap(),
        fs::read(root.join("caller-stdout.txt")).unwrap(),
        fs::read(root.join("caller-stderr.txt")).unwrap(),
    )
}

#[test]
fn native_and_fallback_preserve_stdin_and_caller_open_output_handles() {
    let fixture = Fixture::new("stdio");
    let source = "[Console]::Out.Write([Console]::In.ReadToEnd()); [Console]::Error.Write('error-雪'); exit 17";
    let input = "first\r\n雪-café\r\nlast".as_bytes();
    assert_eq!(explain(&fixture, "auto", source)["mode"], "fallback");
    fixture.reset();
    let reference = with_input(fixture.reference(source), input);
    fixture.reset();
    let actual = with_input(fixture.cli("auto", source), input);
    assert_output(source, &actual, &reference);
    for (mode, source) in [("native-only", "'雪'; exit 17"), ("auto", source)] {
        for merge_error in [false, true] {
            fixture.reset();
            fs::write(fixture.root.join("stdin.txt"), input).unwrap();
            let reference = caller_redirected(
                fixture.reference(source),
                &fixture.root,
                source,
                merge_error,
            );
            let expected_files = snapshot(&fixture.root);
            fixture.reset();
            fs::write(fixture.root.join("stdin.txt"), input).unwrap();
            let actual = caller_redirected(
                fixture.cli(mode, source),
                &fixture.root,
                source,
                merge_error,
            );
            assert_eq!(actual, reference, "Caller redirection changed handles");
            assert_eq!(snapshot(&fixture.root), expected_files);
        }
    }
}
