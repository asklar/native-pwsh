// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use native_pwsh::{process, Context, EngineError, Session};
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::MemHistory;
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{Behavior, CompletionType, Config, Editor, Helper};
use std::io::Write;

struct ReplHelper {
    commands: Vec<String>,
    variables: Vec<String>,
    maximum: usize,
}

impl Helper for ReplHelper {}
impl Highlighter for ReplHelper {}
impl Hinter for ReplHelper {
    type Hint = String;
}

impl Completer for ReplHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        position: usize,
        _: &rustyline::Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let before = &line[..position];
        if let Some(start) = before.rfind('$') {
            let prefix = &before[start..];
            if !before[..start].contains(['\'', '`', '#'])
                && prefix.chars().all(|ch| {
                    ch == '$' || ch == ':' || ch == '_' || ch == '?' || ch.is_alphanumeric()
                })
            {
                let prefix = prefix.to_lowercase();
                return Ok((
                    start,
                    self.variables
                        .iter()
                        .filter(|name| name.to_lowercase().starts_with(&prefix))
                        .map(|name| Pair {
                            display: name.clone(),
                            replacement: name.clone(),
                        })
                        .collect(),
                ));
            }
        }
        let start = before
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace() || ";|{}".contains(*ch))
            .map_or(0, |(index, ch)| index + ch.len_utf8());
        let prefix = &before[start..];
        let command_position = before[..start]
            .trim_end()
            .chars()
            .last()
            .is_none_or(|ch| ";|{".contains(ch));
        if before.contains(['\'', '"', '`', '#'])
            || prefix.is_empty()
            || !command_position
            || !prefix
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        {
            return Ok((position, Vec::new()));
        }
        let prefix = prefix.to_ascii_lowercase();
        Ok((
            start,
            self.commands
                .iter()
                .filter(|name| name.to_ascii_lowercase().starts_with(&prefix))
                .map(|name| Pair {
                    display: name.clone(),
                    replacement: name.clone(),
                })
                .collect(),
        ))
    }
}

impl Validator for ReplHelper {
    fn validate(&self, context: &mut ValidationContext<'_>) -> rustyline::Result<ValidationResult> {
        let source = context.input();
        Ok(if source.len() > self.maximum {
            ValidationResult::Invalid(Some("interactive source limit exceeded".into()))
        } else if Session::needs_more_input(source) {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Valid(None)
        })
    }
}

fn editor_error(error: ReadlineError) -> EngineError {
    EngineError::new(format!("interactive input: {error}"))
}

struct InteractiveOutput<'a> {
    editor: &'a mut Editor<ReplHelper, MemHistory>,
}

impl native_pwsh::Output for InteractiveOutput<'_> {
    fn write(&mut self, stream: native_pwsh::Stream, bytes: &[u8]) -> Result<(), EngineError> {
        native_pwsh::Output::write(&mut super::StandardOutput, stream, bytes)
    }

    fn clear_host(&mut self) -> Result<(), EngineError> {
        self.editor.clear_screen().map_err(editor_error)
    }
}

pub(super) fn run(mut context: Context, no_logo: bool) -> Result<i32, EngineError> {
    context.clear_host = true;
    context.native_console = true;
    let mut session = Session::new(context);
    let config = Config::builder()
        .behavior(Behavior::PreferTerm)
        .max_history_size(100)
        .map_err(editor_error)?
        .completion_type(CompletionType::Circular)
        .bell_style(rustyline::config::BellStyle::None)
        .build();
    let mut editor = Editor::<ReplHelper, MemHistory>::with_config(config).map_err(editor_error)?;
    editor.set_helper(Some(ReplHelper {
        commands: Vec::new(),
        variables: Vec::new(),
        maximum: session.context.limits.max_source_bytes,
    }));
    if !no_logo {
        writeln!(
            std::io::stdout().lock(),
            "native-pwsh: native-only interactive session; no profiles or pwsh fallback."
        )?;
    }
    loop {
        session
            .context
            .cancelled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let helper = editor.helper_mut().unwrap();
        helper.commands = session.command_names().map(str::to_owned).collect();
        helper
            .commands
            .sort_by_key(|name| name.to_ascii_lowercase());
        helper
            .commands
            .dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        helper.variables = session
            .variable_names()
            .map(|name| format!("${name}"))
            .chain(
                session
                    .environment_names()
                    .map(|name| format!("$env:{name}")),
            )
            .collect();
        helper.variables.sort_by_key(|name| name.to_lowercase());
        helper
            .variables
            .dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        let prompt = format!("native-pwsh {}> ", session.context.cwd.display());
        let source = match editor.readline(prompt.as_str()) {
            Ok(source) => source,
            Err(ReadlineError::Interrupted) => {
                writeln!(std::io::stdout().lock(), "^C")?;
                continue;
            }
            Err(ReadlineError::Eof) => return Ok(0),
            Err(error) => return Err(editor_error(error)),
        };
        if source.trim().is_empty() {
            continue;
        }
        if source.len() <= 16 * 1024 {
            editor
                .add_history_entry(source.as_str())
                .map_err(editor_error)?;
        }
        // The editor owns Ctrl+C and console modes only while reading input.
        // Execution uses the existing cancellation/job lifecycle instead.
        #[cfg(windows)]
        let _console = process::ConsoleCancellation::install(&session.context)?;
        match session.execute(
            &source,
            &mut InteractiveOutput {
                editor: &mut editor,
            },
        ) {
            Ok(result) if result.exited => return Ok(result.completion.exit_code),
            Ok(_) => {}
            Err(error) => eprintln!("{error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_completes_command_tokens_without_rewriting_arguments_or_quotes() {
        let helper = ReplHelper {
            commands: vec!["Get-Content".into(), "Get-ChildItem".into(), "greet".into()],
            variables: vec!["$local".into(), "$env:NATIVE_TEST".into()],
            maximum: 1024,
        };
        let history = MemHistory::new();
        let context = rustyline::Context::new(&history);
        let (start, choices) = helper.complete("Get-Con", 7, &context).unwrap();
        assert_eq!(start, 0);
        assert_eq!(choices[0].replacement, "Get-Content");
        let (start, choices) = helper.complete("1 | Get-Con", 11, &context).unwrap();
        assert_eq!(start, 4);
        assert_eq!(choices[0].replacement, "Get-Content");
        for line in [
            "Write-Output Get-Con",
            "'Get-Con",
            "\"Get-Con",
            "",
            "'text; Get-Con",
            "\"text | Get-Con",
            "# ignored; Get-Con",
        ] {
            assert!(
                helper
                    .complete(line, line.len(), &context)
                    .unwrap()
                    .1
                    .is_empty(),
                "{line}"
            );
        }
        assert_eq!(
            helper.complete("gre", 3, &context).unwrap().1[0].replacement,
            "greet"
        );
        assert_eq!(
            helper.complete("$lo", 3, &context).unwrap().1[0].replacement,
            "$local"
        );
        assert_eq!(
            helper.complete("$env:NAT", 8, &context).unwrap().1[0].replacement,
            "$env:NATIVE_TEST"
        );
        assert!(helper.complete("'$lo", 4, &context).unwrap().1.is_empty());
    }
}
