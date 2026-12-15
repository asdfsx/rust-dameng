//! Error types for the Dameng protocol.

use std::fmt;
use dameng_types::encoding::{decode_from_server, ServerEncoding};

/// An error reported by the server (or a driver error that carries one of
/// the go-dm error codes): a numeric code plus the text.
///
/// Server codes are negative (`-2106` 无效的表或视图名, `-6506` 只读事务,
/// `-2002` 语句未准备 ...); [`code`] lists the positive client-side codes.
/// Mirrors go-dm's `DmError{ErrCode, ErrText}` (za.go:88).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerError {
    /// Error code: negative for server errors, positive for driver errors.
    pub code: i32,
    /// Error text. Server texts are decoded with the session encoding.
    pub message: String,
}

impl ServerError {
    /// New error with a code and a message.
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    /// Build the error for a response frame whose `response_code` reports a
    /// failure. Payload layout: message length `u32` at 12, message bytes
    /// from 16 on (decoded with the session encoding); frames too short to
    /// carry a message yield an empty text.
    pub fn from_frame(code: i32, payload: &[u8], encoding: ServerEncoding) -> Self {
        let message = if payload.len() >= 16 {
            let len = u32::from_le_bytes([
                payload[12],
                payload[13],
                payload[14],
                payload[15],
            ]) as usize;
            let end = 16 + len;
            if len > 0 && end <= payload.len() {
                decode_error_text(encoding, &payload[16..end])
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        Self { code, message }
    }
}

/// Decode a server error message: UTF-8 first, then the session encoding.
fn decode_error_text(encoding: ServerEncoding, bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    decode_from_server(encoding, bytes)
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "server error {}", self.code)
        } else {
            write!(f, "server error {}: {}", self.code, self.message)
        }
    }
}

impl std::error::Error for ServerError {}

/// Driver-side error codes, identical to go-dm (za.go:20-87). Only the ones
/// this driver raises are listed.
pub mod code {
    /// DSN has an invalid format (9001).
    pub const DSN_INVALID_FORMAT: i32 = 9001;
    /// SSL initialization failed (20002).
    pub const INIT_SSL_FAILED: i32 = 20002;
    /// LOB data has been freed (20003).
    pub const LOB_FREED: i32 = 20003;
    /// Fatal error (20004).
    pub const FATAL_ERROR: i32 = 20004;
    /// Communication error (6001).
    pub const COMMUNICATION_ERROR: i32 = 6001;
    /// Message check error (6002).
    pub const MSG_CHECK_ERROR: i32 = 6002;
    /// Invalid time interval (6005).
    pub const INVALID_TIME_INTERVAL: i32 = 6005;
    /// Unsupported type (6006).
    pub const UNSUPPORTED_TYPE: i32 = 6006;
    /// Data conversion error (6007).
    pub const DATA_CONVERSION_ERROR: i32 = 6007;
    /// Invalid column type (6016).
    pub const INVALID_COLUMN_TYPE: i32 = 6016;
    /// Statement handle closed (6035).
    pub const STATEMENT_HANDLE_CLOSED: i32 = 6035;
    /// Invalid parameter value (6036).
    pub const INVALID_PARAMETER_VALUE: i32 = 6036;
    /// Invalid transaction isolation level (6038).
    pub const INVALID_TRAN_ISOLATION: i32 = 6038;
    /// Commit in auto-commit mode (6039).
    pub const COMMIT_IN_AUTOCOMMIT_MODE: i32 = 6039;
    /// Rollback in auto-commit mode (6040).
    pub const ROLLBACK_IN_AUTOCOMMIT_MODE: i32 = 6040;
    /// Connection closed or not established (6060).
    pub const CONNECTION_CLOSED: i32 = 6060;
    /// Data too long (6092).
    pub const DATA_TOO_LONG: i32 = 6092;
    /// Invalid connection (9008).
    pub const INVALID_CONN: i32 = 9008;
    /// Unsupported input parameter type (9009).
    pub const UNSUPPORTED_INPARAM_TYPE: i32 = 9009;
    /// Unsupported output parameter type (9010).
    pub const UNSUPPORTED_OUTPARAM_TYPE: i32 = 9010;
}

/// Server codes the driver acts on.
pub mod server_code {
    /// "SQL statement not prepared" (-2002): FETCH on a statement the server
    /// already finished or released.
    pub const STATEMENT_NOT_PREPARED: i32 = -2002;
    /// Result set exhausted (-7003): FETCH past the last row.
    pub const RESULT_SET_END: i32 = -7003;
    /// More result sets follow on this statement (go-dm EC_RN_EXCEED_ROWSET_SIZE,
    /// which it deliberately does not treat as an error, zq.go:725).
    pub const MORE_RESULTS: i32 = -7036;
}

/// Errors that can occur when parsing or building Dameng protocol messages.
#[derive(Debug)]
pub enum Error {
    /// Not enough bytes to parse a frame or message.
    Incomplete,
    /// Checksum mismatch in frame header.
    ChecksumMismatch,
    /// Invalid frame header (bad length, unknown version, etc.).
    InvalidFrame(String),
    /// Unknown message type.
    UnknownMessageType(u8),
    /// Failed to decode a string value.
    DecodeError(String),
    /// I/O error during read/write.
    Io(std::io::Error),
    /// Server returned an error (negative code), see [`ServerError`].
    ServerError(ServerError),
    /// LOB streaming operation failed (e.g. stream ended prematurely or invalid chunk).
    LobStreamError(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Incomplete => write!(f, "incomplete protocol data"),
            Error::ChecksumMismatch => write!(f, "checksum mismatch"),
            Error::InvalidFrame(s) => write!(f, "invalid frame: {s}"),
            Error::UnknownMessageType(t) => write!(f, "unknown message type: {t}"),
            Error::DecodeError(s) => write!(f, "decode error: {s}"),
            Error::Io(e) => write!(f, "IO error: {e}"),
            Error::ServerError(e) => write!(f, "{e}"),
            Error::LobStreamError(s) => write!(f, "LOB stream error: {s}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Result type alias for protocol operations.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Error response payload: message length (u32) at 12, text from 16 on.
    fn payload(text: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 16];
        p[12..16].copy_from_slice(&(text.len() as u32).to_le_bytes());
        p.extend_from_slice(text);
        p
    }

    #[test]
    fn server_error_decodes_text_and_displays_code() {
        let text = "无效的表或视图名[NOPE]".as_bytes();
        let e = ServerError::from_frame(-2111, &payload(text), ServerEncoding::Utf8);
        assert_eq!(e.code, -2111);
        assert_eq!(e.message, "无效的表或视图名[NOPE]");
        assert_eq!(e.to_string(), "server error -2111: 无效的表或视图名[NOPE]");
    }

    #[test]
    fn server_error_without_message_omits_separator() {
        let e = ServerError::from_frame(-2002, &[], ServerEncoding::Utf8);
        assert_eq!(e.to_string(), "server error -2002");
        // length present but zero
        let e = ServerError::from_frame(-2002, &payload(b""), ServerEncoding::Utf8);
        assert_eq!(e.message, "");
    }

    #[test]
    fn server_error_decodes_gb18030_text() {
        // GB18030 bytes for 无效 (CE DE D0%A7); a non-UTF-8 sequence.
        let e = ServerError::from_frame(-2111, &payload(&[0xCE, 0xDE, 0xD0, 0xA7]), ServerEncoding::Gb18030);
        assert_eq!(e.message, "无效");
    }

    #[test]
    fn client_codes_match_go_dm() {
        assert_eq!(code::INVALID_TRAN_ISOLATION, 6038);
        assert_eq!(code::STATEMENT_HANDLE_CLOSED, 6035);
        assert_eq!(code::COMMUNICATION_ERROR, 6001);
        assert_eq!(code::DATA_TOO_LONG, 6092);
        assert_eq!(code::UNSUPPORTED_INPARAM_TYPE, 9009);
        assert_eq!(server_code::STATEMENT_NOT_PREPARED, -2002);
    }
}
