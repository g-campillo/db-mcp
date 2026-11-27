//! The CLI's console output, the port of logger.ts.
//!
//! Every message is written in one piece and flushed straight away. Write and
//! flush errors are ignored, so a closed pipe never stops or panics the CLI.

use std::io::{self, Write};
#[cfg(test)]
use std::{cell::RefCell, rc::Rc};

use super::style::Style;

const INDENT: &str = "  ";

/// Where the CLI prints: stdout, stderr and the style for both.
pub struct Console {
    out: Box<dyn Write>,
    err: Box<dyn Write>,
    style: Style,
}

impl Console {
    pub fn new(out: Box<dyn Write>, err: Box<dyn Write>, style: Style) -> Self {
        Console { out, err, style }
    }

    /// The process's stdout and stderr, coloured when chalk would colour them.
    pub fn stdio() -> Self {
        Self::new(
            Box::new(io::stdout()),
            Box::new(io::stderr()),
            Style::logger(),
        )
    }

    pub fn style(&self) -> Style {
        self.style
    }

    pub fn info(&mut self, msg: &str) {
        let line = format!("{INDENT}{} {msg}\n", self.style.cyan("i"));
        self.write_out(&line);
    }

    pub fn success(&mut self, msg: &str) {
        let line = format!("{INDENT}{} {msg}\n", self.style.green("✔"));
        self.write_out(&line);
    }

    pub fn warn(&mut self, msg: &str) {
        let line = format!("{INDENT}{} {msg}\n", self.style.yellow("!"));
        self.write_out(&line);
    }

    /// Written to stderr, as console.error did.
    pub fn error(&mut self, msg: &str) {
        let line = format!("{INDENT}{} {msg}\n", self.style.red("✘"));
        self.write_err(&line);
    }

    pub fn dim(&mut self, msg: &str) {
        let line = format!("{INDENT}{}\n", self.style.dim(msg));
        self.write_out(&line);
    }

    /// `msg` and a newline; `plain("")` prints an empty line.
    pub fn plain(&mut self, msg: &str) {
        self.write_out(&format!("{msg}\n"));
    }

    /// Written to stderr, not stdout: `db-mcp serve` reaches the CLI too, and
    /// there stdout is the JSON-RPC stream. A terminal shows both streams
    /// either way.
    pub fn banner(&mut self, version: &str) {
        let title = self.style.bold_cyan(&format!("db-mcp v{version}"));
        self.write_err(&format!("\n{INDENT}{title}\n\n"));
    }

    /// A fenced block of config for the user to copy, e.g. an .mcp.json
    /// snippet.
    pub fn snippet(&mut self, lines: &[&str]) {
        let fence = self.style.dim("│");
        for line in lines {
            self.write_out(&format!("{INDENT}{fence} {line}\n"));
        }
    }

    /// Writes `s` to stdout as it is, e.g. a prompt's label or the overview.
    pub fn write_out(&mut self, s: &str) {
        write_and_flush(&mut self.out, s);
    }

    /// Writes `s` to stderr as it is.
    pub fn write_err(&mut self, s: &str) {
        write_and_flush(&mut self.err, s);
    }
}

fn write_and_flush(stream: &mut dyn Write, s: &str) {
    // Ignored on purpose: there is nowhere left to report a failed write.
    let _ = stream.write_all(s.as_bytes());
    let _ = stream.flush();
}

/// An in-memory stream whose clones share one buffer, so a test can hand one
/// clone to a [`Console`] and read what was printed from another.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SharedBuf(Rc<RefCell<Vec<u8>>>);

#[cfg(test)]
impl SharedBuf {
    /// Everything written so far.
    pub(crate) fn contents(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).expect("the console writes UTF-8")
    }
}

#[cfg(test)]
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io;
    use std::rc::Rc;

    use super::*;

    const COLOUR: Style = Style { enabled: true };

    /// What one call printed: (stdout, stderr).
    fn printed(style: Style, call: impl FnOnce(&mut Console)) -> (String, String) {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut console = Console::new(Box::new(out.clone()), Box::new(err.clone()), style);
        call(&mut console);
        (out.contents(), err.contents())
    }

    fn stdout(s: &str) -> (String, String) {
        (s.to_owned(), String::new())
    }

    fn stderr(s: &str) -> (String, String) {
        (String::new(), s.to_owned())
    }

    // Expected output was captured from logger.ts with FORCE_COLOR=0 and 1.

    #[test]
    fn plain_console_prints_each_message_to_its_stream() {
        let p = Style::PLAIN;
        assert_eq!(printed(p, |c| c.info("hi there")), stdout("  i hi there\n"));
        assert_eq!(printed(p, |c| c.info("a\nb")), stdout("  i a\nb\n"));
        assert_eq!(printed(p, |c| c.success("done")), stdout("  ✔ done\n"));
        assert_eq!(printed(p, |c| c.warn("careful")), stdout("  ! careful\n"));
        assert_eq!(printed(p, |c| c.error("broken")), stderr("  ✘ broken\n"));
        assert_eq!(printed(p, |c| c.dim("quiet")), stdout("  quiet\n"));
        assert_eq!(printed(p, |c| c.dim("a\nb")), stdout("  a\nb\n"));
        assert_eq!(printed(p, |c| c.plain("as is")), stdout("as is\n"));
        assert_eq!(printed(p, |c| c.plain("")), stdout("\n"));
        assert_eq!(
            printed(p, |c| c.banner("1.0.0")),
            stderr("\n  db-mcp v1.0.0\n\n")
        );
        assert_eq!(
            printed(p, |c| c.snippet(&["{", "  \"x\": 1", "}"])),
            stdout("  │ {\n  │   \"x\": 1\n  │ }\n")
        );
    }

    #[test]
    fn coloured_console_prints_chalks_codes() {
        let c = COLOUR;
        assert_eq!(
            printed(c, |c| c.info("hi there")),
            stdout("  \x1b[36mi\x1b[39m hi there\n")
        );
        assert_eq!(
            printed(c, |c| c.info("a\nb")),
            stdout("  \x1b[36mi\x1b[39m a\nb\n")
        );
        assert_eq!(
            printed(c, |c| c.success("done")),
            stdout("  \x1b[32m✔\x1b[39m done\n")
        );
        assert_eq!(
            printed(c, |c| c.warn("careful")),
            stdout("  \x1b[33m!\x1b[39m careful\n")
        );
        assert_eq!(
            printed(c, |c| c.error("broken")),
            stderr("  \x1b[31m✘\x1b[39m broken\n")
        );
        assert_eq!(
            printed(c, |c| c.dim("quiet")),
            stdout("  \x1b[2mquiet\x1b[22m\n")
        );
        assert_eq!(
            printed(c, |c| c.dim("a\nb")),
            stdout("  \x1b[2ma\x1b[22m\n\x1b[2mb\x1b[22m\n")
        );
        assert_eq!(printed(c, |c| c.plain("as is")), stdout("as is\n"));
        assert_eq!(printed(c, |c| c.plain("")), stdout("\n"));
        assert_eq!(
            printed(c, |c| c.banner("1.0.0")),
            stderr("\n  \x1b[1m\x1b[36mdb-mcp v1.0.0\x1b[39m\x1b[22m\n\n")
        );
        assert_eq!(
            printed(c, |c| c.snippet(&["{", "  \"x\": 1", "}"])),
            stdout("  \x1b[2m│\x1b[22m {\n  \x1b[2m│\x1b[22m   \"x\": 1\n  \x1b[2m│\x1b[22m }\n")
        );
    }

    #[test]
    fn raw_writes_go_out_unchanged() {
        assert_eq!(printed(COLOUR, |c| c.write_out("Name: ")), stdout("Name: "));
        assert_eq!(printed(COLOUR, |c| c.write_err("a\nb")), stderr("a\nb"));
        assert_eq!(printed(COLOUR, |c| c.snippet(&[])), stdout(""));
    }

    #[test]
    fn console_reports_its_style() {
        assert_eq!(
            printed(COLOUR, |c| assert_eq!(c.style(), COLOUR)),
            stdout("")
        );
        assert_eq!(
            printed(Style::PLAIN, |c| assert_eq!(c.style(), Style::PLAIN)),
            stdout("")
        );
    }

    #[test]
    fn banner_shows_the_crate_version() {
        assert_eq!(
            printed(Style::PLAIN, |c| c.banner(crate::VERSION)),
            stderr("\n  db-mcp v1.0.0\n\n")
        );
    }

    /// Holds written bytes back until flush, as a buffered stream would.
    #[derive(Clone, Default)]
    struct Buffered {
        pending: Rc<RefCell<Vec<u8>>>,
        flushed: SharedBuf,
    }

    impl Write for Buffered {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.pending.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let pending = std::mem::take(&mut *self.pending.borrow_mut());
            self.flushed.write_all(&pending)
        }
    }

    /// A Console method to call, and its name for failure messages.
    type Call<'a> = (&'a str, &'a dyn Fn(&mut Console));

    #[test]
    fn every_write_is_flushed() {
        let out = Buffered::default();
        let err = Buffered::default();
        let mut c = Console::new(Box::new(out.clone()), Box::new(err.clone()), COLOUR);
        let calls: [Call; 11] = [
            ("info", &|c| c.info("m")),
            ("success", &|c| c.success("m")),
            ("warn", &|c| c.warn("m")),
            ("error", &|c| c.error("m")),
            ("dim", &|c| c.dim("m")),
            ("plain", &|c| c.plain("m")),
            ("banner", &|c| c.banner("1.0.0")),
            ("snippet", &|c| c.snippet(&["m"])),
            ("write_out", &|c| c.write_out("m")),
            ("write_err", &|c| c.write_err("m")),
            ("plain empty", &|c| c.plain("")),
        ];
        for (name, call) in calls {
            let before = out.flushed.contents().len() + err.flushed.contents().len();
            call(&mut c);
            let after = out.flushed.contents().len() + err.flushed.contents().len();
            assert!(after > before, "{name} printed nothing that was flushed");
            assert!(
                out.pending.borrow().is_empty(),
                "{name} left stdout unflushed"
            );
            assert!(
                err.pending.borrow().is_empty(),
                "{name} left stderr unflushed"
            );
        }
    }

    /// A stream that has gone away, like a closed pipe.
    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn write_errors_are_ignored() {
        let mut c = Console::new(Box::new(Closed), Box::new(Closed), COLOUR);
        c.info("m");
        c.success("m");
        c.warn("m");
        c.error("m");
        c.dim("m");
        c.plain("m");
        c.banner("1.0.0");
        c.snippet(&["m", "n"]);
        c.write_out("m");
        c.write_err("m");
    }
}
