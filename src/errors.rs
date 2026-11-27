//! Turns an error into a message worth showing, the port of the TypeScript
//! build's src/errors.ts.

/// The message worth showing for an error, never empty: the error's own
/// message; if that is empty, the distinct non-empty messages of its causes
/// joined with "; "; if there are none, "Error".
///
/// Node's AggregateError (pg's refused connection) had an empty message with
/// the reasons in sub-errors; Rust drivers report causes as a source chain,
/// so the chain plays that role.
pub fn error_message(err: &anyhow::Error) -> String {
    let own = err.to_string();
    if !own.is_empty() {
        return own;
    }
    let mut causes: Vec<String> = Vec::new();
    for cause in err.chain().skip(1) {
        let message = cause.to_string();
        if !message.is_empty() && !causes.contains(&message) {
            causes.push(message);
        }
    }
    if causes.is_empty() {
        "Error".to_owned()
    } else {
        causes.join("; ")
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::io;

    use anyhow::anyhow;

    use super::*;

    /// An error with a fixed message and an optional cause.
    #[derive(Debug)]
    struct Layer {
        message: &'static str,
        cause: Option<Box<dyn Error + Send + Sync>>,
    }

    impl fmt::Display for Layer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.message)
        }
    }

    impl Error for Layer {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.cause.as_deref().map(|e| e as &(dyn Error + 'static))
        }
    }

    fn leaf(message: &'static str) -> Layer {
        Layer {
            message,
            cause: None,
        }
    }

    fn over(message: &'static str, cause: impl Error + Send + Sync + 'static) -> Layer {
        Layer {
            message,
            cause: Some(Box::new(cause)),
        }
    }

    fn message(err: impl Error + Send + Sync + 'static) -> String {
        error_message(&anyhow::Error::new(err))
    }

    #[test]
    fn returns_a_plain_errors_message() {
        assert_eq!(error_message(&anyhow!("boom")), "boom");
    }

    #[test]
    fn an_empty_message_gives_way_to_its_cause() {
        // What a refused connection looks like once a driver wraps it.
        let refused = io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "connect ECONNREFUSED 127.0.0.1:5432",
        );
        assert_eq!(
            message(over("", refused)),
            "connect ECONNREFUSED 127.0.0.1:5432"
        );
        assert_eq!(error_message(&anyhow!("reason").context("")), "reason");
    }

    #[test]
    fn joins_every_cause_under_empty_layers() {
        assert_eq!(message(over("", over("", over("a", leaf("b"))))), "a; b");
    }

    #[test]
    fn collapses_identical_causes() {
        assert_eq!(
            message(over("", over("same", over("", leaf("same"))))),
            "same"
        );
    }

    #[test]
    fn falls_back_to_error_when_there_is_nothing_else() {
        assert_eq!(message(leaf("")), "Error");
        assert_eq!(message(over("", leaf(""))), "Error");
    }

    #[test]
    fn formats_messages_given_as_strings_and_values() {
        assert_eq!(error_message(&anyhow!("just a string")), "just a string");
        assert_eq!(error_message(&anyhow!("{}", 42)), "42");
    }

    #[test]
    fn keeps_its_own_message_over_its_causes() {
        let err = anyhow!("inner").context("outer explanation");
        assert_eq!(error_message(&err), "outer explanation");
    }
}
