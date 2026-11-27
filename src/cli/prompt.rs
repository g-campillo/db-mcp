//! Interactive prompts, the port of prompt.ts.
//!
//! One [`Prompter`] serves a whole command and reads its answers through one
//! line reader, so every piped line is handed out in order, one per question:
//! the TypeScript build had to queue Node's readline lines to get the same.
//! Labels go to stdout through the console; answers are never echoed back.

use std::io::{self, BufRead, IsTerminal as _};

use anyhow::{Result, bail};

use super::logger::Console;
use crate::js::{js_string_to_number, js_trim};

/// Why a question that needs an answer failed: the TypeScript build asked
/// again forever once input had ended.
const INPUT_ENDED: &str = "input ended before every question was answered";

/// Asks the questions of one command and reads the answers.
pub struct Prompter {
    input: Box<dyn BufRead>,
    /// Whether input is a terminal, where a password is read with echo off.
    tty: bool,
    /// Input has ended: every later line is `None`.
    ended: bool,
    /// The last line ended with `\r`, so a `\n` right after it is part of
    /// that line ending and not an empty line.
    after_cr: bool,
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
            after_cr: false,
        }
    }

    /// The next line, without its ending, or `None` once input has ended.
    /// A line ends at `\n`, `\r\n` or a lone `\r`, as in Node's readline,
    /// and a last line with no ending still counts.
    fn next_line(&mut self) -> Option<String> {
        if self.ended {
            return None;
        }
        // Checked now rather than straight after the `\r`, so that a line
        // ending in `\r` is answered without waiting for more input.
        if std::mem::take(&mut self.after_cr) && self.peek_byte() == Some(b'\n') {
            self.input.consume(1);
        }
        let mut line = Vec::new();
        loop {
            let Some(byte) = self.peek_byte() else {
                self.ended = true;
                if line.is_empty() {
                    return None;
                }
                break;
            };
            self.input.consume(1);
            match byte {
                b'\n' => break,
                b'\r' => {
                    self.after_cr = true;
                    break;
                }
                _ => line.push(byte),
            }
        }
        Some(String::from_utf8_lossy(&line).into_owned())
    }

    /// The next byte of input, left unread; `None` at the end of input. A
    /// read error ends input too.
    fn peek_byte(&mut self) -> Option<u8> {
        loop {
            match self.input.fill_buf() {
                Ok(buf) => return buf.first().copied(),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }

    /// Shows `label` and reads the answer: `""` once input has ended.
    fn ask(&mut self, c: &mut Console, label: &str) -> String {
        c.write_out(label);
        self.next_line().unwrap_or_default()
    }

    /// Fails when input has ended, as there is no answer left to ask for.
    fn fail_if_ended(&self) -> Result<()> {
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
        match js_trim(&line) {
            "" => default.to_owned(),
            answer => answer.to_owned(),
        }
    }

    /// A non-empty answer, asking again until there is one.
    pub fn required(&mut self, c: &mut Console, question: &str) -> Result<String> {
        loop {
            let answer = self.text(c, question, None);
            if !answer.is_empty() {
                return Ok(answer);
            }
            self.fail_if_ended()?;
            c.plain("    (required)");
        }
    }

    /// A password, kept exactly as typed apart from its line ending. On a
    /// terminal it is read with echo off.
    pub fn password(&mut self, c: &mut Console, label: &str) -> Result<String> {
        c.write_out(&format!("  ? {label} "));
        let answer = if self.tty {
            // rpassword reads the terminal itself and ends the line there.
            match rpassword::read_password() {
                Ok(answer) => answer,
                // Ctrl-D on an empty line ends input, as it closed the
                // TypeScript build's readline.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    self.ended = true;
                    c.write_out("\n");
                    String::new()
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            let answer = self.next_line().unwrap_or_default();
            c.write_out("\n");
            answer
        };
        Ok(answer.trim_end_matches(['\r', '\n']).to_owned())
    }

    /// One of `options`, lower-cased, asking again until the answer is one.
    pub fn choice(&mut self, c: &mut Console, question: &str, options: &[&str]) -> Result<String> {
        let question = format!("{question} ({})", options.join("/"));
        loop {
            let answer = self.text(c, &question, None).to_lowercase();
            if options.contains(&answer.as_str()) {
                return Ok(answer);
            }
            self.fail_if_ended()?;
            c.plain(&format!("    please enter one of: {}", options.join(", ")));
        }
    }

    /// A port number, read as `Number()` reads it, asking again until it is
    /// a whole number from 1 to 65535.
    pub fn port(&mut self, c: &mut Console, default: u16) -> Result<u16> {
        let default = default.to_string();
        loop {
            let n = js_string_to_number(&self.text(c, "Port", Some(&default)));
            if n.fract() == 0.0 && n > 0.0 && n <= f64::from(u16::MAX) {
                return Ok(n as u16);
            }
            self.fail_if_ended()?;
            c.plain("    enter a positive port number");
        }
    }

    /// `y` or `yes` in any case is yes, an empty answer is `default`, and
    /// anything else is no.
    pub fn yes_no(&mut self, c: &mut Console, question: &str, default: bool) -> bool {
        let suffix = if default { "(Y/n)" } else { "(y/N)" };
        let line = self.ask(c, &format!("  ? {question} {suffix} "));
        match js_trim(&line) {
            "" => default,
            answer => answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Cursor};

    use super::*;
    use crate::cli::logger::SharedBuf;
    use crate::cli::style::Style;

    fn prompter(input: &str) -> Prompter {
        Prompter::new(Box::new(Cursor::new(input.as_bytes().to_vec())), false)
    }

    /// Asks with a prompter reading `input`: the result and what reached
    /// stdout. Nothing may reach stderr.
    fn asked<T>(input: &str, ask: impl FnOnce(&mut Prompter, &mut Console) -> T) -> (T, String) {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut console = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);
        let result = ask(&mut prompter(input), &mut console);
        assert_eq!(err.contents(), "", "nothing goes to stderr");
        (result, out.contents())
    }

    fn lines(mut p: Prompter) -> Vec<Option<String>> {
        let mut seen = Vec::new();
        loop {
            let line = p.next_line();
            let done = line.is_none();
            seen.push(line);
            if done {
                // And it stays ended.
                assert_eq!(p.next_line(), None);
                return seen;
            }
        }
    }

    fn some(lines: &[&str]) -> Vec<Option<String>> {
        lines
            .iter()
            .map(|l| Some((*l).to_owned()))
            .chain([None])
            .collect()
    }

    // The expected stdout of each prompt was captured from prompt.ts with
    // the same piped input.

    #[test]
    fn next_line_ends_lines_where_node_readline_does() {
        assert_eq!(lines(prompter("a\nb\r\nc\rd")), some(&["a", "b", "c", "d"]));
        assert_eq!(lines(prompter("")), some(&[]));
        assert_eq!(lines(prompter("last")), some(&["last"]));
        assert_eq!(lines(prompter("\n\r\n\r\r")), some(&["", "", "", ""]));
        assert_eq!(lines(prompter("a\r")), some(&["a"]));
    }

    #[test]
    fn next_line_joins_a_crlf_split_across_reads() {
        let input = BufReader::with_capacity(1, Cursor::new(b"a\r\nb\r\n\nc".to_vec()));
        let p = Prompter::new(Box::new(input), false);
        assert_eq!(lines(p), some(&["a", "b", "", "c"]));
    }

    #[test]
    fn next_line_decodes_invalid_utf8_lossily() {
        let input = Cursor::new(b"\xffa\xc3\xa9\n".to_vec());
        assert_eq!(
            lines(Prompter::new(Box::new(input), false)),
            some(&["\u{fffd}aé"])
        );
    }

    #[test]
    fn text_shows_a_default_and_trims_the_answer() {
        let (answer, out) = asked(" \n", |p, c| p.text(c, "Host", Some("localhost")));
        assert_eq!(
            (answer.as_str(), out.as_str()),
            ("localhost", "  ? Host (localhost) ")
        );
        let (answer, out) = asked("\u{feff}  h x \t\n", |p, c| p.text(c, "Host", None));
        assert_eq!((answer.as_str(), out.as_str()), ("h x", "  ? Host "));
        let (answer, out) = asked("a\n", |p, c| p.text(c, "Host", Some("")));
        assert_eq!((answer.as_str(), out.as_str()), ("a", "  ? Host "));
        // U+0085 is not JavaScript whitespace.
        let (answer, _) = asked("\u{85}\n", |p, c| p.text(c, "Host", Some("d")));
        assert_eq!(answer, "\u{85}");
    }

    #[test]
    fn text_gives_the_default_once_input_has_ended() {
        let (answer, out) = asked("", |p, c| p.text(c, "Host", Some("dflt")));
        assert_eq!(
            (answer.as_str(), out.as_str()),
            ("dflt", "  ? Host (dflt) ")
        );
        let (answer, _) = asked("", |p, c| p.text(c, "Host", None));
        assert_eq!(answer, "");
    }

    #[test]
    fn required_asks_until_it_gets_an_answer() {
        let (answer, out) = asked("\n  \nok\n", |p, c| p.required(c, "Name").unwrap());
        assert_eq!(answer, "ok");
        assert_eq!(
            out,
            "  ? Name     (required)\n  ? Name     (required)\n  ? Name "
        );
    }

    #[test]
    fn required_fails_once_input_has_ended() {
        let (err, out) = asked("", |p, c| p.required(c, "Name").unwrap_err());
        assert_eq!(err.to_string(), INPUT_ENDED);
        assert_eq!(out, "  ? Name ");
        let (err, out) = asked("\n", |p, c| p.required(c, "Name").unwrap_err());
        assert_eq!(err.to_string(), INPUT_ENDED);
        assert_eq!(out, "  ? Name     (required)\n  ? Name ");
    }

    #[test]
    fn password_keeps_every_space_and_drops_the_line_ending() {
        let (answer, out) = asked(" p w \r\nnext\n", |p, c| p.password(c, "Password").unwrap());
        assert_eq!(
            (answer.as_str(), out.as_str()),
            (" p w ", "  ? Password \n")
        );
        let (answer, out) = asked("", |p, c| p.password(c, "Password").unwrap());
        assert_eq!((answer.as_str(), out.as_str()), ("", "  ? Password \n"));
    }

    #[test]
    fn password_reads_the_next_queued_line() {
        let (answers, out) = asked("p\n\u{feff}x\n", |p, c| {
            (p.password(c, "Password").unwrap(), p.text(c, "Next", None))
        });
        assert_eq!(answers, ("p".to_owned(), "x".to_owned()));
        assert_eq!(out, "  ? Password \n  ? Next ");
    }

    #[test]
    fn choice_lower_cases_and_asks_again_until_it_matches() {
        let options = ["postgres", "sqlserver", "oracle"];
        let (answer, out) = asked("MySQL\nPostgres\n", |p, c| {
            p.choice(c, "Database type", &options).unwrap()
        });
        assert_eq!(answer, "postgres");
        assert_eq!(
            out,
            "  ? Database type (postgres/sqlserver/oracle)     please enter one of: postgres, sqlserver, oracle\n  ? Database type (postgres/sqlserver/oracle) "
        );
    }

    #[test]
    fn choice_fails_once_input_has_ended() {
        let options = ["a", "b"];
        let (err, out) = asked("c\n", |p, c| p.choice(c, "Pick", &options).unwrap_err());
        assert_eq!(err.to_string(), INPUT_ENDED);
        assert_eq!(
            out,
            "  ? Pick (a/b)     please enter one of: a, b\n  ? Pick (a/b) "
        );
    }

    #[test]
    fn port_takes_what_number_reads_as_a_port() {
        let (port, out) = asked("0\n-5\n1.5\nabc\n70000\n0x50\n", |p, c| {
            p.port(c, 5432).unwrap()
        });
        assert_eq!(port, 80);
        let retry = "  ? Port (5432)     enter a positive port number\n";
        assert_eq!(out, format!("{}  ? Port (5432) ", retry.repeat(5)));
        for (input, want) in [
            ("\n", 1521),
            ("", 1521),
            (" 1522 \n", 1522),
            ("65535\n", 65535),
            ("1e3\n", 1000),
        ] {
            let (port, _) = asked(input, |p, c| p.port(c, 1521).unwrap());
            assert_eq!(port, want, "{input:?}");
        }
    }

    #[test]
    fn port_fails_once_input_has_ended() {
        let (err, out) = asked("abc", |p, c| p.port(c, 5432).unwrap_err());
        assert_eq!(err.to_string(), INPUT_ENDED);
        assert_eq!(out, "  ? Port (5432) ");
    }

    #[test]
    fn yes_no_reads_y_or_yes_in_any_case() {
        for (input, default, want) in [
            ("Y\n", false, true),
            ("y\n", false, true),
            ("yes\n", false, true),
            ("YES\n", false, true),
            (" yEs \n", false, true),
            ("n\n", true, false),
            ("no\n", true, false),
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

    #[test]
    fn yes_no_shows_the_default_in_its_label() {
        let (_, out) = asked("\n", |p, c| p.yes_no(c, "Test it?", true));
        assert_eq!(out, "  ? Test it? (Y/n) ");
        let (_, out) = asked("\n", |p, c| p.yes_no(c, "Delete db-mcp/a?", false));
        assert_eq!(out, "  ? Delete db-mcp/a? (y/N) ");
    }
}
