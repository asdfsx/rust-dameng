//! Error types for the Dameng driver.

use dameng_protocol::error::ServerError;
use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Protocol-level failure (malformed frame, unsupported format, ...).
    Protocol(dameng_protocol::Error),
    /// Network / TLS I/O failure.
    Io(std::io::Error),
    /// The connection could not be established or was lost.
    ConnectionFailed(String),
    /// The server reported an error, or the driver raised one of the go-dm
    /// error codes: [`Error::code`] returns it. Server codes are negative
    /// (e.g. -2111 无效的表或视图名), driver codes positive (6001, 6038, ...).
    ServerError(ServerError),
    /// A value could not be decoded into the requested type.
    DecodeError(String),
    /// Operation on a client that is not connected.
    NotConnected,
    /// Invalid connection options.
    ConfigError(String),
    /// Operation timed out.
    Timeout(String),
    /// A single-row accessor found no rows.
    RowNotFound,
}

impl Error {
    /// The error code when this is a [`Error::ServerError`]: the server's
    /// negative code, or a `dameng_protocol::error::code` value.
    pub fn code(&self) -> Option<i32> {
        match self {
            Error::ServerError(e) => Some(e.code),
            _ => None,
        }
    }

    /// Whether this is a [`Error::ServerError`] with the given code.
    pub fn is_code(&self, code: i32) -> bool {
        self.code() == Some(code)
    }

    /// Whether the connection must be discarded after this error: the
    /// network path failed or timed out, so the frame stream is undefined.
    pub fn is_connection_error(&self) -> bool {
        matches!(self, Error::Io(_) | Error::Timeout(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Protocol(e) => write!(f, "protocol error: {e}"),
            Error::Io(e) => write!(f, "IO error: {e}"),
            Error::ConnectionFailed(s) => write!(f, "connection failed: {s}"),
            Error::ServerError(e) => write!(f, "{e}"),
            Error::DecodeError(s) => write!(f, "decode error: {s}"),
            Error::NotConnected => write!(f, "not connected"),
            Error::ConfigError(s) => write!(f, "config error: {s}"),
            Error::Timeout(s) => write!(f, "timeout: {s}"),
            Error::RowNotFound => write!(f, "no rows returned"),
        }
    }
}

impl std::error::Error for Error {}

impl From<dameng_protocol::Error> for Error {
    fn from(e: dameng_protocol::Error) -> Self {
        match e {
            dameng_protocol::Error::ServerError(se) => Error::ServerError(se),
            other => Error::Protocol(other),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<ServerError> for Error {
    fn from(e: ServerError) -> Self {
        Error::ServerError(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
