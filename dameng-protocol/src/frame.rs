//! 64-byte frame header for Dameng protocol messages.
//!
//! Layout (all multi-byte values are LITTLE ENDIAN):
//! ```text
//! Offset  Size  Field
//! 0       4     Handle (i32 LE)
//! 4       1     MsgType (u8)
//! 5       1     Reserved (0)
//! 6       4     BodyLen (i32 LE) - length of payload after header
//! 10      4     ResponseCode (i32 LE) - filled by server
//! 14      4     AffectedRows (i32 LE) - rows affected (for DML responses)
//! 18      1     CompressFlag (u8)
//! 19      1     Checksum (u8) - XOR of bytes 0-18
//! 20      44    Reserved (zeros)
//! 64      var   Payload body
//! ```

use bytes::{Buf, BufMut, BytesMut};

use crate::error::{Error, Result};

/// The size of the frame header in bytes.
pub const FRAME_HEADER_SIZE: usize = 64;

/// DM protocol frame header (64 bytes).
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// Statement/connection handle.
    pub handle: u32,
    /// Message type identifier.
    pub msg_type: u8,
    /// Length of the payload following this header.
    pub body_len: i32,
    /// Response code from server (0 for client messages).
    pub response_code: i32,
    /// Number of rows affected (for DML responses like INSERT/UPDATE/DELETE).
    /// Set by the server in ACK/EXEC_RESPONSE frames; 0 for non-DML.
    pub affected_rows: i32,
    /// Compression flag (0=none, 1=snappy, 2=zlib).
    pub compress_flag: u8,
    /// Update count for DML operations, stored in the reserved area
    /// at header offset 24 (int64 LE). Always 0 for non-DML.
    pub update_count: u64,
    /// Server encoding from header offset 28 (int32 LE).
    /// Used in STARTUP_RESPONSE. 0=GB18030, 1=UTF-8, 2=EUC-KR.
    pub server_encoding: u8,
    /// Raw reserved area bytes 20-63 — per-message parameters (execRetInfo
    /// for result responses, exec options for requests).
    pub header_area: [u8; 44],
}

impl Frame {
    /// Create a new frame header for client messages.
    pub fn new(msg_type: u8, handle: u32, body_len: i32) -> Self {
        Self {
            handle,
            msg_type,
            body_len,
            response_code: 0,
            affected_rows: 0,
            compress_flag: 0,
            update_count: 0,
            server_encoding: 0,
            header_area: [0; 44],
        }
    }

    /// Parse a frame header from a buffer.
    ///
    /// Returns `Err(Error::Incomplete)` if fewer than 64 bytes are available.
    /// Parse a frame header from a buffer.
    ///
    /// Returns `Err(Error::Incomplete)` if fewer than 64 bytes are available.
    pub fn parse(buf: &mut BytesMut) -> Result<Self> {
        if buf.len() < FRAME_HEADER_SIZE {
            return Err(Error::Incomplete);
        }

        // Compute XOR checksum of bytes 0-18 BEFORE consuming
        let mut calc_xor: u8 = 0;
        for i in 0..19 {
            calc_xor ^= buf[i];
        }

        let handle = buf.get_u32_le();
        let msg_type = buf.get_u8();
        let _reserved = buf.get_u8();
        let body_len = buf.get_i32_le();
        let response_code = buf.get_i32_le();
        let affected_rows = buf.get_i32_le();
        let compress_flag = buf.get_u8();
        let checksum = buf.get_u8();

        if calc_xor != checksum {
            return Err(Error::ChecksumMismatch);
        }

        // Parse update_count from the reserved area at header offset 24 (int64 LE).
        // Need to read from the raw buffer before advancing. buf currently has
        // cursor at byte 20 (after consuming 20 bytes).
        // Bytes [4..12] of the remaining 44-byte reserved area = absolute offset 24.
        let mut area = [0u8; 44];
        if buf.remaining() >= 44 {
            area.copy_from_slice(&buf.chunk()[..44]);
        }

        // update_count is meaningful only on result frames (ACK/EXEC_RESPONSE);
        // the same byte range carries other parameters on other messages.
        let is_result_frame = msg_type == crate::message::ACK
            || msg_type == crate::message::EXEC_RESPONSE
            || msg_type == 160;
        let update_count = if is_result_frame && buf.remaining() >= 12 {
            let raw = &buf.chunk()[4..12]; // offset 24-31 in absolute header
            u64::from_le_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]])
        } else {
            0
        };
        // Server encoding lives at header offset 28 on STARTUP/LOGIN responses
        // only (overlaps update_count elsewhere).
        let server_encoding = if (msg_type == crate::message::STARTUP_RESPONSE
            || msg_type == crate::message::LOGIN_RESPONSE)
            && buf.remaining() >= 12
        {
            buf.chunk()[8]
        } else {
            0
        };

        // Skip remaining 44 bytes of reserved
        buf.advance(44);

        Ok(Frame {
            handle,
            msg_type,
            body_len,
            response_code,
            affected_rows,
            compress_flag,
            update_count,
            server_encoding,
            header_area: area,
        })
    }

    /// Non-consuming parse of a frame header from a byte slice.
    ///
    /// Used by readers that keep a persistent receive buffer (frames may
    /// arrive back-to-back in one TCP read; the trailing bytes of the next
    /// frame must survive the current read). Returns the parsed frame; the
    /// caller slices the payload out of the buffer afterwards.
    pub fn parse_peek(buf: &[u8]) -> Result<Self> {
        if buf.len() < FRAME_HEADER_SIZE {
            return Err(Error::Incomplete);
        }

        let mut calc_xor: u8 = 0;
        for i in 0..19 {
            calc_xor ^= buf[i];
        }
        if calc_xor != buf[19] {
            return Err(Error::ChecksumMismatch);
        }

        let handle = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let msg_type = buf[4];
        let body_len = i32::from_le_bytes(buf[6..10].try_into().unwrap());
        let response_code = i32::from_le_bytes(buf[10..14].try_into().unwrap());
        let affected_rows = i32::from_le_bytes(buf[14..18].try_into().unwrap());
        let compress_flag = buf[18];

        let msg_is_result = msg_type == crate::message::ACK
            || msg_type == crate::message::EXEC_RESPONSE
            || msg_type == 160;
        let update_count = if msg_is_result && buf.len() >= 32 {
            u64::from_le_bytes(buf[24..32].try_into().unwrap())
        } else {
            0
        };
        let server_encoding = if (msg_type == crate::message::STARTUP_RESPONSE
            || msg_type == crate::message::LOGIN_RESPONSE)
            && buf.len() >= 29
        {
            buf[28]
        } else {
            0
        };

        Ok(Frame {
            handle,
            msg_type,
            body_len,
            response_code,
            affected_rows,
            compress_flag,
            update_count,
            server_encoding,
            header_area: buf[20..64].try_into().unwrap(),
        })
    }

    /// Encode this frame header into a `BytesMut` buffer.
    pub fn encode(&self) -> BytesMut {
        let mut buf = BytesMut::with_capacity(FRAME_HEADER_SIZE);

        buf.put_u32_le(self.handle);
        buf.put_u8(self.msg_type);
        buf.put_u8(0); // reserved
        buf.put_i32_le(self.body_len);
        buf.put_i32_le(self.response_code);
        buf.put_i32_le(0); // reserved
        buf.put_u8(self.compress_flag);
        buf.put_u8(0); // checksum placeholder

        // Compute and write checksum at offset 19
        let mut cs: u8 = 0;
        for i in 0..19 {
            cs ^= buf[i];
        }
        buf[19] = cs;

        // Serialize the per-message parameters (opts area, bytes 20-63).
        // Dropping these silently breaks e.g. FETCH (start/end/id all zero)
        // and STATEMENT_ALLOCATE (readBaseColName flag).
        buf.put_slice(&self.header_area);

        debug_assert_eq!(buf.len(), FRAME_HEADER_SIZE);
        buf
    }

    /// Encode frame header + payload into a single BytesMut.
    pub fn encode_with_payload(&self, payload: &[u8]) -> BytesMut {
        let mut buf = self.encode();
        buf.extend_from_slice(payload);
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_new_and_fields() {
        let frame = Frame::new(200, 0, 82);
        assert_eq!(frame.msg_type, 200);
        assert_eq!(frame.handle, 0);
        assert_eq!(frame.body_len, 82);
    }

    #[test]
    fn test_frame_encode_size() {
        let frame = Frame::new(1, 0, 59);
        let encoded = frame.encode();
        assert_eq!(encoded.len(), FRAME_HEADER_SIZE);
    }

    #[test]
    fn test_frame_roundtrip() {
        let original = Frame::new(6, 42, 128);
        let mut encoded = original.encode();
        let parsed = Frame::parse(&mut encoded).unwrap();
        assert_eq!(parsed.msg_type, 6);
        assert_eq!(parsed.handle, 42);
        assert_eq!(parsed.body_len, 128);
    }

    #[test]
    fn test_frame_parse_incomplete() {
        let mut buf = BytesMut::from(&[0u8; 32][..]);
        let result = Frame::parse(&mut buf);
        assert!(matches!(result, Err(Error::Incomplete)));
    }

    #[test]
    fn test_frame_encode_fields() {
        let frame = Frame::new(8, 7, 255);
        let encoded = frame.encode();
        let bytes = encoded.freeze();

        assert_eq!(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]), 7);
        assert_eq!(bytes[4], 8);
        assert_eq!(bytes[5], 0);
        assert_eq!(i32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]), 255);
        assert_eq!(bytes[18], 0);
    }

    #[test]
    fn test_frame_parse_fields() {
        let mut encoded = Frame::new(13, 3, 100).encode();
        let frame = Frame::parse(&mut encoded).unwrap();
        assert_eq!(frame.msg_type, 13);
        assert_eq!(frame.handle, 3);
        assert_eq!(frame.body_len, 100);
    }
}

/// CRC-32 (IEEE 802.3 reflected, poly 0xEDB88320, init/xorout 0xFFFFFFFF) —
/// the frame checksum the server uses when the login response negotiates CRC
/// mode (login response header @48 == 1; go-dm zq.go:2831 dm_build_486, a
/// slicing-by-8 implementation of the same polynomial).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc ^ 0xFFFF_FFFF
}

/// Append the 4-byte CRC-32 trailer to an encoded frame in CRC mode:
/// the wire body length field grows by 4 (go-dm dm_build_484 subtracts it
/// back when reading) and the trailer covers frame[0..64+body_len].
pub fn append_crc32(frame: &mut Vec<u8>) {
    // patch the wire body length FIRST (+4 for the trailer itself), then
    // compute the CRC over the final frame bytes
    let body_len = u32::from_le_bytes(frame[6..10].try_into().unwrap()) + 4;
    frame[6..10].copy_from_slice(&body_len.to_le_bytes());
    let crc = crc32_ieee(frame);
    frame.extend_from_slice(&crc.to_le_bytes());
}

/// Validate + strip the CRC trailer of an incoming CRC-mode frame.
/// Returns the body payload (without the 4-byte trailer).
pub fn strip_crc32(frame: &[u8]) -> Result<&[u8]> {
    if frame.len() < FRAME_HEADER_SIZE + 4 {
        return Err(crate::error::Error::Incomplete);
    }
    let (data, trailer) = frame.split_at(frame.len() - 4);
    let expected = u32::from_le_bytes(trailer.try_into().unwrap());
    let calc = crc32_ieee(data);
    if expected != calc {
        return Err(crate::error::Error::DecodeError(format!(
            "frame CRC-32 mismatch: expected {expected:#010x}, calculated {calc:#010x}"
        )));
    }
    Ok(&data[FRAME_HEADER_SIZE..])
}

#[cfg(test)]
mod crc_tests {
    use super::*;

    #[test]
    fn crc32_known_vectors() {
        // canonical check value for "123456789"
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
    }

    #[test]
    fn crc_append_strip_roundtrip() {
        let mut frame = vec![0u8; 64];
        frame[4] = 91;
        let body = b"hello world";
        frame[6..10].copy_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(body);
        let before = frame.clone();
        append_crc32(&mut frame);
        assert_eq!(frame.len(), 64 + body.len() + 4);
        // body_len field grew by 4
        assert_eq!(
            u32::from_le_bytes(frame[6..10].try_into().unwrap()),
            (body.len() + 4) as u32
        );
        let payload = strip_crc32(&frame).unwrap();
        assert_eq!(payload, &before[64..]);
    }

    #[test]
    fn crc_strip_rejects_corruption() {
        let mut frame = vec![0u8; 64];
        frame[6..10].copy_from_slice(&4u32.to_le_bytes());
        frame.extend_from_slice(b"abcd");
        append_crc32(&mut frame);
        let last = frame.len() - 1;
        frame[last] ^= 0xFF;
        assert!(strip_crc32(&frame).is_err());
    }
}
