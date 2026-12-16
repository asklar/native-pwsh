// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use rustyline::completion::Pair;
use std::path::Path;

struct Token {
    start: usize,
    text: String,
    quote: Option<char>,
    command: bool,
}

// This only recognizes literal token boundaries, never evaluates entered source.
fn token(before: &str) -> Option<Token> {
    let mut start = 0;
    let mut text = String::new();
    let mut quote = None;
    let mut quoted = None;
    let mut command = true;
    let mut chars = before.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') if chars.peek().is_some_and(|(_, next)| *next == '\'') => {
                chars.next();
                text.push('\'');
            }
            (Some(current), ch) if current == ch => quote = None,
            (Some('\''), ch) => text.push(ch),
            (_, '`' | '$' | '(' | ')' | '@') => return None,
            (Some('"'), ch) => text.push(ch),
            (None, '\'' | '"') if text.is_empty() && quoted.is_none() => {
                quote = Some(ch);
                quoted = Some(ch);
            }
            (None, '\'' | '"') => return None,
            (None, '#') => return None,
            (None, ch) if ch.is_whitespace() || ";|{}&".contains(ch) => {
                if !text.is_empty() || quoted.is_some() {
                    command = false;
                }
                if ";|{&".contains(ch) {
                    command = true;
                }
                start = index + ch.len_utf8();
                text.clear();
                quoted = None;
            }
            (None, '<' | '>' | ',' | '=') => return None,
            (_, ch) => text.push(ch),
        }
    }
    Some(Token {
        start,
        text,
        quote: quoted,
        command,
    })
}

pub(super) fn complete(
    cwd: &Path,
    commands: &[String],
    line: &str,
    position: usize,
) -> rustyline::Result<(usize, Vec<Pair>)> {
    let Some(before) = line.get(..position) else {
        return Ok((position, Vec::new()));
    };
    let Some(token) = token(before) else {
        return Ok((position, Vec::new()));
    };
    let prefix = &token.text;
    let explicit_path = prefix.starts_with('.') || prefix.contains(['/', '\\', ':']);
    let mut choices = Vec::new();
    if token.command && token.quote.is_none() && !explicit_path {
        if prefix.is_empty() {
            return Ok((position, choices));
        }
        choices.extend(
            commands
                .iter()
                .filter(|name| name.to_lowercase().starts_with(&prefix.to_lowercase()))
                .map(|name| Pair {
                    display: name.clone(),
                    replacement: name.clone(),
                }),
        );
    }
    let split = prefix.rfind(['/', '\\']).map_or(0, |index| index + 1);
    let (parent, name_prefix) = prefix.split_at(split);
    // Drive-relative paths depend on process-global per-drive cwd state.
    if prefix.contains(':') && !Path::new(prefix).is_absolute() {
        return Ok((token.start, choices));
    }
    let directory = if parent.is_empty() {
        cwd.to_path_buf()
    } else {
        cwd.join(parent)
    };
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((token.start, choices));
        }
        Err(error) => return Err(error.into()),
    };
    let separator = if parent.contains('/') {
        '/'
    } else {
        std::path::MAIN_SEPARATOR
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.to_lowercase().starts_with(&name_prefix.to_lowercase())
            || name.chars().any(char::is_control)
        {
            continue;
        }
        let mut path = format!("{parent}{name}");
        if token.command && parent.is_empty() {
            path.insert_str(0, &format!(".{}", std::path::MAIN_SEPARATOR));
        }
        if entry.file_type()?.is_dir() {
            path.push(separator);
        }
        let quote = token.quote.is_some()
            || path
                .chars()
                .any(|ch| ch.is_whitespace() || "'\"`$#;|{}()&<>,@[]".contains(ch));
        let replacement = if quote {
            let mut quoted = format!("'{}'", path.replace('\'', "''"));
            if line[position..].starts_with(token.quote.unwrap_or('\'')) {
                quoted.pop();
                // Preserve an existing double-quote suffix only for literal text.
                if token.quote == Some('"') {
                    quoted = format!("\"{path}");
                    if path.contains(['$', '`', '"']) {
                        continue;
                    }
                }
            }
            if token.command && token.quote.is_none() {
                quoted.insert_str(0, "& ");
            }
            quoted
        } else {
            path
        };
        files.push(Pair {
            display: name,
            replacement,
        });
    }
    files.sort_by_key(|pair| pair.display.to_lowercase());
    choices.extend(files);
    Ok((token.start, choices))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "native-editor-completion-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            for name in [".hidden", "sub", "space dir", "雪", "quote'd", "$literal"] {
                std::fs::create_dir(path.join(name)).unwrap();
            }
            std::fs::write(path.join("alpha.txt"), "alpha").unwrap();
            std::fs::write(path.join("sub").join("after.txt"), "after").unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn choices(cwd: &Path, line: &str) -> Vec<String> {
        complete(cwd, &["Get-Content".into()], line, line.len())
            .unwrap()
            .1
            .into_iter()
            .map(|pair| pair.replacement)
            .collect()
    }

    #[test]
    fn literal_files_follow_session_cwd_without_changing_process_cwd() {
        let fixture = Fixture::new();
        let process_cwd = std::env::current_dir().unwrap();
        for command in [
            "gc",
            "Get-Content",
            "gci",
            "Get-ChildItem",
            "custom-tool.exe",
        ] {
            assert_eq!(
                choices(&fixture.0, &format!("{command} al")),
                ["alpha.txt"],
                "{command}"
            );
        }
        assert_eq!(choices(&fixture.0.join("sub"), "gc af"), ["after.txt"]);
        assert!(choices(&fixture.0.join("sub"), "gc al").is_empty());
        assert_eq!(choices(&fixture.0, "gc sub/af"), ["sub/after.txt"]);
        assert_eq!(
            choices(&fixture.0.join("sub"), "gc ../al"),
            ["../alpha.txt"]
        );
        let absolute = format!("gc {}/al", fixture.0.display());
        assert_eq!(
            choices(&fixture.0.join("sub"), &absolute),
            [format!("{}/alpha.txt", fixture.0.display())]
        );
        assert_eq!(std::env::current_dir().unwrap(), process_cwd);
    }

    #[test]
    fn hidden_quoted_spaced_and_unicode_names_remain_literal() {
        let fixture = Fixture::new();
        let sep = std::path::MAIN_SEPARATOR;
        for (line, expected) in [
            ("cd .hi", format!(".hidden{sep}")),
            ("cd spa", format!("'space dir{sep}'")),
            ("cd 'space d", format!("'space dir{sep}'")),
            ("cd \"space d", format!("'space dir{sep}'")),
            ("cd 'space d'", format!("'space dir{sep}'")),
            ("cd 雪", format!("雪{sep}")),
            ("cd 'quote''d", format!("'quote''d{sep}'")),
            ("cd '$lit", format!("'$literal{sep}'")),
        ] {
            assert_eq!(choices(&fixture.0, line), [expected], "{line}");
        }
        let (start, candidates) = complete(&fixture.0, &[], "cd \"space d\"", 11).unwrap();
        assert_eq!(start, 3);
        assert_eq!(candidates[0].replacement, format!("\"space dir{sep}"));
    }

    #[test]
    fn command_positions_keep_commands_and_explicit_executable_paths() {
        let fixture = Fixture::new();
        assert_eq!(choices(&fixture.0, "Get-Con"), ["Get-Content"]);
        assert_eq!(choices(&fixture.0, "1 | Get-Con"), ["Get-Content"]);
        assert_eq!(choices(&fixture.0, "Get-Content al"), ["alpha.txt"]);
        assert_eq!(
            choices(&fixture.0, "al"),
            [format!(".{}alpha.txt", std::path::MAIN_SEPARATOR)]
        );
        assert_eq!(choices(&fixture.0, "./al"), ["./alpha.txt"]);
        assert_eq!(choices(&fixture.0, "& ./al"), ["./alpha.txt"]);
        for line in [
            "# ignored; al",
            "gc $(touch marker)/al",
            "gc $env:TEMP/al",
            "gc \"${value}/al",
            "gc a`l",
            "gc (al",
        ] {
            assert!(choices(&fixture.0, line).is_empty(), "{line}");
        }
        assert!(!fixture.0.join("marker").exists());
    }
}
