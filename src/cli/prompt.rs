//! Interactive prompts for CLI workflows.
//!
//! One [`Prompter`] serves a whole command and reads its answers through one
//! buffered reader, so piped lines are handed out in order, one per question.
//! Labels go to stdout through the console; answers are never echoed back.

use std::io::{self, BufRead, IsTerminal as _};

use anyhow::{Result, anyhow, bail};

use super::logger::Console;

/// Error returned when stdin ends before a required question gets a valid
/// answer.
const INPUT_ENDED: &str = "input ended before every question was answered";

/// Trims Unicode whitespace and leading/trailing byte order marks.
fn trim_answer(s: &str) -> &str {
    s.trim().trim_matches('\u{feff}').trim()
}

/// Asks the questions of one command and reads the answers.
pub struct Prompter {
    input: Box<dyn BufRead>,
    /// Whether input is a terminal, where passwords are read with echo off.
    tty: bool,
    /// Input reached EOF (or failed to read).
    ended: bool,
}

impl Prompter {
    /// Reads the process's stdin.
    pub fn stdin() -> Self {
        let stdin = io::stdin();
        let tty = stdin.is_terminal();
        Self::new(Box::new(stdin.lock()), tty)
    }

    /// Reads `input`; `tty` says whether it is a terminal.
    pub fn new(input: Box<dyn BufRead>, tty: bool) -> Self {
        Prompter {
            input,
            tty,
            ended: false,
        }
    }

    /// Reads the next line without its trailing `\n` or `\r\n`, or `None` at
    /// EOF. Invalid UTF-8 is decoded lossily.
    fn next_line(&mut self) -> Option<String> {
        if self.ended {
            return None;
        }
        let mut buf = Vec::new();
        loop {
            match self.input.read_until(b'\n', &mut buf) {
                Ok(0) => {
                    self.ended = true;
                    return None;
                }
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.ended = true;
                    return None;
                }
            }
        }
        if buf.ends_with(b"\n") {
            buf.pop();
            if buf.ends_with(b"\r") {
                buf.pop();
            }
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Shows `label` and reads the answer, returning `""` once input has ended.
    fn ask(&mut self, c: &mut Console, label: &str) -> String {
        c.write_out(label);
        self.next_line().unwrap_or_default()
    }

    /// Fails once a question has found input ended, so retry loops cannot spin
    /// forever on piped input.
    pub fn fail_if_ended(&self) -> Result<()> {
        if self.ended {
            bail!(INPUT_ENDED);
        }
        Ok(())
    }

    /// A trimmed answer; an empty one gives `default`, or `""` without one.
    pub fn text(&mut self, c: &mut Console, question: &str, default: Option<&str>) -> String {
        let default = default.unwrap_or("");
        let suffix = if default.is_empty() {
            String::new()
        } else {
            format!(" ({default})")
        };
        let line = self.ask(c, &format!("  ? {question}{suffix} "));
        match trim_answer(&line) {
            "" => default.to_owned(),
            answer => answer.to_owned(),
        }
    }

    /// A non-empty answer, asking again until one is entered.
    pub fn required(&mut self, c: &mut Console, question: &str) -> Result<String> {
        self.required_with_default(c, question, None)
    }

    /// A non-empty answer with an optional prefilled default.
    pub fn required_with_default(
        &mut self,
        c: &mut Console,
        question: &str,
        default: Option<&str>,
    ) -> Result<String> {
        loop {
            let answer = self.text(c, question, default);
            self.fail_if_ended()?;
            if !answer.is_empty() {
                return Ok(answer);
            }
            c.plain("    (required)");
        }
    }

    /// Prompts until `parse` accepts the trimmed answer (or default).
    pub fn validated<T>(
        &mut self,
        c: &mut Console,
        question: &str,
        default: Option<&str>,
        parse: impl Fn(&str) -> Result<T>,
    ) -> Result<T> {
        loop {
            let answer = self.text(c, question, default);
            self.fail_if_ended()?;
            match parse(&answer) {
                Ok(value) => return Ok(value),
                Err(err) => {
                    c.plain(&format!("    {err}"));
                }
            }
        }
    }

    /// A password, kept exactly as typed apart from its line ending. On a
    /// terminal it is read with echo off.
    pub fn password(&mut self, c: &mut Console, label: &str) -> Result<String> {
        c.write_out(&format!("  ? {label} "));
        let answer = if self.tty {
            // rpassword reads the terminal itself and echoes the newline.
            match rpassword::read_password() {
                Ok(answer) => answer,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    self.ended = true;
                    c.write_out("\n");
                    bail!(INPUT_ENDED);
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            let answer = self.next_line();
            c.write_out("\n");
            let Some(answer) = answer else {
                bail!(INPUT_ENDED);
            };
            answer
        };
        Ok(answer.trim_end_matches(['\r', '\n']).to_owned())
    }

    /// One of `options`, lower-cased, asking again until the answer matches.
    pub fn choice(&mut self, c: &mut Console, question: &str, options: &[&str]) -> Result<String> {
        self.choice_with_default(c, question, options, None)
    }

    /// One of `options`, lower-cased, with an optional default accepted on an
    /// empty line.
    pub fn choice_with_default(
        &mut self,
        c: &mut Console,
        question: &str,
        options: &[&str],
        default: Option<&str>,
    ) -> Result<String> {
        let prompt = format!("{question} ({})", options.join("/"));
        loop {
            let answer = self.text(c, &prompt, default).to_ascii_lowercase();
            self.fail_if_ended()?;
            if options.contains(&answer.as_str()) {
                return Ok(answer);
            }
            c.plain(&format!("    please enter one of: {}", options.join(", ")));
        }
    }

    /// A port number from 1 to 65535, defaulting to `default`.
    pub fn port(&mut self, c: &mut Console, default: u16) -> Result<u16> {
        let default = default.to_string();
        self.validated(c, "Port", Some(&default), |answer| {
            answer
                .parse::<u16>()
                .ok()
                .filter(|&port| port > 0)
                .ok_or_else(|| anyhow!("enter a port number between 1 and 65535"))
        })
    }

    /// `y` or `yes` (case-insensitive) is yes, an empty answer is `default`,
    /// and anything else is no.
    pub fn yes_no(&mut self, c: &mut Console, question: &str, default: bool) -> bool {
        let suffix = if default { "(Y/n)" } else { "(y/N)" };
        let line = self.ask(c, &format!("  ? {question} {suffix} "));
        match trim_answer(&line) {
            "" => default,
            answer => answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::cli::logger::SharedBuf;
    use crate::cli::style::Style;

    fn prompter(input: &str) -> Prompter {
        Prompter::new(Box::new(Cursor::new(input.as_bytes().to_vec())), false)
    }

    fn asked<T>(input: &str, ask: impl FnOnce(&mut Prompter, &mut Console) -> T) -> (T, String) {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut console = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);
        let result = ask(&mut prompter(input), &mut console);
        assert_eq!(err.contents(), "", "nothing goes to stderr");
        (result, out.contents())
    }

    #[test]
    fn next_line_reads_lf_crlf_and_eof() {
        let mut p = prompter("a\nb\r\nlast");
        assert_eq!(p.next_line().as_deref(), Some("a"));
        assert_eq!(p.next_line().as_deref(), Some("b"));
        assert_eq!(p.next_line().as_deref(), Some("last"));
        assert_eq!(p.next_line(), None);
        assert_eq!(p.next_line(), None);
    }

    #[test]
    fn next_line_decodes_invalid_utf8_lossily() {
        let mut p = Prompter::new(Box::new(Cursor::new(b"\xffa\xc3\xa9\n".to_vec())), false);
        assert_eq!(p.next_line().as_deref(), Some("\u{fffd}aé"));
    }

    #[test]
    fn text_shows_default_and_trims_answer() {
        let (answer, out) = asked(" \n", |p, c| p.text(c, "Host", Some("localhost")));
        assert_eq!(
            (answer.as_str(), out.as_str()),
            ("localhost", "  ? Host (localhost) ")
        );
        let (answer, out) = asked("\u{feff}  h x \t\n", |p, c| p.text(c, "Host", None));
        assert_eq!((answer.as_str(), out.as_str()), ("h x", "  ? Host "));
        let (answer, out) = asked("a\n", |p, c| p.text(c, "Host", Some("")));
        assert_eq!((answer.as_str(), out.as_str()), ("a", "  ? Host "));
    }

    #[test]
    fn required_repeats_until_answered_or_uses_default() {
        let (answer, out) = asked("\n  \nok\n", |p, c| p.required(c, "Name").unwrap());
        assert_eq!(answer, "ok");
        assert_eq!(
            out,
            "  ? Name     (required)\n  ? Name     (required)\n  ? Name "
        );

        let (answer, out) = asked("\n", |p, c| {
            p.required_with_default(c, "Host", Some("db.corp")).unwrap()
        });
        assert_eq!(answer, "db.corp");
        assert_eq!(out, "  ? Host (db.corp) ");

        let (err, _) = asked("", |p, c| p.required(c, "Name").unwrap_err());
        assert_eq!(err.to_string(), INPUT_ENDED);

        let (err, _) = asked("", |p, c| {
            p.required_with_default(c, "Host", Some("db.corp"))
                .unwrap_err()
        });
        assert_eq!(err.to_string(), INPUT_ENDED);
    }

    #[test]
    fn password_preserves_spaces_and_drops_line_ending() {
        let (answer, out) = asked(" p w \r\nnext\n", |p, c| p.password(c, "Password").unwrap());
        assert_eq!(
            (answer.as_str(), out.as_str()),
            (" p w ", "  ? Password \n")
        );

        let (err, _) = asked("", |p, c| p.password(c, "Password").unwrap_err());
        assert_eq!(err.to_string(), INPUT_ENDED);
    }

    #[test]
    fn choice_matches_case_insensitively_and_supports_default() {
        let options = ["postgres", "sqlserver", "oracle"];
        let (answer, out) = asked("MySQL\nPostgres\n", |p, c| {
            p.choice(c, "Database type", &options).unwrap()
        });
        assert_eq!(answer, "postgres");
        assert!(out.contains("please enter one of: postgres, sqlserver, oracle"));

        let (answer, out) = asked("\n", |p, c| {
            p.choice_with_default(c, "Database type", &options, Some("oracle"))
                .unwrap()
        });
        assert_eq!(answer, "oracle");
        assert_eq!(
            out,
            "  ? Database type (postgres/sqlserver/oracle) (oracle) "
        );
    }

    #[test]
    fn port_accepts_decimal_u16_only() {
        let (port, out) = asked("0\n-5\n1.5\n0x50\n70000\n5433\n", |p, c| {
            p.port(c, 5432).unwrap()
        });
        assert_eq!(port, 5433);
        let retry = "  ? Port (5432)     enter a port number between 1 and 65535\n";
        assert_eq!(out, format!("{}  ? Port (5432) ", retry.repeat(5)));

        let (port, _) = asked("\n", |p, c| p.port(c, 1521).unwrap());
        assert_eq!(port, 1521);

        let (err, _) = asked("abc", |p, c| p.port(c, 0).unwrap_err());
        assert_eq!(err.to_string(), INPUT_ENDED);
    }

    #[test]
    fn yes_no_reads_y_or_yes_in_any_case() {
        for (input, default, want) in [
            ("Y\n", false, true),
            ("yes\n", false, true),
            ("n\n", true, false),
            ("yep\n", true, false),
            ("\n", true, true),
            ("\n", false, false),
            ("", true, true),
            ("", false, false),
        ] {
            let (answer, _) = asked(input, |p, c| p.yes_no(c, "Go?", default));
            assert_eq!(answer, want, "{input:?} with default {default}");
        }
    }
}
