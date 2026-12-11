// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use native_pwsh::*;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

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
    native_only: bool,
    explain: bool,
    source: Option<String>,
    fallback: Option<PathBuf>,
    pwsh_arguments: Option<Vec<OsString>>,
    invocation_reason: Option<String>,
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
    let mut legacy_command = false;
    while let Some(argument) = arguments.next() {
        let key = switch_key(&argument);
        match key.as_deref() {
            Some("command") if argument.to_str() == Some("--command") => {
                if options.source.is_some() {
                    return Err("repeated --command".into());
                }
                legacy_command = true;
                options.source = Some(
                    arguments
                        .next()
                        .ok_or("--command requires literal source")?
                        .into_string()
                        .map_err(|_| "source must be Unicode")?,
                );
            }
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
                pwsh_arguments.push(argument);
            }
            Some(key) if matches_switch(key, "command", 1) && !legacy_command => {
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
            _ if !legacy_command => {
                options.invocation_reason =
                    Some("invocation option or mode requires real pwsh".into());
                pwsh_arguments.push(argument);
                pwsh_arguments.extend(arguments);
                break;
            }
            _ => return Err("unknown or repeated argument".into()),
        }
    }
    if !legacy_command {
        if options.invocation_reason.is_none() {
            options.invocation_reason = if options.source.is_none() {
                Some("file or interactive invocation requires real pwsh".into())
            } else if !no_profile {
                Some("native execution requires -NoProfile; profiles require real pwsh".into())
            } else {
                None
            };
        }
        options.pwsh_arguments = Some(pwsh_arguments);
    }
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
    let mut context = Context::current()?;
    #[cfg(windows)]
    let _console = native_pwsh::process::ConsoleCancellation::install(&context)?;
    let planned = match (&options.invocation_reason, &options.source) {
        (Some(reason), _) => Err(Unsupported::new(reason.clone())),
        (None, Some(source)) => plan(source, &context),
        (None, None) => unreachable!("command-line parser supplies source or a routing reason"),
    };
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
        Err(_) => match &options.pwsh_arguments {
            Some(arguments) => native_pwsh::process::run_fallback_arguments(
                arguments,
                &context,
                options.fallback.as_deref(),
            ),
            None => native_pwsh::process::run_fallback(
                options.source.as_deref().expect("legacy command"),
                &context,
                options.fallback.as_deref(),
            ),
        },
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
            eprintln!("{error}\nUsage: native-pwsh [-mode auto|native-only] [-explain] [--fallback-pwsh <absolute path>] -NoProfile [-NoLogo] [-NonInteractive] -Command <source ...>\nLegacy clean invocation: native-pwsh [--mode auto|native-only] [--explain] --command <literal source>");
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
    fn source_is_a_literal_even_if_it_looks_like_an_option() {
        let parsed = parse(&["--command", "--mode"]).unwrap();
        assert_eq!(parsed.source.as_deref(), Some("--mode"));
        assert!(!parsed.native_only);
    }

    #[test]
    fn pwsh_command_and_common_switch_abbreviations_preserve_the_tail() {
        for flag in ["-Command", "-c", "-C", "-co", "-comman", "/c", "--c"] {
            let arguments = ["-NoPro", "-nol", "-nonin", flag, "'ready';", "7"];
            let parsed = parse(&arguments).unwrap();
            assert_eq!(parsed.source.as_deref(), Some("'ready'; 7"));
            assert!(parsed.invocation_reason.is_none(), "{flag}");
            assert_eq!(
                parsed.pwsh_arguments.unwrap(),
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
            parsed.pwsh_arguments.unwrap(),
            ["-nop", "-c", "Write-Output", "-mode", "-explain"].map(OsString::from)
        );
    }

    #[test]
    fn profiles_and_unsupported_invocation_modes_delegate_original_arguments() {
        for arguments in [
            vec!["-noni", "-c", "'ready'"],
            vec!["-nop", "-noni", "-File", "script.ps1", "-mode", "value"],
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
                parsed.pwsh_arguments.unwrap(),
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
    fn rejects_missing_duplicate_or_unknown_arguments() {
        for arguments in [
            vec!["--command"],
            vec!["--command", "1", "--command", "2"],
            vec!["--command", "1", "--mode", "invalid"],
            vec!["--command", "1", "--fallback-pwsh", "relative.exe"],
            vec!["--command", "1", "--explain", "--explain"],
        ] {
            assert!(parse(&arguments).is_err(), "{arguments:?}");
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
