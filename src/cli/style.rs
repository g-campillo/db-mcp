//! Terminal colour: whether the CLI colours what it prints, and the exact
//! escape codes it writes when it does.
//!
//! The TypeScript build coloured its output with chalk 6 and printed help
//! with commander 15, and each decided on its own whether to use colour. The
//! functions here port those decisions for non-Windows platforms: chalk's
//! vendored supports-color, commander's `useColor`, and Node 24's
//! `tty.WriteStream#getColorDepth` that commander falls back on. They are
//! pure functions of an environment lookup, so tests never read or change the
//! real environment.
//!
//! No colour crate is used: chalk closes bold and dim with `ESC[22m` where
//! owo-colors writes `ESC[0m`, and the output has to match chalk's byte for
//! byte, so [`Style`] writes chalk's codes itself.

use std::io::IsTerminal as _;

use crate::js::is_js_whitespace;

/// Looks up an environment variable: `None` when it is unset, `Some("")`
/// when it is set but empty.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// chalk's colour level for stdout: 0 none, 1 the 16 basic colours, 2 256
/// colours, 3 true colour.
///
/// The port of supports-color's `_supportsColor(stream, {streamIsTTY,
/// sniffFlags: true})` on a platform other than Windows. `args` are the
/// command-line arguments after the program name, where chalk looks for
/// `--color`, `--no-color` and the like.
pub fn chalk_level(stdout_is_tty: bool, env: Env<'_>, args: &[String]) -> u8 {
    let any_flag = |flags: &[&str]| flags.iter().any(|flag| has_flag(args, flag));
    let present = |k: &str| env(k).is_some();

    let flag_force = if any_flag(&["no-color", "no-colors", "color=false", "color=never"]) {
        Some(0)
    } else if any_flag(&["color", "colors", "color=true", "color=always"]) {
        Some(1)
    } else {
        None
    };
    let force_color = env("FORCE_COLOR");
    let numeric_force = force_color.as_deref().is_some_and(is_ascii_digits);
    let env_force = force_color.as_deref().and_then(|v| match v {
        "false" => Some(0),
        "true" | "" => Some(1),
        // Number.parseInt then Math.min(level, 3): any longer run of digits
        // is far above 3.
        v if is_ascii_digits(v) => Some(v.parse::<u8>().map_or(3, |n| n.min(3))),
        _ => None,
    });
    // A FORCE_COLOR chalk understands overrides the flags.
    let force = env_force.or(flag_force);

    if force == Some(0) {
        return 0;
    }
    if any_flag(&["color=16m", "color=full", "color=truecolor"]) {
        return 3;
    }
    if any_flag(&["color=256"]) {
        return 2;
    }
    // A numeric FORCE_COLOR asks for an exact level; true and "" only switch
    // colour on and leave the level to be detected.
    if let Some(level) = force
        && numeric_force
    {
        return level;
    }
    // Azure DevOps.
    if present("TF_BUILD") && present("AGENT_NAME") {
        return 1;
    }
    if !stdout_is_tty && force.is_none() {
        return 0;
    }

    let min = force.unwrap_or(0);
    let term = env("TERM");
    let term = term.as_deref();
    if term == Some("dumb") {
        return min;
    }
    if present("CI") {
        if ["GITHUB_ACTIONS", "GITEA_ACTIONS", "CIRCLECI"]
            .iter()
            .any(|k| present(k))
        {
            return 3;
        }
        if ["TRAVIS", "APPVEYOR", "GITLAB_CI", "BUILDKITE", "DRONE"]
            .iter()
            .any(|k| present(k))
            || env("CI_NAME").as_deref() == Some("codeship")
        {
            return 1;
        }
        return min;
    }
    if let Some(version) = env("TEAMCITY_VERSION") {
        return u8::from(teamcity_has_colours(&version));
    }
    if env("COLORTERM").as_deref() == Some("truecolor") {
        return 3;
    }
    if matches!(term, Some("xterm-kitty" | "xterm-ghostty" | "wezterm")) {
        return 3;
    }
    match env("TERM_PROGRAM").as_deref() {
        Some("iTerm.app") => {
            let version = env("TERM_PROGRAM_VERSION").unwrap_or_default();
            return if iterm_major_version_at_least_3(&version) {
                3
            } else {
                2
            };
        }
        Some("Apple_Terminal") => return 2,
        _ => {}
    }
    // JavaScript tests these regexes against an unset TERM as the string
    // "undefined", which neither matches.
    if let Some(term) = term {
        // The regexes are case-insensitive without the u flag, so only ASCII
        // letters fold.
        let term = term.to_ascii_lowercase();
        // /-256(?:color)?$/i
        if term.ends_with("-256") || term.ends_with("-256color") {
            return 2;
        }
        // /^screen|^xterm|^vt100|^vt220|^rxvt|color|ansi|cygwin|linux/i
        if ["screen", "xterm", "vt100", "vt220", "rxvt"]
            .iter()
            .any(|p| term.starts_with(p))
            || ["color", "ansi", "cygwin", "linux"]
                .iter()
                .any(|p| term.contains(p))
        {
            return 1;
        }
    }
    if present("COLORTERM") {
        return 1;
    }
    min
}

/// has-flag: `--flag` (`-f` for a one-letter flag) appears before any `--`.
fn has_flag(args: &[String], flag: &str) -> bool {
    let prefix = if flag.chars().count() == 1 { "-" } else { "--" };
    let wanted = format!("{prefix}{flag}");
    let position = args.iter().position(|a| *a == wanted);
    let terminator = args.iter().position(|a| a == "--");
    match (position, terminator) {
        (Some(p), Some(t)) => p < t,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// /^\d+$/: one or more ASCII digits (\d has no Unicode digits without the u
/// flag).
fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `Number.parseInt(version.split(".", 1)[0], 10) >= 3`: leading JavaScript
/// whitespace and a sign are skipped, the digits up to the first non-digit
/// are read, and no digits at all is NaN, which compares false.
fn iterm_major_version_at_least_3(version: &str) -> bool {
    let major = version.split('.').next().unwrap_or_default();
    let unsigned = major.trim_start_matches(is_js_whitespace);
    let (negative, unsigned) = match unsigned.as_bytes().first() {
        Some(b'-') => (true, &unsigned[1..]),
        Some(b'+') => (false, &unsigned[1..]),
        _ => (false, unsigned),
    };
    let digits = unsigned.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || negative {
        return false;
    }
    // A run of digits too long for u64 is far above 3.
    unsigned[..digits].parse::<u64>().map_or(true, |n| n >= 3)
}

/// /^(?:9\.0*[1-9]\d*\.|\d{2,}\.)/, the TeamCity versions with colour support
/// (supports-color and Node use the same pattern).
fn teamcity_has_colours(version: &str) -> bool {
    let leading_digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    // 9.<digits with a non-zero digit>.
    if let Some(rest) = version.strip_prefix("9.") {
        let n = leading_digits(rest);
        if rest[..n].bytes().any(|b| b != b'0') && rest[n..].starts_with('.') {
            return true;
        }
    }
    // <two or more digits>.
    let n = leading_digits(version);
    n >= 2 && version[n..].starts_with('.')
}

/// Node's `tty.WriteStream#getColorDepth(env)` on a platform other than
/// Windows: 1, 4, 8 or 24 bits.
pub fn node_colour_depth(env: Env<'_>) -> u8 {
    if let Some(force) = env("FORCE_COLOR") {
        return match force.as_str() {
            "" | "1" | "true" => 4,
            "2" => 8,
            "3" => 24,
            _ => 1,
        };
    }

    let present = |k: &str| env(k).is_some();
    let non_empty = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    let term = env("TERM");
    if non_empty("NODE_DISABLE_COLORS") || non_empty("NO_COLOR") || term.as_deref() == Some("dumb")
    {
        return 1;
    }
    if non_empty("TMUX") {
        return 24;
    }
    // Azure DevOps.
    if present("TF_BUILD") && present("AGENT_NAME") {
        return 4;
    }
    if present("CI") {
        const CI_DEPTHS: [(&str, u8); 8] = [
            ("APPVEYOR", 8),
            ("BUILDKITE", 8),
            ("CIRCLECI", 24),
            ("DRONE", 8),
            ("GITEA_ACTIONS", 24),
            ("GITHUB_ACTIONS", 24),
            ("GITLAB_CI", 8),
            ("TRAVIS", 8),
        ];
        if let Some(&(_, depth)) = CI_DEPTHS.iter().find(|(k, _)| present(k)) {
            return depth;
        }
        return if env("CI_NAME").as_deref() == Some("codeship") {
            8
        } else {
            1
        };
    }
    if let Some(version) = env("TEAMCITY_VERSION") {
        return if teamcity_has_colours(&version) { 4 } else { 1 };
    }
    match env("TERM_PROGRAM").as_deref() {
        Some("iTerm.app") => {
            let version = env("TERM_PROGRAM_VERSION").unwrap_or_default();
            // /^[0-2]\./
            let old = matches!(version.as_bytes(), [b'0'..=b'2', b'.', ..]);
            return if version.is_empty() || old { 8 } else { 24 };
        }
        Some("HyperTerm" | "MacTerm") => return 24,
        Some("Apple_Terminal") => return 8,
        _ => {}
    }
    let colorterm = env("COLORTERM").unwrap_or_default();
    if colorterm == "truecolor" || colorterm == "24bit" {
        return 24;
    }
    if let Some(term) = term.filter(|t| !t.is_empty()) {
        if term.contains("truecolor") {
            return 24;
        }
        if term.starts_with("xterm-256") {
            return 8;
        }
        let term = term.to_lowercase();
        // Node looks TERM up in a plain object, where these two names find
        // Object.prototype members rather than a depth; hasColors() then
        // computes 2 ** <object>, which is NaN, so there are no colours.
        if term == "constructor" || term == "__proto__" {
            return 1;
        }
        if let Some(&(_, depth)) = TERM_DEPTHS.iter().find(|(name, _)| *name == term) {
            return depth;
        }
        if has_basic_colours(&term) {
            return 4;
        }
    }
    if !colorterm.is_empty() {
        return 4;
    }
    1
}

/// Node's TERM_ENVS: lower-cased TERM values with a known colour depth.
const TERM_DEPTHS: [(&str, u8); 17] = [
    ("eterm", 4),
    ("cons25", 4),
    ("console", 4),
    ("cygwin", 4),
    ("dtterm", 4),
    ("gnome", 4),
    ("hurd", 4),
    ("jfbterm", 4),
    ("konsole", 4),
    ("kterm", 4),
    ("mlterm", 4),
    ("mosh", 24),
    ("putty", 4),
    ("st", 4),
    ("rxvt-unicode-24bit", 24),
    ("terminator", 24),
    ("xterm-kitty", 24),
];

/// Node's TERM_ENVS_REG_EXP, tested against the lower-cased TERM: /ansi/,
/// /color/, /linux/, /direct/, /^con[0-9]*x[0-9]/, /^rxvt/, /^screen/,
/// /^xterm/, /^vt100/, /^vt220/.
fn has_basic_colours(term: &str) -> bool {
    if ["ansi", "color", "linux", "direct"]
        .iter()
        .any(|p| term.contains(p))
    {
        return true;
    }
    if ["rxvt", "screen", "xterm", "vt100", "vt220"]
        .iter()
        .any(|p| term.starts_with(p))
    {
        return true;
    }
    term.strip_prefix("con").is_some_and(|rest| {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        matches!(rest.as_bytes(), [b'x', b'0'..=b'9', ..])
    })
}

/// Whether commander colours help written to a stream: its `useColor()`
/// conventions (NO_COLOR, FORCE_COLOR, CLICOLOR_FORCE), else
/// `stream.isTTY && stream.hasColors()`, which is a colour depth of at
/// least 4 bits.
pub fn commander_has_colours(stream_is_tty: bool, env: Env<'_>) -> bool {
    let force_color = env("FORCE_COLOR");
    if env("NO_COLOR").is_some_and(|v| !v.is_empty())
        || matches!(force_color.as_deref(), Some("0" | "false"))
    {
        return false;
    }
    if force_color.is_some_and(|v| !v.is_empty()) || env("CLICOLOR_FORCE").is_some() {
        return true;
    }
    stream_is_tty && node_colour_depth(env) >= 4
}

/// This process's environment as an [`Env`]; a value that is not valid
/// UTF-8 is converted lossily.
pub fn ambient_env(k: &str) -> Option<String> {
    std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())
}

/// This process's arguments after the program name, converted lossily.
pub fn ambient_args() -> Vec<String> {
    std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// Whether stdout is a terminal (Node's `process.stdout.isTTY`).
pub fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

/// Whether stderr is a terminal (Node's `process.stderr.isTTY`).
pub fn stderr_is_tty() -> bool {
    std::io::stderr().is_terminal()
}

/// The width in columns of the terminal open on `fd`, or 0 when `fd` is
/// not a terminal or its size is unknown.
pub fn terminal_columns(fd: i32) -> usize {
    // SAFETY: an all-zero winsize is a valid value of this plain C struct.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes one winsize through the pointer, which points
    // at a live, writable winsize; on failure it writes nothing.
    let status = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) };
    if status == 0 {
        usize::from(size.ws_col)
    } else {
        0
    }
}

/// The width commander wraps help to: the terminal's width when the help
/// goes to a terminal, else 80.
pub fn help_width(stream_is_tty: bool, fd: i32) -> usize {
    if stream_is_tty {
        terminal_columns(fd)
    } else {
        80
    }
}

/// Whether text is coloured, and chalk's escape codes when it is.
///
/// Each method reproduces chalk: with colour off, or for an empty string, the
/// text comes back unchanged; otherwise it is wrapped in the style's open and
/// close codes, and the style is closed before every line break (`\n` or
/// `\r\n`) and reopened after it. chalk also re-opens a style after a close
/// code already inside the text; the CLI never styles text that contains
/// escape codes, so that is not ported.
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
/// chalk.bold.cyan: opens outer then inner, closes inner then outer.
const BOLD_CYAN: (&str, &str) = ("\x1b[1m\x1b[36m", "\x1b[39m\x1b[22m");

impl Style {
    /// No colour: every method returns its input.
    pub const PLAIN: Style = Style { enabled: false };

    /// The logger's style: chalk colours when its level for stdout is above 0,
    /// whichever stream the text goes to.
    pub fn logger() -> Style {
        Style {
            enabled: chalk_level(stdout_is_tty(), &ambient_env, &ambient_args()) > 0,
        }
    }

    /// The style of help text: chalk must colour it (chalk looks at stdout)
    /// and commander must keep the colour for the stream the help goes to.
    pub fn help(stream_is_tty: bool) -> Style {
        Style {
            enabled: chalk_level(stdout_is_tty(), &ambient_env, &ambient_args()) > 0
                && commander_has_colours(stream_is_tty, &ambient_env),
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

    const TTY: bool = true;
    const PIPED: bool = false;
    const COLOUR: Style = Style { enabled: true };

    /// An environment holding only `vars`, so the ambient one can't leak in.
    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn chalk(stdout_is_tty: bool, vars: &[(&str, &str)], args: &[&str]) -> u8 {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        chalk_level(stdout_is_tty, &env_of(vars), &args)
    }

    fn depth(vars: &[(&str, &str)]) -> u8 {
        node_colour_depth(&env_of(vars))
    }

    fn commander(stream_is_tty: bool, vars: &[(&str, &str)]) -> bool {
        commander_has_colours(stream_is_tty, &env_of(vars))
    }

    // Every expected value below was first read from chalk 6 or Node 24.

    #[test]
    fn chalk_level_needs_a_terminal_it_recognises() {
        assert_eq!(chalk(TTY, &[], &[]), 0);
        assert_eq!(chalk(TTY, &[("TERM", "xterm-256color")], &[]), 2);
        assert_eq!(chalk(PIPED, &[("TERM", "xterm-256color")], &[]), 0);
    }

    #[test]
    fn chalk_level_follows_force_color() {
        assert_eq!(chalk(PIPED, &[("FORCE_COLOR", "1")], &[]), 1);
        assert_eq!(
            chalk(PIPED, &[("TERM", "dumb"), ("FORCE_COLOR", "1")], &[]),
            1
        );
        assert_eq!(
            chalk(TTY, &[("FORCE_COLOR", "0"), ("TERM", "xterm")], &[]),
            0
        );
        assert_eq!(
            chalk(TTY, &[("FORCE_COLOR", "false"), ("TERM", "xterm")], &[]),
            0
        );
        assert_eq!(chalk(PIPED, &[("FORCE_COLOR", "")], &[]), 1);
        assert_eq!(chalk(PIPED, &[("FORCE_COLOR", "2")], &[]), 2);
        assert_eq!(chalk(PIPED, &[("FORCE_COLOR", "7")], &[]), 3);
        assert_eq!(
            chalk(PIPED, &[("FORCE_COLOR", "99999999999999999999999")], &[]),
            3
        );
        // true and "" only switch colour on; the level is still detected.
        assert_eq!(chalk(PIPED, &[("FORCE_COLOR", "true")], &[]), 1);
        let detected = [("FORCE_COLOR", "true"), ("TERM", "xterm-256color")];
        assert_eq!(chalk(PIPED, &detected, &[]), 2);
    }

    #[test]
    fn chalk_level_reads_colour_flags_before_a_double_dash() {
        let xterm = [("TERM", "xterm")];
        assert_eq!(chalk(TTY, &xterm, &["--no-color"]), 0);
        assert_eq!(chalk(TTY, &xterm, &["--", "--no-color"]), 1);
        assert_eq!(chalk(PIPED, &[], &["--color=256"]), 2);
        assert_eq!(chalk(PIPED, &[], &["--color=truecolor"]), 3);
        assert_eq!(chalk(PIPED, &[], &["--color"]), 1);
        assert_eq!(chalk(PIPED, &[], &["-color"]), 0);
        let xterm_256 = [("TERM", "xterm-256color")];
        assert_eq!(chalk(TTY, &xterm_256, &["--color=never"]), 0);
        // A FORCE_COLOR chalk understands beats the flags; one it doesn't is ignored.
        assert_eq!(chalk(PIPED, &[("FORCE_COLOR", "1")], &["--no-color"]), 1);
        assert_eq!(chalk(TTY, &[("FORCE_COLOR", "yes")], &["--no-color"]), 0);
    }

    #[test]
    fn chalk_level_recognises_ci_services() {
        assert_eq!(chalk(TTY, &[("CI", "1")], &[]), 0);
        assert_eq!(chalk(TTY, &[("CI", "1"), ("GITHUB_ACTIONS", "1")], &[]), 3);
        assert_eq!(
            chalk(PIPED, &[("CI", "1"), ("GITHUB_ACTIONS", "1")], &[]),
            0
        );
        assert_eq!(chalk(TTY, &[("CI", ""), ("TRAVIS", "")], &[]), 1);
        assert_eq!(chalk(TTY, &[("CI", "1"), ("CI_NAME", "codeship")], &[]), 1);
        assert_eq!(
            chalk(PIPED, &[("TF_BUILD", ""), ("AGENT_NAME", "")], &[]),
            1
        );
        assert_eq!(chalk(TTY, &[("TEAMCITY_VERSION", "9.1.0")], &[]), 1);
        assert_eq!(chalk(TTY, &[("TEAMCITY_VERSION", "9.0.0")], &[]), 0);
        assert_eq!(chalk(TTY, &[("TEAMCITY_VERSION", "10.0")], &[]), 1);
        assert_eq!(chalk(TTY, &[("TEAMCITY_VERSION", "8.1.")], &[]), 0);
    }

    #[test]
    fn chalk_level_recognises_terminals() {
        let cases: &[(&[(&str, &str)], u8)] = &[
            (&[("COLORTERM", "truecolor")], 3),
            (&[("TERM", "wezterm")], 3),
            (&[("TERM", "xterm-kitty")], 3),
            (&[("TERM", "xterm-ghostty")], 3),
            (&[("TERM_PROGRAM", "Apple_Terminal")], 2),
            (
                &[
                    ("TERM_PROGRAM", "iTerm.app"),
                    ("TERM_PROGRAM_VERSION", "3.5"),
                ],
                3,
            ),
            (
                &[
                    ("TERM_PROGRAM", "iTerm.app"),
                    ("TERM_PROGRAM_VERSION", "2.9"),
                ],
                2,
            ),
            (&[("TERM_PROGRAM", "iTerm.app")], 2),
            (&[("TERM", "foo-256")], 2),
            (&[("TERM", "screen")], 1),
            (&[("TERM", "LINUX")], 1),
            (&[("COLORTERM", "")], 1),
            (&[("TERM", "dumb"), ("COLORTERM", "truecolor")], 0),
        ];
        for (vars, level) in cases {
            assert_eq!(chalk(TTY, vars, &[]), *level, "{vars:?}");
        }
    }

    #[test]
    fn chalk_level_reads_the_iterm_version_as_parse_int_does() {
        let iterm = |version: &str| {
            let vars = [
                ("TERM_PROGRAM", "iTerm.app"),
                ("TERM_PROGRAM_VERSION", version),
            ];
            chalk(TTY, &vars, &[])
        };
        assert_eq!(iterm("3"), 3);
        assert_eq!(iterm(" 3.1"), 3);
        assert_eq!(iterm("\u{feff}3"), 3);
        assert_eq!(iterm("+3"), 3);
        assert_eq!(iterm("3beta"), 3);
        assert_eq!(iterm("12345678901234567890123"), 3);
        assert_eq!(iterm("-3"), 2);
        assert_eq!(iterm("v3"), 2);
        assert_eq!(iterm(""), 2);
    }

    #[test]
    fn node_colour_depth_matches_node_for_each_term() {
        let cases = [
            ("eterm", 4),
            ("Eterm", 4),
            ("mosh", 24),
            ("MOSH", 24),
            ("wezterm", 1),
            ("alacritty", 1),
            ("tmux-256color", 4),
            ("xterm-256color", 8),
            ("XTERM-256color", 4),
            ("XTERM", 4),
            ("foo", 1),
            ("dumb", 1),
            ("cons25", 4),
            ("console", 4),
            ("cygwin", 4),
            ("dtterm", 4),
            ("gnome", 4),
            ("hurd", 4),
            ("jfbterm", 4),
            ("konsole", 4),
            ("kterm", 4),
            ("mlterm", 4),
            ("putty", 4),
            ("st", 4),
            ("st-256color", 4),
            ("rxvt-unicode-24bit", 24),
            ("terminator", 24),
            ("xterm-kitty", 24),
            ("xterm-\u{212a}itty", 24), // KELVIN SIGN lower-cases to k
            ("con80x25", 4),
            ("conx1", 4),
            ("ansi", 4),
            ("direct", 4),
            ("xterm-truecolor", 24),
        ];
        for (term, expected) in cases {
            assert_eq!(depth(&[("TERM", term)]), expected, "TERM={term}");
        }
    }

    #[test]
    fn node_colour_depth_reads_force_color_and_the_opt_outs() {
        assert_eq!(depth(&[]), 1);
        assert_eq!(depth(&[("FORCE_COLOR", "")]), 4);
        assert_eq!(depth(&[("FORCE_COLOR", "true"), ("TERM", "dumb")]), 4);
        assert_eq!(depth(&[("FORCE_COLOR", "2")]), 8);
        assert_eq!(depth(&[("FORCE_COLOR", "3")]), 24);
        assert_eq!(depth(&[("FORCE_COLOR", "4")]), 1);
        assert_eq!(depth(&[("FORCE_COLOR", "0")]), 1);
        assert_eq!(depth(&[("NO_COLOR", ""), ("TERM", "xterm")]), 4);
        assert_eq!(depth(&[("NO_COLOR", "1"), ("TERM", "xterm")]), 1);
        assert_eq!(depth(&[("NODE_DISABLE_COLORS", "1"), ("TERM", "xterm")]), 1);
        assert_eq!(depth(&[("COLORTERM", "1")]), 4);
        assert_eq!(depth(&[("COLORTERM", "24bit")]), 24);
        assert_eq!(depth(&[("COLORTERM", "truecolor")]), 24);
    }

    #[test]
    fn node_colour_depth_recognises_ci_services_and_terminal_programs() {
        let cases: &[(&[(&str, &str)], u8)] = &[
            (&[("CI", "1")], 1),
            (&[("CI", "")], 1),
            (&[("CI", "1"), ("TRAVIS", "1")], 8),
            (&[("CI", "1"), ("GITHUB_ACTIONS", "1")], 24),
            (&[("CI", "1"), ("TRAVIS", "1"), ("CIRCLECI", "1")], 24),
            (&[("CI", "1"), ("APPVEYOR", "1"), ("CIRCLECI", "1")], 8),
            (&[("CI", "1"), ("CI_NAME", "codeship")], 8),
            (&[("TMUX", "x")], 24),
            (&[("TMUX", "")], 1),
            (&[("TF_BUILD", ""), ("AGENT_NAME", "")], 4),
            (&[("TEAMCITY_VERSION", "9.1.")], 4),
            (&[("TEAMCITY_VERSION", "9.0.")], 1),
            (&[("TERM_PROGRAM", "iTerm.app")], 8),
            (
                &[
                    ("TERM_PROGRAM", "iTerm.app"),
                    ("TERM_PROGRAM_VERSION", "2.1"),
                ],
                8,
            ),
            (
                &[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "2")],
                24,
            ),
            (
                &[
                    ("TERM_PROGRAM", "iTerm.app"),
                    ("TERM_PROGRAM_VERSION", "3.0"),
                ],
                24,
            ),
            (&[("TERM_PROGRAM", "HyperTerm")], 24),
            (&[("TERM_PROGRAM", "MacTerm")], 24),
            (&[("TERM_PROGRAM", "Apple_Terminal")], 8),
        ];
        for (vars, expected) in cases {
            assert_eq!(depth(vars), *expected, "{vars:?}");
        }
    }

    #[test]
    fn node_colour_depth_has_no_colours_for_object_prototype_names() {
        // Node looks TERM up in a plain object, so these two find
        // Object.prototype members, and 2 ** <object> is NaN: no colours.
        for term in ["constructor", "__proto__", "CONSTRUCTOR"] {
            let vars = [("TERM", term), ("COLORTERM", "1")];
            assert_eq!(depth(&vars), 1, "TERM={term}");
            assert!(!commander(TTY, &vars), "TERM={term}");
        }
        assert_eq!(depth(&[("TERM", "toString")]), 1);
        assert_eq!(depth(&[("TERM", "toString"), ("COLORTERM", "1")]), 4);
    }

    #[test]
    fn commander_has_colours_follows_its_conventions_then_the_terminal() {
        assert!(!commander(TTY, &[("NO_COLOR", "1"), ("FORCE_COLOR", "1")]));
        assert!(!commander(TTY, &[("FORCE_COLOR", "0"), ("TERM", "xterm")]));
        assert!(!commander(
            TTY,
            &[("FORCE_COLOR", "false"), ("TERM", "xterm")]
        ));
        assert!(commander(PIPED, &[("FORCE_COLOR", "1")]));
        assert!(commander(PIPED, &[("FORCE_COLOR", "4")]));
        assert!(commander(PIPED, &[("CLICOLOR_FORCE", "")]));
        assert!(!commander(PIPED, &[]));
        assert!(!commander(PIPED, &[("TERM", "xterm")]));
        assert!(commander(TTY, &[("TERM", "xterm")]));
        assert!(!commander(TTY, &[("TERM", "dumb")]));
        assert!(commander(TTY, &[("NO_COLOR", ""), ("TERM", "xterm")]));
        assert!(commander(TTY, &[("FORCE_COLOR", ""), ("TERM", "dumb")]));
        assert!(!commander(PIPED, &[("FORCE_COLOR", ""), ("TERM", "dumb")]));
    }

    #[test]
    fn help_width_is_80_off_a_terminal() {
        assert_eq!(help_width(false, -1), 80);
        assert_eq!(terminal_columns(-1), 0);
    }

    #[test]
    fn style_writes_chalks_exact_codes() {
        assert_eq!(COLOUR.bold("x"), "\x1b[1mx\x1b[22m");
        assert_eq!(COLOUR.dim("x"), "\x1b[2mx\x1b[22m");
        assert_eq!(COLOUR.cyan("x"), "\x1b[36mx\x1b[39m");
        assert_eq!(COLOUR.green("x"), "\x1b[32mx\x1b[39m");
        assert_eq!(COLOUR.yellow("x"), "\x1b[33mx\x1b[39m");
        assert_eq!(COLOUR.red("x"), "\x1b[31mx\x1b[39m");
        assert_eq!(COLOUR.bold_cyan("x"), "\x1b[1m\x1b[36mx\x1b[39m\x1b[22m");
        assert_eq!(COLOUR.cyan("é✔│"), "\x1b[36mé✔│\x1b[39m");
    }

    #[test]
    fn style_closes_and_reopens_around_each_line_break() {
        assert_eq!(COLOUR.dim("a\nb"), "\x1b[2ma\x1b[22m\n\x1b[2mb\x1b[22m");
        assert_eq!(COLOUR.dim("a\r\nb"), "\x1b[2ma\x1b[22m\r\n\x1b[2mb\x1b[22m");
        assert_eq!(COLOUR.red("a\n"), "\x1b[31ma\x1b[39m\n\x1b[31m\x1b[39m");
        assert_eq!(
            COLOUR.green("\n\r\n"),
            "\x1b[32m\x1b[39m\n\x1b[32m\x1b[39m\r\n\x1b[32m\x1b[39m"
        );
        assert_eq!(
            COLOUR.bold("a\n\nb"),
            "\x1b[1ma\x1b[22m\n\x1b[1m\x1b[22m\n\x1b[1mb\x1b[22m"
        );
        assert_eq!(
            COLOUR.bold_cyan("a\r\nb"),
            "\x1b[1m\x1b[36ma\x1b[39m\x1b[22m\r\n\x1b[1m\x1b[36mb\x1b[39m\x1b[22m"
        );
        // A lone carriage return is not a line break.
        assert_eq!(COLOUR.yellow("a\rb"), "\x1b[33ma\rb\x1b[39m");
    }

    #[test]
    fn style_leaves_empty_input_and_plain_style_alone() {
        assert_eq!(COLOUR.bold(""), "");
        assert_eq!(COLOUR.bold_cyan(""), "");
        let plain = Style::PLAIN;
        assert!(!plain.enabled);
        for s in ["", "x", "a\nb", "a\r\nb"] {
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
