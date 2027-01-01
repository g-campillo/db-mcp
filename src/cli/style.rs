//! Terminal colour detection and ANSI styling for CLI output.

use std::io::IsTerminal as _;

/// Whether ANSI colours should be emitted on a stream, following standard
/// Unix conventions (`NO_COLOR`, `FORCE_COLOR`, `CLICOLOR_FORCE`, `TERM=dumb`).
pub fn use_color(stream_is_tty: bool, env: impl Fn(&str) -> Option<String>) -> bool {
    if env("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if let Some(force) = env("FORCE_COLOR") {
        let trimmed = force.trim();
        if !trimmed.is_empty() {
            return !(trimmed == "0" || trimmed.eq_ignore_ascii_case("false"));
        }
    }
    if env("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    if env("TERM").as_deref() == Some("dumb") {
        return false;
    }
    stream_is_tty
}

/// Whether stdout is connected to a terminal.
pub fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

/// Whether stderr is connected to a terminal.
pub fn stderr_is_tty() -> bool {
    std::io::stderr().is_terminal()
}

/// Whether text is styled, and the ANSI escape codes used when it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub enabled: bool,
}

const BOLD: (&str, &str) = ("\x1b[1m", "\x1b[22m");
const DIM: (&str, &str) = ("\x1b[2m", "\x1b[22m");
const CYAN: (&str, &str) = ("\x1b[36m", "\x1b[39m");
const GREEN: (&str, &str) = ("\x1b[32m", "\x1b[39m");
const YELLOW: (&str, &str) = ("\x1b[33m", "\x1b[39m");
const RED: (&str, &str) = ("\x1b[31m", "\x1b[39m");
const BOLD_CYAN: (&str, &str) = ("\x1b[1m\x1b[36m", "\x1b[39m\x1b[22m");

impl Style {
    /// No colour: every method returns its input unchanged.
    pub const PLAIN: Style = Style { enabled: false };

    /// Colour enabled when `stream_is_tty` and environment variables permit it.
    pub fn auto(stream_is_tty: bool) -> Style {
        Style {
            enabled: use_color(stream_is_tty, |k| std::env::var(k).ok()),
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.paint(s, BOLD)
    }

    pub fn dim(&self, s: &str) -> String {
        self.paint(s, DIM)
    }

    pub fn cyan(&self, s: &str) -> String {
        self.paint(s, CYAN)
    }

    pub fn green(&self, s: &str) -> String {
        self.paint(s, GREEN)
    }

    pub fn yellow(&self, s: &str) -> String {
        self.paint(s, YELLOW)
    }

    pub fn red(&self, s: &str) -> String {
        self.paint(s, RED)
    }

    pub fn bold_cyan(&self, s: &str) -> String {
        self.paint(s, BOLD_CYAN)
    }

    fn paint(&self, s: &str, (open, close): (&str, &str)) -> String {
        if !self.enabled || s.is_empty() {
            return s.to_owned();
        }
        let mut out = String::with_capacity(s.len() + open.len() + close.len());
        out.push_str(open);
        let mut lines = s.split('\n').peekable();
        while let Some(line) = lines.next() {
            if lines.peek().is_none() {
                out.push_str(line);
                break;
            }
            let (line, line_break) = match line.strip_suffix('\r') {
                Some(line) => (line, "\r\n"),
                None => (line, "\n"),
            };
            out.push_str(line);
            out.push_str(close);
            out.push_str(line_break);
            out.push_str(open);
        }
        out.push_str(close);
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const COLOUR: Style = Style { enabled: true };

    fn check(is_tty: bool, vars: &[(&str, &str)]) -> bool {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        use_color(is_tty, |k| map.get(k).cloned())
    }

    #[test]
    fn use_color_follows_standard_conventions() {
        assert!(check(true, &[]));
        assert!(!check(false, &[]));
        assert!(!check(true, &[("TERM", "dumb")]));
        assert!(!check(true, &[("NO_COLOR", "1")]));
        assert!(!check(true, &[("NO_COLOR", "1"), ("FORCE_COLOR", "1")]));
        assert!(check(true, &[("NO_COLOR", "")]));
        assert!(check(false, &[("FORCE_COLOR", "1")]));
        assert!(check(false, &[("FORCE_COLOR", "true")]));
        assert!(!check(true, &[("FORCE_COLOR", "0")]));
        assert!(!check(true, &[("FORCE_COLOR", "false")]));
        assert!(check(false, &[("CLICOLOR_FORCE", "1")]));
        assert!(!check(false, &[("CLICOLOR_FORCE", "0")]));
    }

    #[test]
    fn style_writes_ansi_codes_and_wraps_multiline_text() {
        assert_eq!(COLOUR.bold("x"), "\x1b[1mx\x1b[22m");
        assert_eq!(COLOUR.dim("x"), "\x1b[2mx\x1b[22m");
        assert_eq!(COLOUR.cyan("x"), "\x1b[36mx\x1b[39m");
        assert_eq!(COLOUR.green("x"), "\x1b[32mx\x1b[39m");
        assert_eq!(COLOUR.yellow("x"), "\x1b[33mx\x1b[39m");
        assert_eq!(COLOUR.red("x"), "\x1b[31mx\x1b[39m");
        assert_eq!(COLOUR.bold_cyan("x"), "\x1b[1m\x1b[36mx\x1b[39m\x1b[22m");
        assert_eq!(COLOUR.dim("a\nb"), "\x1b[2ma\x1b[22m\n\x1b[2mb\x1b[22m");
        assert_eq!(COLOUR.dim("a\r\nb"), "\x1b[2ma\x1b[22m\r\n\x1b[2mb\x1b[22m");
    }

    #[test]
    fn style_leaves_empty_input_and_plain_style_alone() {
        assert_eq!(COLOUR.bold(""), "");
        assert_eq!(COLOUR.bold_cyan(""), "");
        let plain = Style::PLAIN;
        for s in ["", "x", "a\nb"] {
            assert_eq!(plain.bold(s), s);
            assert_eq!(plain.dim(s), s);
            assert_eq!(plain.cyan(s), s);
            assert_eq!(plain.green(s), s);
            assert_eq!(plain.yellow(s), s);
            assert_eq!(plain.red(s), s);
            assert_eq!(plain.bold_cyan(s), s);
        }
    }
}
