// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Settings {
    path: PathBuf,
    pub animate: bool,
}

impl Settings {
    #[cfg(test)]
    pub fn test_settings() -> Self {
        Self {
            path: PathBuf::new(),
            animate: false,
        }
    }

    pub fn load() -> Result<Self, String> {
        Self::at(config_path()?)
    }

    fn at(path: PathBuf) -> Result<Self, String> {
        let animate = read(&path).map_err(|error| format!("cannot read REPL settings: {error}"))?;
        Ok(Self { path, animate })
    }

    pub fn set_animation(&mut self, animate: bool) -> Result<(), String> {
        // Do not overwrite a file that became invalid after this REPL started.
        read(&self.path).map_err(|error| format!("cannot update REPL settings: {error}"))?;
        let directory = self
            .path
            .parent()
            .ok_or("missing REPL settings directory")?;
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("cannot create REPL settings directory: {error}"))?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut temporary = None;
        for _ in 0..100 {
            let path = directory.join(format!(
                ".repl-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    temporary = Some((path, file));
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("cannot stage REPL settings: {error}")),
            }
        }
        let (temporary, mut file) =
            temporary.ok_or("cannot allocate a REPL settings temporary file")?;
        let result = writeln!(file, "animate={animate}").and_then(|()| file.sync_all());
        drop(file);
        let result = result.and_then(|()| std::fs::rename(&temporary, &self.path));
        if let Err(error) = result {
            if let Err(cleanup) = std::fs::remove_file(&temporary) {
                return Err(format!(
                    "cannot save REPL settings: {error}; cannot remove temporary file: {cleanup}"
                ));
            }
            return Err(format!("cannot save REPL settings: {error}"));
        }
        self.animate = animate;
        Ok(())
    }
}

fn read(path: &Path) -> Result<bool, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let mut text = String::new();
    file.take(4097)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    if text.len() > 4096 {
        return Err("settings file exceeds 4096 bytes".into());
    }
    let mut animate = None;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let value = match line {
            "animate=true" => true,
            "animate=false" => false,
            _ => return Err("expected animate=true or animate=false in repl.conf".into()),
        };
        if animate.replace(value).is_some() {
            return Err("duplicate animate setting in repl.conf".into());
        }
    }
    Ok(animate.unwrap_or(false))
}

fn config_path() -> Result<PathBuf, String> {
    #[cfg(windows)]
    let directory = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("LOCALAPPDATA is required for REPL settings")?;
    #[cfg(not(windows))]
    let directory = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or("XDG_CONFIG_HOME or HOME is required for REPL settings")?;
    if !directory.is_absolute() {
        return Err("REPL settings directory must be absolute".into());
    }
    Ok(directory.join("native-pwsh").join("repl.conf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            Self(std::env::temp_dir().join(format!(
                    "native-editor-settings-{}-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                )))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.0.exists() {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
    }

    #[test]
    fn defaults_do_not_create_files_and_explicit_changes_survive_new_sessions() {
        let fixture = Fixture::new();
        let path = fixture.0.join("space 雪").join("repl.conf");
        let mut settings = Settings::at(path.clone()).unwrap();
        assert!(!settings.animate);
        assert!(!fixture.0.exists());
        settings.set_animation(true).unwrap();
        assert!(Settings::at(path.clone()).unwrap().animate);
        settings.set_animation(false).unwrap();
        assert!(!Settings::at(path.clone()).unwrap().animate);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "animate=false\n");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn malformed_or_failed_saves_never_change_memory_or_overwrite_user_content() {
        let fixture = Fixture::new();
        let path = fixture.0.join("repl.conf");
        let mut settings = Settings::at(path.clone()).unwrap();
        settings.set_animation(true).unwrap();
        for invalid in [
            "animate=maybe\n",
            "animate=true\nanimate=false\n",
            "future=value\n",
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(Settings::at(path.clone()).is_err());
            assert!(settings.set_animation(false).is_err());
            assert!(settings.animate);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }
        #[cfg(windows)]
        {
            std::fs::write(&path, "animate=true\n").unwrap();
            let original = std::fs::metadata(&path).unwrap().permissions();
            let mut readonly = original.clone();
            readonly.set_readonly(true);
            std::fs::set_permissions(&path, readonly).unwrap();
            let saved = settings.set_animation(false);
            std::fs::set_permissions(&path, original).unwrap();
            assert!(saved.is_err());
            assert!(settings.animate);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "animate=true\n");
            assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 1);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(settings.set_animation(false).is_err());
        assert!(settings.animate);
    }
}
