// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

mod authorization;

pub(crate) struct Loader<'a> {
    pub context: &'a Context,
    files: BTreeMap<PathBuf, Script>,
    active: BTreeSet<PathBuf>,
    stack: Vec<PathBuf>,
    bytes: usize,
    authorized: bool,
}

impl<'a> Loader<'a> {
    pub fn new(context: &'a Context, bytes: usize) -> Self {
        Self {
            context,
            files: BTreeMap::new(),
            active: BTreeSet::new(),
            stack: Vec::new(),
            bytes,
            authorized: false,
        }
    }

    pub fn load(&mut self, name: &str) -> Result<(PathBuf, Script), Unsupported> {
        if !self.authorized {
            authorization::check(self.context)?;
            self.authorized = true;
        }
        self.context
            .check_cancelled()
            .map_err(|error| Unsupported::new(error.message))?;
        let candidate = Path::new(name);
        #[cfg(windows)]
        if name.starts_with(['\\', '/'])
            || (name.contains(':')
                && !(name.as_bytes().get(1) == Some(&b':')
                    && name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                    && matches!(name.as_bytes().get(2), Some(b'\\' | b'/'))
                    && name.matches(':').count() == 1))
        {
            return Err(Unsupported::new(
                "script files require an unambiguous local drive path",
            ));
        }
        let explicit = candidate.is_absolute() || name.contains(['/', '\\']);
        let path = if explicit {
            self.context.cwd.join(candidate)
        } else {
            self.context
                .env("PATH")
                .into_iter()
                .flat_map(std::env::split_paths)
                .map(|directory| self.context.cwd.join(directory).join(candidate))
                .find(|path| path.is_file())
                .ok_or_else(|| Unsupported::new(format!("script file not found: {name}")))?
        };
        #[cfg(windows)]
        for component in path.ancestors() {
            use std::os::windows::fs::MetadataExt;
            let metadata = std::fs::symlink_metadata(component)
                .map_err(|error| Unsupported::new(format!("script file {name}: {error}")))?;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(Unsupported::new(
                    "script files through reparse points require fallback",
                ));
            }
        }
        let path = path
            .canonicalize()
            .map_err(|error| Unsupported::new(format!("script file {name}: {error}")))?;
        #[cfg(windows)]
        let path = {
            let text = path
                .to_str()
                .ok_or_else(|| Unsupported::new("non-Unicode script file path"))?;
            if text.starts_with(r"\\?\UNC\") || !text.starts_with(r"\\?\") {
                return Err(Unsupported::new("script files require a local drive path"));
            }
            PathBuf::from(&text[4..])
        };
        if !self.active.insert(path.clone()) {
            return Err(Unsupported::new("recursive script files require fallback"));
        }
        self.stack.push(path.clone());
        if let Some(script) = self.files.get(&path) {
            return Ok((path, script.clone()));
        }
        if self.files.len() >= 64 {
            return Err(Unsupported::new("script file count limit exceeded"));
        }
        // Signed/remote script authorization belongs to PowerShell, not the
        // language-subset classifier. Never silently bypass that boundary.
        #[cfg(windows)]
        match std::fs::metadata(format!("{}:Zone.Identifier", path.display())) {
            Ok(_) => {
                return Err(Unsupported::new(
                    "script files with zone metadata require PowerShell authorization",
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Unsupported::new(format!(
                    "cannot inspect script zone metadata: {error}",
                )))
            }
        }
        let remaining = self
            .context
            .limits
            .max_source_bytes
            .saturating_sub(self.bytes);
        let file = std::fs::File::open(&path)
            .map_err(|error| Unsupported::new(format!("script file {name}: {error}")))?;
        let mut bytes = Vec::new();
        file.take(remaining as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| Unsupported::new(format!("script file {name}: {error}")))?;
        if bytes.len() > remaining {
            return Err(Unsupported::new(
                "combined script source byte limit exceeded",
            ));
        }
        self.bytes += bytes.len();
        let source = decode(&bytes)?;
        if source.lines().any(|line| {
            let line = line.trim_start().to_ascii_lowercase();
            line.starts_with("#requires") || line.starts_with("# sig #")
        }) {
            return Err(Unsupported::new(
                "script requirements and signature authorization require PowerShell",
            ));
        }
        // The existing simple-function parameter parser supplies the same
        // supported param() grammar and binding rules for script files.
        let wrapped = format!("function scriptfile {{\n{source}\n}}");
        let parsed = crate::frontend::parse_unbound(&wrapped)
            .map_err(|error| Unsupported::new(format!("script file {name}: {error}")))?;
        if !matches!(parsed.statements.as_slice(), [Statement::Function { name, .. }] if name == "scriptfile")
        {
            return Err(Unsupported::new("invalid script-file structure"));
        }
        self.files.insert(path.clone(), parsed.clone());
        Ok((path, parsed))
    }

    pub fn leave(&mut self, path: &Path) {
        self.active.remove(path);
        self.stack.pop();
    }

    pub fn push_scope(&mut self, path: PathBuf) {
        self.stack.push(path);
    }

    pub fn pop_scope(&mut self) {
        self.stack.pop();
    }

    pub fn target(&self, expression: &Expr) -> Option<String> {
        match expression {
            Expr::Literal(Value::String(text)) => Some(text.clone()),
            Expr::Variable(Variable::Local(name)) => {
                let path = self.stack.last()?;
                match name.as_str() {
                    "psscriptroot" => path.parent()?.to_str().map(str::to_owned),
                    "pscommandpath" => path.to_str().map(str::to_owned),
                    _ => None,
                }
            }
            Expr::Interpolated(parts) => {
                let mut value = String::new();
                for part in parts {
                    match part {
                        StringPart::Text(text) => value.push_str(text),
                        StringPart::Expression(expression) => {
                            value.push_str(&self.target(expression)?)
                        }
                    }
                }
                Some(value)
            }
            _ => None,
        }
    }
}

fn decode(bytes: &[u8]) -> Result<String, Unsupported> {
    if bytes.starts_with(&[0xff, 0xfe, 0, 0]) || bytes.starts_with(&[0, 0, 0xfe, 0xff]) {
        return Err(Unsupported::new("UTF-32 script source requires fallback"));
    }
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        if !bytes.len().is_multiple_of(2) {
            return Err(Unsupported::new("invalid UTF-16 script source"));
        }
        let little = bytes[0] == 0xff;
        let units: Vec<_> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                if little {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            })
            .collect();
        String::from_utf16(&units).map_err(|_| Unsupported::new("invalid UTF-16 script source"))
    } else {
        String::from_utf8(
            bytes
                .strip_prefix(&[0xef, 0xbb, 0xbf])
                .unwrap_or(bytes)
                .to_vec(),
        )
        .map_err(|_| Unsupported::new("invalid UTF-8 script source"))
    }
}
