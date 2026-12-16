// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::borrow::Cow;
use std::cell::Cell;
use std::time::{Duration, Instant};

const LABEL: &str = "native-pwsh";
pub(super) const INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct Sweep(Cell<Option<Instant>>);

impl Sweep {
    pub fn begin(&self, enabled: bool) {
        self.0
            .set((enabled && colors_allowed() && motion_allowed()).then(Instant::now));
    }

    pub fn finish(&self) {
        self.0.set(None);
    }

    pub fn interval(&self) -> Option<Duration> {
        self.0.get().map(|_| INTERVAL)
    }

    pub fn prefix(&self) -> Option<Cow<'_, str>> {
        self.0
            .get()
            .map(|start| Cow::Owned(paint(LABEL, start.elapsed())))
    }

    pub fn highlight<'a>(&self, prompt: &'a str, default: bool) -> Cow<'a, str> {
        let Some(start) = self.0.get() else {
            return Cow::Borrowed(prompt);
        };
        if !default || !prompt.starts_with("native-pwsh ") {
            return Cow::Borrowed(prompt);
        }
        Cow::Owned(paint(prompt, start.elapsed()))
    }
}

pub(super) fn colors_allowed() -> bool {
    std::env::var_os("NO_COLOR").is_none()
        && !std::env::var_os("CLICOLOR").is_some_and(|value| value == "0")
        && !std::env::var("TERM")
            .is_ok_and(|value| matches!(value.as_str(), "dumb" | "cons25" | "emacs"))
}

fn paint(prompt: &str, elapsed: Duration) -> String {
    use std::fmt::Write;
    let phase = (elapsed.as_millis() / INTERVAL.as_millis()) as usize;
    let mut styled = String::with_capacity(prompt.len() + LABEL.len() * 24);
    for (index, ch) in LABEL.chars().enumerate() {
        let hue = ((index * 2 + phase) % 36) * 255 / 6;
        let step = (hue % 255) as u8;
        let (r, g, b) = match hue / 255 {
            0 => (255, step, 0),
            1 => (255 - step, 255, 0),
            2 => (0, 255, step),
            3 => (0, 255 - step, 255),
            4 => (step, 0, 255),
            _ => (255, 0, 255 - step),
        };
        write!(styled, "\x1b[38;2;{r};{g};{b}m{ch}").unwrap();
    }
    styled.push_str("\x1b[39m");
    styled.push_str(&prompt[LABEL.len()..]);
    styled
}

#[cfg(windows)]
fn motion_allowed() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(action: u32, parameter: u32, value: *mut i32, flags: u32) -> i32;
    }
    let mut enabled = 0;
    // SPI_GETCLIENTAREAANIMATION respects the Windows accessibility animation switch.
    unsafe { SystemParametersInfoW(0x1042, 0, &mut enabled, 0) != 0 && enabled != 0 }
}

#[cfg(not(windows))]
fn motion_allowed() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_changes_only_the_label_then_retires_to_the_original_prompt() {
        let prompt = "native-pwsh C:\\雪\\space dir> ";
        let strip = |text: &str| {
            let mut plain = String::new();
            let mut escape = false;
            for ch in text.chars() {
                if ch == '\x1b' {
                    escape = true;
                } else if escape && ch == 'm' {
                    escape = false;
                } else if !escape {
                    plain.push(ch);
                }
            }
            plain
        };
        let first = paint(prompt, Duration::ZERO);
        let next = paint(prompt, INTERVAL);
        assert_ne!(first, next);
        assert_eq!(strip(&first), prompt);
        assert_eq!(strip(&next), prompt);
        assert!(first.ends_with("\x1b[39m C:\\雪\\space dir> "));
        let sweep = Sweep(Cell::new(Some(Instant::now())));
        assert!(sweep.highlight(prompt, true).contains('\x1b'));
        assert_eq!(sweep.highlight(prompt, false), prompt);
        sweep.finish();
        assert_eq!(sweep.highlight(prompt, true), prompt);
        assert!(sweep.interval().is_none());
    }
}
