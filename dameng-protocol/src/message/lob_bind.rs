//! Off-row LOB parameters (PUT_DATA, message type 14).
//!
//! A BLOB / CLOB parameter larger than [`DM_OFF_ROW_THRESHOLD`] is not
//! carried in the bind: its bytes are sent first, in chunks of at most
//! [`DM_LOB_CHUNK_SIZE`] (go-dm `dm_build_244`, zq.go:2543-2560), and the
//! bind then holds a zero-length placeholder for the parameter (go-dm
//! `ParamDataEnum_OFF_ROW`, zq.go:1230).
//!
//! Frame layout (captured from go-dm against DM 8.1.2.128):
//! ```text
//! 0   4   statement id (frame handle)
//! 4   1   message type 14
//! 20  2   parameter index (i16 LE), in the header area
//! 64  4   chunk length (i32 LE)
//! 68  4   -1 (i32 LE) when the server uses the extended LOB format
//!     N   chunk bytes
//! ```

use crate::frame::FRAME_HEADER_SIZE;
use super::bind::{BindParam, ParameterDirection};
use super::BIND_EXEC2;

/// Largest BLOB / CLOB parameter sent inside the bind (go-dm Dm_build_463).
pub const DM_OFF_ROW_THRESHOLD: usize = 2048;

/// Chunk size of off-row parameter data (go-dm Dm_build_466).
pub const DM_LOB_CHUNK_SIZE: usize = 16000;

/// Message type of PUT_DATA.
pub const DM_LOB_DATA_MSG_TYPE: u8 = 14;

/// Whether a parameter of wire type `dtype` (BLOB = 12, CLOB = 19) and
/// `length` bytes must be streamed ahead of the bind (go-dm isOffRow).
pub fn is_off_row(dtype: i32, length: usize) -> bool {
    matches!(dtype, 12 | 19) && length > DM_OFF_ROW_THRESHOLD
}

/// Declare a prepared statement's parameters ahead of streamed off-row
/// values (go-dm message 90, captured byte-for-byte against DM 8.1.2.128):
/// the body holds one descriptor per parameter — `io u8`, `type i32`,
/// `precision i32`, `scale i32`, no values — and the header area carries the
/// parameter count as `u16` at offset 0 (@20 of the frame). Without this
/// step the server drops the connection on the first PUT_DATA chunk.
pub fn encode_param_declarations(handle: u32, params: &[BindParam]) -> Vec<u8> {

    let mut payload = Vec::with_capacity(params.len() * 13);
    for param in params {
        payload.push(match param.direction {
            ParameterDirection::Input => 0,
            ParameterDirection::Output => 1,
            ParameterDirection::InputOutput => 2,
        });
        payload.extend_from_slice(&param.type_code.to_le_bytes());
        payload.extend_from_slice(&param.precision.to_le_bytes());
        payload.extend_from_slice(&param.scale.to_le_bytes());
    }
    let frame = crate::frame::Frame::new(BIND_EXEC2, handle, payload.len() as i32);
    let mut frame = frame.encode().to_vec();
    frame[20..22].copy_from_slice(&(params.len() as u16).to_le_bytes());
    frame.extend_from_slice(&payload);
    frame
}

/// One PUT_DATA frame carrying `chunk` of parameter `param_index` for
/// statement `handle`.
pub fn encode_lob_data_frame(handle: u32, param_index: i16, chunk: &[u8], new_lob_flag: bool) -> Vec<u8> {
    let body_len = 4 + if new_lob_flag { 4 } else { 0 } + chunk.len();
    let mut frame = vec![0u8; FRAME_HEADER_SIZE + body_len];
    frame[0..4].copy_from_slice(&handle.to_le_bytes());
    frame[4] = DM_LOB_DATA_MSG_TYPE;
    frame[6..10].copy_from_slice(&(body_len as i32).to_le_bytes());
    frame[19] = frame[..19].iter().fold(0u8, |acc, b| acc ^ b);
    frame[20..22].copy_from_slice(&param_index.to_le_bytes());
    let mut at = FRAME_HEADER_SIZE;
    frame[at..at + 4].copy_from_slice(&(chunk.len() as i32).to_le_bytes());
    at += 4;
    if new_lob_flag {
        frame[at..at + 4].copy_from_slice(&(-1i32).to_le_bytes());
        at += 4;
    }
    frame[at..at + chunk.len()].copy_from_slice(chunk);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_row_rule_matches_go_dm() {
        assert!(is_off_row(12, 2049)); // BLOB
        assert!(is_off_row(19, 3000)); // CLOB
        assert!(!is_off_row(12, 2048));
        assert!(!is_off_row(19, 0));
        assert!(!is_off_row(7, 100_000)); // INT never streams
        assert!(!is_off_row(13, 100_000)); // old, wrong CLOB code
    }

    #[test]
    fn put_data_frame_layout() {
        let frame = encode_lob_data_frame(0x2a, 1, &[0xaa, 0xbb, 0xcc, 0xdd], true);
        assert_eq!(frame.len(), FRAME_HEADER_SIZE + 12);
        assert_eq!(&frame[0..4], &0x2au32.to_le_bytes());
        assert_eq!(frame[4], 14);
        assert_eq!(frame[19], frame[..19].iter().fold(0u8, |acc, b| acc ^ b), "header checksum");
        assert_eq!(&frame[6..10], &12i32.to_le_bytes());
        assert_eq!(&frame[20..22], &1i16.to_le_bytes());
        assert_eq!(&frame[64..68], &4i32.to_le_bytes());
        assert_eq!(&frame[68..72], &(-1i32).to_le_bytes());
        assert_eq!(&frame[72..], &[0xaa, 0xbb, 0xcc, 0xdd]);

        let frame = encode_lob_data_frame(7, 0, &[1, 2], false);
        assert_eq!(frame.len(), FRAME_HEADER_SIZE + 6);
        assert_eq!(&frame[64..68], &2i32.to_le_bytes());
        assert_eq!(&frame[68..], &[1, 2]);
    }
}
