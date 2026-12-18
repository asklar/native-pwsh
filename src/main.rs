// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use native_pwsh::*;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;

mod repl;

struct StandardOutput;
impl Output for StandardOutput {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        match stream {
            Stream::Output => {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(bytes)?;
                stdout.flush()?;
            }
            Stream::Error => {
                let mut stderr = std::io::stderr().lock();
                stderr.write_all(bytes)?;
                stderr.flush()?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Options {
    version: bool,
    native_only: bool,
    explain: bool,
    source: Option<String>,
    file: Option<(String, Vec<OsString>)>,
    fallback: Option<PathBuf>,
    pwsh_arguments: Vec<OsString>,
    invocation_reason: Option<String>,
    repl_candidate: bool,
    no_logo: bool,
}

fn switch_key(argument: &std::ffi::OsStr) -> Option<String> {
    let argument = argument.to_str()?.trim();
    let key = argument
        .strip_prefix('-')
        .map(|key| key.strip_prefix('-').unwrap_or(key))
        .or_else(|| argument.strip_prefix('/'))?;
    Some(key.to_ascii_lowercase())
}

fn matches_switch(key: &str, name: &str, minimum: usize) -> bool {
    key.len() >= minimum && name.starts_with(key)
}

fn options(arguments: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let mut arguments = arguments;
    let mut options = Options::default();
    let mut mode_seen = false;
    let mut pwsh_arguments = Vec::new();
    let mut no_profile = false;
    let mut noninteractive = false;
    let mut argument_seen = false;
    while let Some(argument) = arguments.next() {
        if argument.to_str().is_some_and(|value| {
            value.eq_ignore_ascii_case("-version") || value.eq_ignore_ascii_case("--version")
        }) {
            if argument_seen || arguments.next().is_some() {
                return Err("-Version and --version must be used alone".into());
            }
            return Ok(Options {
                version: true,
                ..Options::default()
            });
        }
        argument_seen = true;
        let key = switch_key(&argument);
        match key.as_deref() {
            Some("mode") if !mode_seen => {
                mode_seen = true;
                options.native_only = match arguments.next().as_deref().and_then(|v| v.to_str()) {
                    Some("auto") => false,
                    Some("native-only") => true,
                    _ => return Err("--mode must be auto or native-only".into()),
                };
            }
            Some("fallback-pwsh") if options.fallback.is_none() => {
                let path = PathBuf::from(
                    arguments
                        .next()
                        .ok_or("--fallback-pwsh requires an absolute path")?,
                );
                if !path.is_absolute() {
                    return Err("--fallback-pwsh requires an absolute path".into());
                }
                options.fallback = Some(path);
            }
            Some("explain") if !options.explain => options.explain = true,
            Some("mode" | "fallback-pwsh" | "explain") => {
                return Err("repeated native option".into());
            }
            Some(key)
                if matches_switch(key, "noprofile", 3)
                    || matches_switch(key, "nologo", 3)
                    || matches_switch(key, "noninteractive", 4) =>
            {
                no_profile |= matches_switch(key, "noprofile", 3);
                noninteractive |= matches_switch(key, "noninteractive", 4);
                options.no_logo |= matches_switch(key, "nologo", 3);
                pwsh_arguments.push(argument);
            }
            Some(key) if matches_switch(key, "command", 1) => {
                pwsh_arguments.push(argument);
                let tail: Vec<OsString> = arguments.collect();
                if tail.is_empty() || tail[0] == "-" {
                    options.invocation_reason =
                        Some("missing command or stdin-source mode requires real pwsh".into());
                } else {
                    options.source = tail
                        .iter()
                        .map(|part| part.to_str())
                        .collect::<Option<Vec<_>>>()
                        .map(|parts| parts.join(" "));
                    if options.source.is_none() {
                        options.invocation_reason =
                            Some("non-Unicode command requires real pwsh".into());
                    }
                }
                pwsh_arguments.extend(tail);
                break;
            }
            Some(key) if matches_switch(key, "file", 1) => {
                pwsh_arguments.push(argument);
                let tail: Vec<OsString> = arguments.collect();
                if let Some(path) = tail
                    .first()
                    .and_then(|path| path.to_str())
                    .filter(|path| *path != "-")
                {
                    options.file = Some((path.into(), tail[1..].to_vec()));
                } else {
                    options.invocation_reason =
                        Some("missing or non-Unicode script file requires real pwsh".into());
                }
                pwsh_arguments.extend(tail);
                break;
            }
            _ => {
                options.invocation_reason =
                    Some("invocation option or mode requires real pwsh".into());
                pwsh_arguments.push(argument);
                pwsh_arguments.extend(arguments);
                break;
            }
        }
    }
    options.repl_candidate = options.invocation_reason.is_none()
        && options.source.is_none()
        && options.file.is_none()
        && !noninteractive;
    if options.invocation_reason.is_none() {
        options.invocation_reason = if options.source.is_none() && options.file.is_none() {
            Some("missing source or unsupported interactive invocation requires real pwsh".into())
        } else if !no_profile {
            Some("native execution requires -NoProfile; profiles require real pwsh".into())
        } else {
            None
        };
    }
    options.pwsh_arguments = pwsh_arguments;
    Ok(options)
}

fn explain_metadata(
    context: &Context,
    mode: &str,
    reason: Option<&str>,
    offset: Option<usize>,
) -> serde_json::Value {
    let executable = std::env::current_exe()
        .ok()
        .filter(|path| path.is_absolute());
    let binary = executable.as_ref().and_then(|path| path.metadata().ok());
    let modified = binary
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    serde_json::json!({
        "mode": mode,
        "reason": reason,
        "offset": offset,
        "execution": false,
        "executable": executable.as_ref().and_then(|path| path.to_str()),
        "cwd": context.cwd.to_str(),
        "debug_assertions": cfg!(debug_assertions),
        "package_version": env!("CARGO_PKG_VERSION"),
        "binary_bytes": binary.as_ref().map(std::fs::Metadata::len),
        "binary_modified_unix_ms": modified,
        "rendering": {
            "width": context.rendering.width,
            "ansi": context.rendering.ansi,
            "supported": context.rendering.supported,
        },
    })
}

fn run(options: Options) -> Result<i32, EngineError> {
    if options.version {
        writeln!(
            std::io::stdout().lock(),
            "native-pwsh {}",
            env!("CARGO_PKG_VERSION")
        )?;
        return Ok(0);
    }
    let _invocation = process::PhaseTimer::start("invocation");
    if options.repl_candidate && !options.explain && std::io::stdin().is_terminal() {
        return repl::run(options.no_logo);
    }
    let initialization = process::PhaseTimer::start("context");
    let mut context = Context::current()?;
    context.script_policy_host = options.fallback.clone();
    context.shell_filesystem_streaming = true;
    drop(initialization);
    let cancellation = process::PhaseTimer::start("console.install");
    #[cfg(windows)]
    let _console = native_pwsh::process::ConsoleCancellation::install(&context)?;
    drop(cancellation);
    let planning = process::PhaseTimer::start("plan");
    let planned = match (&options.invocation_reason, &options.source, &options.file) {
        (Some(reason), _, _) => Err(Unsupported::new(reason.clone())),
        (None, Some(source), _) => plan(source, &context),
        (None, None, Some((path, arguments))) => plan_file(path, arguments, &context),
        (None, None, None) => {
            unreachable!("command-line parser supplies source or a routing reason")
        }
    };
    drop(planning);
    if options.explain {
        let (mode, reason, offset) = match &planned {
            Ok(_) => ("native", None, None),
            Err(reason) => (
                if options.native_only {
                    "unsupported"
                } else {
                    "fallback"
                },
                Some(reason.reason.as_str()),
                reason.offset,
            ),
        };
        let metadata = explain_metadata(&context, mode, reason, offset);
        writeln!(std::io::stdout().lock(), "{metadata}")?;
        return Ok(if options.native_only && planned.is_err() {
            65
        } else {
            0
        });
    }
    let result = match planned {
        Ok(plan) => execute(plan, &mut context, &mut StandardOutput).map(|result| result.exit_code),
        Err(reason) if options.native_only => {
            eprintln!("Unsupported: {reason}");
            Ok(65)
        }
        Err(_) => native_pwsh::process::run_fallback_arguments(
            &options.pwsh_arguments,
            &context,
            options.fallback.as_deref(),
        ),
    };
    if context.check_cancelled().is_err() {
        Ok(130)
    } else {
        result
    }
}

fn main() {
    let code = match options(std::env::args_os().skip(1)) {
        Ok(options) => match run(options) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Err(error) => {
            eprintln!("{error}\nUsage: native-pwsh -Version|--version\n       native-pwsh [-mode auto|native-only] [-explain] [--fallback-pwsh <absolute path>] -NoProfile [-NoLogo] [-NonInteractive] -Command|-c <source ...>\n       native-pwsh [native options] -NoProfile [-NonInteractive] -File <script.ps1> [arguments ...]");
            64
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Options, String> {
        options(arguments.iter().map(std::ffi::OsString::from))
    }

    #[test]
    fn own_version_requires_an_exact_standalone_switch() {
        for flag in ["-Version", "--version", "-vErSiOn", "--VERSION"] {
            let parsed = parse(&[flag]).unwrap();
            assert!(parsed.version);
            assert!(!parsed.repl_candidate);
            assert!(parsed.source.is_none());
            for arguments in [
                vec!["-nop", flag],
                vec!["--explain", flag],
                vec!["--mode", "native-only", flag],
                vec![flag, "-c", "'never'"],
                vec![flag, flag],
            ] {
                assert!(parse(&arguments).is_err(), "{arguments:?}");
            }
        }
        for flag in ["-v", "-ver", "/Version", "---version", " -Version "] {
            assert!(!parse(&[flag]).unwrap().version, "{flag}");
        }
    }

    #[test]
    fn version_in_command_tail_is_source_not_a_host_option() {
        for flag in ["-c", "-Command", "--command"] {
            let parsed = parse(&["-nop", flag, "Write-Output", "-Version"]).unwrap();
            assert!(!parsed.version);
            assert_eq!(parsed.source.as_deref(), Some("Write-Output -Version"));
            assert!(parsed.invocation_reason.is_none());
        }
        let parsed = parse(&["-c", "-Version"]).unwrap();
        assert!(!parsed.version);
        assert!(parsed
            .invocation_reason
            .as_deref()
            .unwrap()
            .contains("profiles"));
    }

    #[test]
    fn only_source_free_interactive_invocations_can_enter_the_repl() {
        for arguments in [vec![], vec!["-nop", "-nol"], vec!["-mode", "native-only"]] {
            assert!(parse(&arguments).unwrap().repl_candidate, "{arguments:?}");
        }
        for arguments in [
            vec!["-noni"],
            vec!["-nop", "-c", "1"],
            vec!["-nop", "-c", "-"],
            vec!["-File", "script.ps1"],
            vec!["-EncodedCommand", "MQA="],
        ] {
            assert!(!parse(&arguments).unwrap().repl_candidate, "{arguments:?}");
        }
    }

    #[test]
    fn source_is_a_literal_even_if_it_looks_like_an_option() {
        let parsed = parse(&["-nop", "-Command", "--mode", "native-only"]).unwrap();
        assert_eq!(parsed.source.as_deref(), Some("--mode native-only"));
        assert!(!parsed.native_only);
        assert!(parsed.invocation_reason.is_none());
    }

    #[test]
    fn pwsh_command_and_common_switch_abbreviations_preserve_the_tail() {
        for flag in [
            "-Command",
            "-c",
            "-C",
            "-co",
            "-comman",
            "/c",
            "--c",
            "--command",
        ] {
            let arguments = ["-NoPro", "-nol", "-nonin", flag, "'ready';", "7"];
            let parsed = parse(&arguments).unwrap();
            assert_eq!(parsed.source.as_deref(), Some("'ready'; 7"));
            assert!(parsed.invocation_reason.is_none(), "{flag}");
            assert_eq!(
                parsed.pwsh_arguments,
                arguments.map(OsString::from),
                "{flag}"
            );
        }
    }

    #[test]
    fn native_options_are_not_consumed_after_pwsh_command() {
        let parsed = parse(&[
            "-mode",
            "native-only",
            "-explain",
            "-nop",
            "-c",
            "Write-Output",
            "-mode",
            "-explain",
        ])
        .unwrap();
        assert!(parsed.native_only);
        assert!(parsed.explain);
        assert_eq!(
            parsed.source.as_deref(),
            Some("Write-Output -mode -explain")
        );
        assert_eq!(
            parsed.pwsh_arguments,
            ["-nop", "-c", "Write-Output", "-mode", "-explain"].map(OsString::from)
        );
    }

    #[test]
    fn profiles_and_unsupported_invocation_modes_delegate_original_arguments() {
        for arguments in [
            vec!["-Command", "7"],
            vec!["-c", "7"],
            vec!["--command", "7"],
            vec!["-noni", "-c", "'ready'"],
            vec!["-noni", "-File", "script.ps1", "-mode", "value"],
            vec!["-nop", "-OutputFormat", "XML", "-c", "'ready'"],
            vec!["-nop", "-c", "-"],
            vec!["-nop", "-c"],
            vec!["-nop", "-EncodedCommand", "NwA="],
            vec!["-NoProfileLoadTime", "-c", "7"],
            vec!["-no", "-c", "7"],
            vec![],
        ] {
            let parsed = parse(&arguments).unwrap();
            assert!(parsed.invocation_reason.is_some(), "{arguments:?}");
            assert_eq!(
                parsed.pwsh_arguments,
                arguments.iter().map(OsString::from).collect::<Vec<_>>(),
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn common_switches_are_case_insensitive_and_may_repeat() {
        let parsed =
            parse(&["-NOP", "-NoProfile", "-NONI", "-noni", "-NOLOGO", "-c", "7"]).unwrap();
        assert!(parsed.invocation_reason.is_none());
        assert_eq!(parsed.source.as_deref(), Some("7"));
    }

    #[test]
    fn file_mode_preserves_argument_boundaries_and_stops_option_parsing() {
        let arguments = [
            "-nop",
            "-noni",
            "-File",
            "script.ps1",
            "-mode",
            "value with spaces",
            "-explain",
        ];
        let parsed = parse(&arguments).unwrap();
        assert!(parsed.invocation_reason.is_none());
        assert!(!parsed.explain);
        assert_eq!(
            parsed.file,
            Some((
                "script.ps1".into(),
                ["-mode", "value with spaces", "-explain"]
                    .map(OsString::from)
                    .to_vec()
            ))
        );
        assert_eq!(parsed.pwsh_arguments, arguments.map(OsString::from));
    }

    #[test]
    fn rejects_malformed_native_options_before_command() {
        for arguments in [
            vec!["--mode"],
            vec!["--mode", "invalid", "-Command", "1"],
            vec!["--mode", "auto", "--mode", "auto"],
            vec!["--fallback-pwsh"],
            vec!["--fallback-pwsh", "relative.exe", "-Command", "1"],
            vec!["--explain", "--explain", "-Command", "1"],
        ] {
            assert!(parse(&arguments).is_err(), "{arguments:?}");
        }
    }

    #[test]
    fn command_spelling_never_changes_tail_or_profile_semantics() {
        for flag in ["-Command", "-c", "--command"] {
            let tail = ["1;", "--mode", "invalid", "--explain", flag, "2"];
            let mut arguments = vec!["-nop", flag];
            arguments.extend(tail);
            let parsed = parse(&arguments).unwrap();
            assert_eq!(parsed.source, Some(tail.join(" ")));
            assert!(!parsed.native_only);
            assert!(!parsed.explain);
            assert!(parsed.invocation_reason.is_none());
            assert_eq!(
                parsed.pwsh_arguments,
                arguments
                    .into_iter()
                    .map(OsString::from)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn explain_uses_context_cwd_and_preserves_classification_fields() {
        let mut context = Context::current().unwrap();
        context.cwd = context.cwd.join("not-the-process-cwd");
        let metadata = explain_metadata(&context, "fallback", Some("unsupported syntax"), Some(7));
        assert_eq!(metadata["cwd"], context.cwd.to_str().unwrap());
        assert_eq!(
            metadata["executable"],
            std::env::current_exe().unwrap().to_str().unwrap()
        );
        assert_eq!(metadata["mode"], "fallback");
        assert_eq!(metadata["reason"], "unsupported syntax");
        assert_eq!(metadata["offset"], 7);
        assert_eq!(metadata["execution"], false);
    }

    #[test]
    fn explain_reports_the_injected_rendering_profile_without_recapturing_it() {
        let mut context = Context::current().unwrap();
        for profile in [
            RenderingProfile {
                width: 2048,
                ansi: true,
                supported: true,
            },
            RenderingProfile {
                width: 79,
                ansi: false,
                supported: false,
            },
        ] {
            context.rendering = profile;
            let metadata = explain_metadata(&context, "native", None, None);
            assert_eq!(metadata["rendering"]["width"], profile.width);
            assert_eq!(metadata["rendering"]["ansi"], profile.ansi);
            assert_eq!(metadata["rendering"]["supported"], profile.supported);
        }
    }
}
