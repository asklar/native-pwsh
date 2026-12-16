// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use rustyline::completion::Pair;

pub(super) enum Command {
    Animate(Option<bool>),
    List,
}

const COMMANDS: &[(&str, &str)] = &[("/animate", "Configure persistent prompt animation")];
const ARGUMENTS: &[(&str, &str)] = &[
    ("on", "Enable and remember prompt animation"),
    ("off", "Disable and remember prompt animation"),
    ("", "Show the saved animation preference"),
];

pub(super) struct Hint {
    display: String,
    pub completion: Option<String>,
}

impl rustyline::hint::Hint for Hint {
    fn display(&self) -> &str {
        &self.display
    }

    fn completion(&self) -> Option<&str> {
        self.completion.as_deref()
    }
}

fn literal(line: &str) -> bool {
    !line.contains([
        '\r', '\n', ';', '|', '&', '\'', '"', '`', '$', '#', '(', ')', '{', '}', '<', '>',
    ])
}

pub(super) fn parse(line: &str) -> Option<Result<Command, &'static str>> {
    if !literal(line) {
        return None;
    }
    let words: Vec<_> = line.split_whitespace().collect();
    Some(match words.first().copied()? {
        "/animate" => match words.as_slice() {
            [_] => Ok(Command::Animate(None)),
            [_, "on"] => Ok(Command::Animate(Some(true))),
            [_, "off"] => Ok(Command::Animate(Some(false))),
            _ => Err("Usage: /animate [on|off]"),
        },
        "/" => match words.as_slice() {
            [_] => Ok(Command::List),
            _ => Err("Usage: /"),
        },
        _ => return None,
    })
}

pub(super) fn run(
    command: Command,
    settings: &mut super::settings::Settings,
) -> Result<String, String> {
    match command {
        Command::List => Ok(COMMANDS
            .iter()
            .map(|(name, description)| format!("{name}  {description}"))
            .collect::<Vec<_>>()
            .join("\n")),
        Command::Animate(value) => {
            if let Some(value) = value {
                settings.set_animation(value)?;
            }
            Ok(format!(
                "Animation: {}{}",
                if settings.animate { "on" } else { "off" },
                if value.is_some() { " (saved)." } else { "." }
            ))
        }
    }
}

struct CompletionContext<'a> {
    start: usize,
    prefix: &'a str,
    candidates: &'static [(&'static str, &'static str)],
    arguments: bool,
}

fn choices(line: &str, position: usize) -> Option<CompletionContext<'_>> {
    if position != line.len() || !literal(line) {
        return None;
    }
    let leading = line.len() - line.trim_start().len();
    let text = &line[leading..];
    let split = text.find(char::is_whitespace);
    let (start, prefix, candidates, arguments) = if text == "/animate" {
        (position, "", ARGUMENTS, true)
    } else if let Some(split) = split {
        if &text[..split] != "/animate" {
            return None;
        }
        let rest = &text[split..];
        let whitespace = rest.len() - rest.trim_start().len();
        let prefix = &rest[whitespace..];
        if prefix.contains(char::is_whitespace) {
            return None;
        }
        (leading + split + whitespace, prefix, ARGUMENTS, true)
    } else {
        (leading, text, COMMANDS, false)
    };
    if !text.starts_with('/') {
        return None;
    }
    Some(CompletionContext {
        start,
        prefix,
        candidates,
        arguments,
    })
}

pub(super) fn complete(line: &str, position: usize) -> Option<(usize, Vec<Pair>)> {
    let CompletionContext {
        start,
        prefix,
        candidates,
        arguments,
    } = choices(line, position)?;
    let separator =
        if arguments && line.trim() == "/animate" && !line.ends_with(char::is_whitespace) {
            " "
        } else {
            ""
        };
    let choices: Vec<_> = candidates
        .iter()
        .filter(|(value, _)| value.starts_with(prefix))
        .map(|(value, description)| Pair {
            display: format!(
                "{}  {description}",
                if value.is_empty() {
                    "(no argument)"
                } else {
                    value
                }
            ),
            replacement: if value.is_empty() {
                String::new()
            } else {
                format!("{separator}{value}")
            },
        })
        .collect();
    (!choices.is_empty()).then_some((start, choices))
}

pub(super) fn hint(line: &str, position: usize) -> Option<Hint> {
    let (start, choices) = complete(line, position)?;
    let suffix = choices.first()?.replacement.strip_prefix(&line[start..])?;
    let completion = (!suffix.is_empty()).then(|| suffix.to_owned());
    let mut display = String::new();
    if !matches!(line.trim(), "/" | "/animate") {
        display.push_str(suffix);
    }
    for choice in choices {
        display.push_str("\n  ");
        display.push_str(&choice.display);
    }
    Some(Hint {
        display,
        completion,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_are_only_recognized_as_standalone_unquoted_submissions() {
        assert!(matches!(
            parse(" /animate on "),
            Some(Ok(Command::Animate(Some(true))))
        ));
        assert!(matches!(
            parse("/animate off"),
            Some(Ok(Command::Animate(Some(false))))
        ));
        assert!(matches!(
            parse("/animate"),
            Some(Ok(Command::Animate(None)))
        ));
        assert!(matches!(parse("/"), Some(Ok(Command::List))));
        assert!(matches!(parse("/animate maybe"), Some(Err(_))));
        for source in [
            "'/animate on'",
            "/animate on | gc x",
            "/animate on; 1",
            "Write-Output /animate",
            "/animate on\n1",
            "& /animate",
            "/absolute/file",
            "/unknown",
            "/help",
        ] {
            assert!(parse(source).is_none(), "{source}");
            assert!(hint(source, source.len()).is_none(), "{source}");
        }
    }

    #[test]
    fn suggestions_follow_the_typed_command_and_argument_and_preserve_leading_space() {
        assert_eq!(hint("/ani", 4).unwrap().completion.as_deref(), Some("mate"));
        assert_eq!(
            hint("/animate", 8).unwrap().completion.as_deref(),
            Some(" on")
        );
        assert_eq!(
            hint("/animate ", 9).unwrap().completion.as_deref(),
            Some("on")
        );
        assert_eq!(
            hint("/animate of", 11).unwrap().completion.as_deref(),
            Some("f")
        );
        assert!(hint("/animate off", 12).unwrap().completion.is_none());
        assert!(hint("/ani", 2).is_none());
        let (start, choices) = complete("  /animate o", 12).unwrap();
        assert_eq!(start, 11);
        assert_eq!(
            choices
                .iter()
                .map(|value| value.replacement.as_str())
                .collect::<Vec<_>>(),
            ["on", "off"]
        );
        let help = hint("/", 1).unwrap();
        assert_eq!(
            help.display,
            "\n  /animate  Configure persistent prompt animation"
        );
        assert!(!help.display.contains("/help"));
        let arguments = hint("/animate", 8).unwrap();
        for description in ["on  Enable", "off  Disable", "(no argument)  Show"] {
            assert!(arguments.display.contains(description), "{description}");
        }
        assert_eq!(arguments.completion.as_deref(), Some(" on"));
    }
}
