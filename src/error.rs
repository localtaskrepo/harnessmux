use std::fmt;
use std::io::Write as _;

/// Everything harnessmux reports as a failure. The message says what was wrong and, where there is one, how to fix it.
#[derive(Debug)]
pub enum Error {
    /// A value the caller passed is not valid (unknown agent, option value, session name).
    Invalid(String),
    /// No session with that name in the registry.
    NoSession(String),
    /// The agent's program is missing or could not be started.
    Agent(String),
    /// The agent spoke ACP but refused or failed a request.
    Protocol(String),
    /// The agent refused to resume the session (`session/resume`, else `session/load`), such as one whose transcript is
    /// gone; the message is the agent's. Other refusals while the session starts (`initialize`, `authenticate`, config
    /// options) are [`Error::Protocol`].
    NotResumable(String),
    /// The system refused to start a program as the user's process limit is reached (`EAGAIN`); nothing was started, so
    /// the same start can work later. Any other failed start, such as a missing program, is another error.
    NoFreeProcess(String, std::io::Error),
    /// Files, sockets and processes.
    Io(String, std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Prints a line to stderr; one that can't be written, as when nobody reads stderr, is dropped (`eprintln!` panics then).
pub fn note_err(text: fmt::Arguments) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

impl Error {
    pub fn io(context: impl Into<String>, error: std::io::Error) -> Self {
        Self::Io(context.into(), error)
    }

    /// The error of a start the system refused for want of a free process, else what `other` makes of `error`.
    pub(crate) fn start(context: impl Into<String>, error: std::io::Error, other: impl FnOnce(String, std::io::Error) -> Self) -> Self {
        // `WouldBlock` is `EAGAIN`.
        if error.kind() == std::io::ErrorKind::WouldBlock { Self::NoFreeProcess(context.into(), error) } else { other(context.into(), error) }
    }

    /// The process exit code the CLI uses for this error (1 is a failed turn, 2 a cancelled one).
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Invalid(_) | Self::NoSession(_) => 64,
            Self::Agent(_) | Self::Protocol(_) | Self::NotResumable(_) | Self::NoFreeProcess(..) => 69,
            Self::Io(..) => 74,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::Agent(message) | Self::Protocol(message) | Self::NotResumable(message) => f.write_str(message),
            Self::NoSession(name) => write!(f, "no session named {name}; `harnessmux list` shows the sessions"),
            Self::NoFreeProcess(context, error) | Self::Io(context, error) => write!(f, "{context}: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NoFreeProcess(_, error) | Self::Io(_, error) => Some(error),
            _ => None,
        }
    }
}

impl From<agent_client_protocol::Error> for Error {
    fn from(error: agent_client_protocol::Error) -> Self {
        Self::Protocol(error.to_string())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use rustix::io::Errno;

    use super::*;

    #[test]
    fn only_a_start_the_system_refused_is_no_free_process() {
        let start = |code: Errno| Error::start("starting agent", code.into(), Error::Io);
        let refused = start(Errno::AGAIN);
        assert!(matches!(&refused, Error::NoFreeProcess(_, error) if error.raw_os_error() == Some(Errno::AGAIN.raw_os_error())), "{refused:?}");
        for code in [Errno::NOENT, Errno::ACCESS, Errno::MFILE, Errno::NOMEM] {
            assert!(matches!(start(code), Error::Io(..)), "{code}");
        }
    }
}
