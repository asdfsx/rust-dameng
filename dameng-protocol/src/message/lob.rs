//! LOB protocol messages: LOBGETLEN (29), LOBSETDATA (30), LOBTRUNCATE (31)
//! and LOBREAD (32).
//!
//! Reverse-engineered from the Go driver (go-dm zq.go: dm_build_735 … dm_build_909).
//! Used to read out-of-row CLOB/BLOB data in chunks.
//!
//! ## Request format (LOBREAD, msg_type=32):
//!
//! | Field       | Type   | Size | Description                           |
//! |-------------|--------|------|---------------------------------------|
//! | lobFlag     | byte   | 1    | 0 = BLOB, 1 = CLOB                    |
//! | tabId       | i32 LE | 4    | Table ID from column metadata         |
//! | colId       | i16 LE | 2    | Column ID from column metadata        |
//! | blobId      | i64 LE | 8    | LOB identifier from NBLOB_HEAD        |
//! | groupId     | i16 LE | 2    | LOB storage group ID                  |
//! | fileId      | i16 LE | 2    | LOB storage file ID                   |
//! | pageNo      | i32 LE | 4    | LOB starting page number              |
//! | curFileId   | i16 LE | 2    | Current file ID (tracking cursor)     |
//! | curPageNo   | i32 LE | 4    | Current page number (tracking cursor) |
//! | totalOffset | i32 LE | 4    | Accumulated offset so far             |
//! | position    | i32 LE | 4    | Read start position (0-based)         |
//! | length      | i32 LE | 4    | Number of bytes/chars to read         |
//!
//! Extended section (if NewLobFlag is set on server):
//! | Field     | Type   | Size | Description               |
//! |-----------|--------|------|---------------------------|
//! | rowId     | i64 LE | 8    | Row ID from NBLOB_HEAD    |
//! | exGroupId | i16 LE | 2    | Extended group ID         |
//! | exFileId  | i16 LE | 2    | Extended file ID          |
//! | exPageNo  | i32 LE | 4    | Extended page number      |
//!
//! Total base payload: 41 bytes
//! Extended payload: 57 bytes
//!
//! The answer carries `readOver u8`, `dataLen i32`, the cursor state
//! (`curFileId i16`, `curPageNo i32`, `totalOffset i32`), the data and —
//! when 4 bytes remain — `charLen i32`, the character count of a CLOB chunk.

use bytes::{BufMut, BytesMut};
use dameng_types::LobLocator;

/// LOBREAD request message.
///
/// Encodes a request to read a chunk of LOB data from the server.
/// The server responds with the data chunk and updated cursor position.
#[derive(Debug, Clone)]
pub struct LobReadMessage {
    /// LOB locator containing all necessary metadata.
    locator: LobLocator,
    /// Read start position (0-based byte/character offset).
    position: i32,
    /// Number of bytes (BLOB) or characters (CLOB) to read.
    length: i32,
    /// Whether the server supports the extended LOB format (NewLobFlag).
    new_lob_flag: bool,
}

impl LobReadMessage {
    /// Create a new LOBREAD message.
    ///
    /// # Arguments
    /// * `locator` - The LOB locator from the query result
    /// * `position` - 0-based read offset
    /// * `length` - Number of bytes/chars to read
    /// * `new_lob_flag` - Whether server supports extended LOB format
    pub fn new(locator: LobLocator, position: i32, length: i32, new_lob_flag: bool) -> Self {
        Self {
            locator,
            position,
            length,
            new_lob_flag,
        }
    }

    /// Encode this message into a payload suitable for msg_type=32.
    pub fn encode_payload(&self) -> BytesMut {
        let mut buf = BytesMut::with_capacity(64);

        // lobFlag: 0 = BLOB, 1 = CLOB
        buf.put_u8(self.locator.lob_flag());

        // tabId (i32 LE)
        buf.put_i32_le(self.locator.tab_id);

        // colId (i16 LE)
        buf.put_i16_le(self.locator.col_id);

        // blobId (i64 LE)
        buf.put_i64_le(self.locator.blob_id());

        // groupId (i16 LE)
        buf.put_i16_le(self.locator.group_id());

        // fileId (i16 LE)
        buf.put_i16_le(self.locator.file_id());

        // pageNo (i32 LE)
        buf.put_i32_le(self.locator.page_no());

        // curFileId (i16 LE) — use cursor state for subsequent reads
        buf.put_i16_le(self.locator.cur_file_id);

        // curPageNo (i32 LE) — use cursor state for subsequent reads
        buf.put_i32_le(self.locator.cur_page_no);

        // totalOffset (i32 LE) — accumulated offset from cursor
        buf.put_i32_le(self.locator.total_offset);

        // position (i32 LE) — read start position
        buf.put_i32_le(self.position);

        // length (i32 LE) — bytes/chars to read
        buf.put_i32_le(self.length);

        // Extended section (if NewLobFlag)
        if self.new_lob_flag {
            // rowId (i64 LE)
            buf.put_i64_le(self.locator.row_id());

            // exGroupId (i16 LE)
            buf.put_i16_le(self.locator.ex_group_id());

            // exFileId (i16 LE)
            buf.put_i16_le(self.locator.ex_file_id());

            // exPageNo (i32 LE)
            buf.put_i32_le(self.locator.ex_page_no());
        }

        buf
    }
}

/// Response from a LOBREAD request.
///
/// Contains the data chunk and updated cursor state for subsequent reads.
#[derive(Debug, Clone)]
pub struct LobReadResponse {
    /// The LOB data chunk returned by the server.
    pub data: Vec<u8>,
    /// Character length for CLOB (actual UTF-8 char count). -1 if unknown.
    pub char_len: i64,
    /// True if there are no more bytes to read (EOF).
    pub read_over: bool,
    /// Updated current file ID (for subsequent reads).
    pub cur_file_id: i16,
    /// Updated current page number (for subsequent reads).
    pub cur_page_no: i32,
    /// Updated total offset (for subsequent reads).
    pub total_offset: i32,
}

impl LobReadResponse {
    /// Parse a LOBREAD response from raw payload bytes.
    ///
    /// Response format:
    /// - readOver (1 byte)
    /// - dataLen (i32 LE)
    /// - curFileId (i16 LE)
    /// - curPageNo (i32 LE)
    /// - totalOffset (i32 LE)
    /// - data (dataLen bytes)
    /// - [optional] charLen (i32 LE) if remaining bytes > 0
    pub fn from_bytes(data: &[u8]) -> crate::error::Result<Self> {
        if data.len() < 1 {
            return Err(crate::error::Error::Incomplete);
        }

        let mut offset = 0;

        // readOver (1 byte)
        let read_over = data[offset] == 1;
        offset += 1;

        // dataLen (i32 LE)
        if offset + 4 > data.len() {
            return Err(crate::error::Error::Incomplete);
        }
        let data_len = i32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        offset += 4;

        if data_len <= 0 {
            return Ok(Self {
                data: vec![],
                char_len: -1,
                read_over,
                cur_file_id: 0,
                cur_page_no: 0,
                total_offset: 0,
            });
        }

        // curFileId (i16 LE)
        if offset + 2 > data.len() {
            return Err(crate::error::Error::Incomplete);
        }
        let cur_file_id = i16::from_le_bytes([data[offset], data[offset + 1]]);
        offset += 2;

        // curPageNo (i32 LE)
        if offset + 4 > data.len() {
            return Err(crate::error::Error::Incomplete);
        }
        let cur_page_no = i32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        offset += 4;

        // totalOffset (i32 LE)
        if offset + 4 > data.len() {
            return Err(crate::error::Error::Incomplete);
        }
        let total_offset = i32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        offset += 4;

        // data (dataLen bytes)
        let data_len = data_len as usize;
        if offset + data_len > data.len() {
            return Err(crate::error::Error::Incomplete);
        }
        let response_data = data[offset..offset + data_len].to_vec();
        offset += data_len;

        // Optional: charLen (i32 LE) if there are remaining bytes
        let mut char_len: i64 = -1;
        if offset + 4 <= data.len() {
            // Check if there are extra bytes after data
            let remaining = data.len() - offset;
            if remaining >= 4 {
                char_len = i64::from(i32::from_le_bytes([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ]));
            }
        }

        Ok(Self {
            data: response_data,
            char_len,
            read_over,
            cur_file_id,
            cur_page_no,
            total_offset,
        })
    }
}

/// LOBGETLEN request message (msg_type=29).
///
///
/// Payload: `lobFlag u8`, `blobId i64`, `groupId i16`, `fileId i16`, `pageNo i32`,
/// then — extended LOB format only — `tabId i32`, `colId i16`, `rowId i64`,
/// `exGroupId i16`, `exFileId i16`, `exPageNo i32` (go-dm zq.go:1921-1960).
/// The answer is the length as `i64`, or as `i32` when only 4 bytes remain.
#[derive(Debug, Clone)]
pub struct LobGetLenMessage {
    /// LOB locator.
    locator: LobLocator,
}

impl LobGetLenMessage {
    /// Create a new LOBGETLEN message.
    pub fn new(locator: LobLocator) -> Self {
        Self { locator }
    }

    /// Encode the payload (go-dm dm_build_755, 17 bytes without the extended
    /// section):
    /// lobFlag(1) + blobId(8) + groupId(2) + fileId(2) + pageNo(4).
    /// tabId/colId/rowId are written ONLY when NewLobFlag (zq.go:1905-1911) —
    /// the old unconditional write sent a 31-byte frame that the server reads
    /// as a malformed LOBTRUNCATE (msg 31), breaking every off-row read.
    pub fn encode_payload(&self, new_lob_flag: bool) -> BytesMut {
        let mut buf = BytesMut::with_capacity(17);

        buf.put_u8(self.locator.lob_flag());
        buf.put_i64_le(self.locator.blob_id());
        buf.put_i16_le(self.locator.group_id());
        buf.put_i16_le(self.locator.file_id());
        buf.put_i32_le(self.locator.page_no());

        if new_lob_flag {
            // tab/col/rowid but NO extended tail — the JDBC driver's 31-byte
            // LOBGETLEN. The 39-byte variant (with the ex tail) takes a
            // different server branch (4-byte answer) that does not register
            // the LOB for a subsequent in-place write.
            buf.put_i32_le(self.locator.tab_id);
            buf.put_i16_le(self.locator.col_id);
            buf.put_i64_le(self.locator.row_id());
        }

        buf
    }
}

/// Response from a LOBGETLEN request.
#[derive(Debug, Clone)]
pub struct LobGetLenResponse {
    /// Length in bytes (BLOB) or characters (CLOB).
    pub length: i64,
}

impl LobGetLenResponse {
    /// Parse LOBGETLEN response (zq.go:1930-1935): 8 remaining bytes → i64
    /// length, else i32 → i64. No trailing fields (the i32+i64 layout the old
    /// code parsed is LOBTRUNCATE's response, not LOBGETLEN's).
    pub fn from_bytes(data: &[u8]) -> crate::error::Result<Self> {
        if data.len() < 4 {
            return Err(crate::error::Error::Incomplete);
        }
        let length = if data.len() == 8 {
            i64::from_le_bytes(data[..8].try_into().unwrap())
        } else {
            i64::from(i32::from_le_bytes([data[0], data[1], data[2], data[3]]))
        };
        Ok(Self { length })
    }
}

/// LOBTRUNCATE request message (msg_type=31).
///
/// Cuts the LOB down to `length` bytes (BLOB) or characters (CLOB). The
/// server answers a new blob id; the cursor state is reset.
///
/// Payload (go-dm zq.go:1968-1990):
/// `lobFlag u8`, `blobId i64`, `groupId i16`, `fileId i16`, `pageNo i32`,
/// `tabId i32`, `colId i16`, `rowId i64`, `length u32`, then for the extended
/// LOB format `exGroupId i16`, `exFileId i16`, `exPageNo i32`.
#[derive(Debug, Clone)]
pub struct LobTruncateMessage {
    locator: LobLocator,
    length: i64,
    /// Long-LOB variant: `length` is `i64`, no extended tail; short variant:
    /// `i32` + extended tail (go-dm dm_build_476 with NewLobFlag).
    long: bool,
}

impl LobTruncateMessage {
    /// Truncate the LOB of `locator` to `length` (bytes for a BLOB,
    /// characters for a CLOB).
    pub fn new(locator: LobLocator, length: i64, long: bool) -> Self {
        Self { locator, length, long }
    }

    /// Encode the payload.
    pub fn encode_payload(&self) -> BytesMut {
        let l = &self.locator;
        let mut buf = BytesMut::with_capacity(47);
        buf.put_u8(l.lob_flag());
        buf.put_i64_le(l.blob_id());
        buf.put_i16_le(l.group_id());
        buf.put_i16_le(l.file_id());
        buf.put_i32_le(l.page_no());
        buf.put_i32_le(l.tab_id);
        buf.put_i16_le(l.col_id);
        buf.put_i64_le(l.row_id());
        if self.long {
            buf.put_i64_le(self.length);
        } else {
            buf.put_i32_le(self.length as i32);
        }
        if !self.long {
            buf.put_i16_le(l.ex_group_id());
            buf.put_i16_le(l.ex_file_id());
            buf.put_i32_le(l.ex_page_no());
        }
        buf
    }
}

/// Response from a LOBTRUNCATE request: the new `i64` length followed by the
/// LOB's `i64` blob id (16 bytes; JDBC `aa.S()` long-LOB variant, verified
/// against a live frame capture).
#[derive(Debug, Clone)]
pub struct LobTruncateResponse {
    pub new_length: i64,
    pub blob_id: i64,
}

impl LobTruncateResponse {
    /// Parse the response payload.
    pub fn from_bytes(data: &[u8]) -> crate::error::Result<Self> {
        let d = data.get(..16).ok_or(crate::error::Error::Incomplete)?;
        Ok(Self {
            new_length: i64::from_le_bytes(d[0..8].try_into().unwrap()),
            blob_id: i64::from_le_bytes(d[8..16].try_into().unwrap()),
        })
    }
}

/// LOBSETDATA request message (msg_type=30).
///
/// Writes one chunk of a LOB in place. A multi-chunk write flags its first
/// chunk with 0x01 and its last with 0x02.
///
/// Layout verified byte-for-byte against the official JDBC driver's live
/// frames (DmJdbcDriver8, frame-proxy capture): the long-LOB variant is
/// always on — `totalOffset` and `position` are `i64` and there is no
/// extended tail.
///
/// Payload:
/// `lobFlag u8`, `flags u8`, `blobId i64`, `groupId i16`, `fileId i16`,
/// `pageNo i32`, `curFileId i16`, `curPageNo i32`, `totalOffset i64`,
/// `tabId i32`, `colId i16`, `rowId i64`, `position i64`, `length i32`,
/// `length` bytes.
#[derive(Debug, Clone)]
pub struct LobSetDataMessage {
    locator: LobLocator,
    first: bool,
    last: bool,
    position: i64,
    data: Vec<u8>,
    /// Long-LOB variant: `totalOffset` and `position` are `i64` and there is
    /// no extended tail (JDBC `longLobFlag`, byte-verified against live JDBC
    /// frames). Short variant: both are `i32` followed by the extended tail
    /// `exGroupId i16`, `exFileId i16`, `exPageNo i32` (go-dm dm_build_909).
    long: bool,
}

impl LobSetDataMessage {
    /// Write `data` at `position` (0-based; characters for a CLOB).
    pub fn new(locator: LobLocator, position: i64, data: &[u8], first: bool, last: bool, long: bool) -> Self {
        Self { locator, first, last, position, data: data.to_vec(), long }
    }

    /// Encode the payload.
    pub fn encode_payload(&self) -> BytesMut {
        let l = &self.locator;
        let mut buf = BytesMut::with_capacity(66 + self.data.len());
        buf.put_u8(l.lob_flag());
        buf.put_u8(u8::from(self.first) | (u8::from(self.last) << 1));
        buf.put_i64_le(l.blob_id());
        buf.put_i16_le(l.group_id());
        buf.put_i16_le(l.file_id());
        buf.put_i32_le(l.page_no());
        buf.put_i16_le(l.cur_file_id);
        buf.put_i32_le(l.cur_page_no);
        if self.long {
            buf.put_i64_le(i64::from(l.total_offset));
            buf.put_i32_le(l.tab_id);
            buf.put_i16_le(l.col_id);
            buf.put_i64_le(l.row_id());
            buf.put_i64_le(self.position);
        } else {
            buf.put_i32_le(l.total_offset);
            buf.put_i32_le(l.tab_id);
            buf.put_i16_le(l.col_id);
            buf.put_i64_le(l.row_id());
            buf.put_i32_le(self.position as i32);
        }
        buf.put_i32_le(self.data.len() as i32);
        buf.put_slice(&self.data);
        if !self.long {
            buf.put_i16_le(l.ex_group_id());
            buf.put_i16_le(l.ex_file_id());
            buf.put_i32_le(l.ex_page_no());
        }
        buf
    }
}

/// Response from a LOBSETDATA request: `i32` written (characters for a
/// CLOB), then the LOB's refreshed descriptor and cursor state (34 bytes;
/// verified against live JDBC frames — the trailing `-1`s mean "cursor
/// reset").
#[derive(Debug, Clone)]
pub struct LobSetDataResponse {
    pub written: i32,
    pub blob_id: i64,
    pub group_id: i16,
    pub file_id: i16,
    pub page_no: i32,
    pub cur_file_id: i16,
    pub cur_page_no: i32,
    pub cur_offset: i32,
    pub total_offset: i32,
}

impl LobSetDataResponse {
    /// Parse the 34-byte response payload.
    pub fn from_bytes(data: &[u8]) -> crate::error::Result<Self> {
        let d = data.get(..34).ok_or(crate::error::Error::Incomplete)?;
        let i16_at = |o: usize| i16::from_le_bytes([d[o], d[o + 1]]);
        let i32_at = |o: usize| i32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
        Ok(Self {
            written: i32_at(0),
            blob_id: i64::from_le_bytes(d[4..12].try_into().unwrap()),
            group_id: i16_at(12),
            file_id: i16_at(14),
            page_no: i32_at(16),
            cur_file_id: i16_at(20),
            cur_page_no: i32_at(22),
            cur_offset: i32_at(26),
            total_offset: i32_at(30),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_locator() -> LobLocator {
        // Build a minimal NBLOB_HEAD with in_row=0x02
        let mut raw = vec![0u8; 43];
        raw[0] = 0x02; // in_row = out-of-row
        // blob_id at offset 1
        raw[1..9].copy_from_slice(&42i64.to_le_bytes());
        // group_id at offset 13
        raw[13..15].copy_from_slice(&1i16.to_le_bytes());
        // file_id at offset 15
        raw[15..17].copy_from_slice(&2i16.to_le_bytes());
        // page_no at offset 17
        raw[17..21].copy_from_slice(&100i32.to_le_bytes());
        // tab_id at offset 21
        raw[21..25].copy_from_slice(&1000i32.to_le_bytes());
        // col_id at offset 25
        raw[25..27].copy_from_slice(&3i16.to_le_bytes());
        // row_id at offset 27
        raw[27..35].copy_from_slice(&999i64.to_le_bytes());
        // exGroupId at offset 35
        raw[35..37].copy_from_slice(&5i16.to_le_bytes());
        // exFileId at offset 37
        raw[37..39].copy_from_slice(&6i16.to_le_bytes());
        // exPageNo at offset 39
        raw[39..43].copy_from_slice(&200i32.to_le_bytes());

        LobLocator::from_nblob_head(raw, true)
    }

    #[test]
    fn test_lob_locator_parsing() {
        let mut loc = make_test_locator();
        assert_eq!(loc.blob_id(), 42);
        assert_eq!(loc.group_id(), 1);
        assert_eq!(loc.file_id(), 2);
        assert_eq!(loc.page_no(), 100);
        assert_eq!(loc.tab_id, 1000);
        assert_eq!(loc.col_id, 3);
        assert_eq!(loc.row_id(), 999);
        assert_eq!(loc.ex_group_id(), 5);
        assert_eq!(loc.ex_file_id(), 6);
        assert_eq!(loc.ex_page_no(), 200);
        assert!(loc.has_extended());
        assert!(loc.is_clob);
        assert_eq!(loc.lob_flag(), 1);
        // Cursor starts at 0
        assert_eq!(loc.cur_file_id, 0);
        assert_eq!(loc.cur_page_no, 0);
        assert_eq!(loc.total_offset, 0);
        // After init_cursor(), cursor = file_id/page_no
        loc.init_cursor();
        assert_eq!(loc.cur_file_id, 2);
        assert_eq!(loc.cur_page_no, 100);
        assert_eq!(loc.total_offset, 0);
    }

    #[test]
    fn test_lob_read_encode() {
        let mut loc = make_test_locator();
        loc.init_cursor();
        let msg = LobReadMessage::new(loc, 0, 1024, true);
        let payload = msg.encode_payload();
        // Base (41) + extended (16) = 57 bytes
        assert_eq!(payload.len(), 57);
        // First byte is lobFlag
        assert_eq!(payload[0], 1); // CLOB
    }

    #[test]
    fn test_lob_read_encode_no_extended() {
        let loc = make_test_locator();
        let msg = LobReadMessage::new(loc, 100, 512, false);
        let payload = msg.encode_payload();
        assert_eq!(payload.len(), 41);
    }

    #[test]
    fn test_lob_read_response_parse() {
        // Build a minimal LOBREAD response:
        // readOver=0, dataLen=5, curFileId=2, curPageNo=101, totalOffset=5, data="HELLO"
        let mut resp_data = vec![0u8; 25];
        resp_data[0] = 0; // readOver = false
        resp_data[1..5].copy_from_slice(&5i32.to_le_bytes()); // dataLen
        resp_data[5..7].copy_from_slice(&2i16.to_le_bytes()); // curFileId
        resp_data[7..11].copy_from_slice(&101i32.to_le_bytes()); // curPageNo
        resp_data[11..15].copy_from_slice(&5i32.to_le_bytes()); // totalOffset
        resp_data[15..20].copy_from_slice(b"HELLO");
        let resp = LobReadResponse::from_bytes(&resp_data).unwrap();
        assert!(!resp.read_over);
        assert_eq!(resp.data, b"HELLO");
        assert_eq!(resp.cur_file_id, 2);
        assert_eq!(resp.cur_page_no, 101);
        assert_eq!(resp.total_offset, 5);
    }

    #[test]
    fn test_lob_read_response_eof() {
        // readOver=1, dataLen=0
        let resp_data = vec![1u8, 0, 0, 0, 0];
        let resp = LobReadResponse::from_bytes(&resp_data).unwrap();
        assert!(resp.read_over);
        assert!(resp.data.is_empty());
    }

    #[test]
    fn test_lob_cursor_update() {
        let mut loc = make_test_locator();
        loc.init_cursor();
        assert_eq!(loc.cur_file_id, 2);
        assert_eq!(loc.cur_page_no, 100);

        // Simulate response from first LOBREAD
        loc.update_cursor(2, 101, 1024);
        assert_eq!(loc.cur_file_id, 2);
        assert_eq!(loc.cur_page_no, 101);
        assert_eq!(loc.total_offset, 1024);

        // Simulate response from second LOBREAD
        loc.update_cursor(3, 200, 2048);
        assert_eq!(loc.cur_file_id, 3);
        assert_eq!(loc.cur_page_no, 200);
        assert_eq!(loc.total_offset, 2048);
    }

    #[test]
    fn test_lob_truncate_encode() {
        let loc = make_test_locator();
        // long: lobFlag(1)+blobId(8)+groupId(2)+fileId(2)+pageNo(4)+tabId(4)
        // +colId(2)+rowId(8)+length(8) = 39, no ext tail
        let payload = LobTruncateMessage::new(loc.clone(), 0x1122_3344_5566_7788, true).encode_payload();
        assert_eq!(payload.len(), 39);
        assert_eq!(payload[0], 1); // CLOB
        assert_eq!(&payload[31..39], &0x1122_3344_5566_7788i64.to_le_bytes());
        // short: ...+length(4)+ext tail(8) = 43
        assert_eq!(LobTruncateMessage::new(loc, 7, false).encode_payload().len(), 43);
        let resp = LobTruncateResponse::from_bytes(&[7, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!((resp.new_length, resp.blob_id), (7, 9));
        assert!(LobTruncateResponse::from_bytes(&[0; 12]).is_err());
    }

    #[test]
    fn test_lob_setdata_encode() {
        let loc = make_test_locator();
        // lobFlag(1) + flags(1) + blobId(8) + groupId(2) + fileId(2) + pageNo(4)
        // + curFileId(2) + curPageNo(4) + totalOffset(8) + tabId(4) + colId(2)
        // + rowId(8) + position(8) + length(4) = 58, + data 4 (long-LOB
        // variant, no ext tail)
        let payload = LobSetDataMessage::new(loc.clone(), 3, &[0xaa, 0xbb, 0xcc, 0xdd], true, false, true).encode_payload();
        assert_eq!(payload.len(), 62);
        assert_eq!(payload[0], 1); // CLOB
        assert_eq!(payload[1], 0x01); // first chunk, not last
        assert_eq!(&payload[46..54], &3i64.to_le_bytes()); // position
        assert_eq!(&payload[54..58], &4i32.to_le_bytes()); // length
        assert_eq!(&payload[58..62], &[0xaa, 0xbb, 0xcc, 0xdd]);
        let last = LobSetDataMessage::new(loc, 0, &[], false, true, false).encode_payload();
        assert_eq!(last[1], 0x02);
        assert_eq!(last.len(), 58);

        let mut resp = Vec::new();
        resp.extend_from_slice(&12i32.to_le_bytes()); // written
        resp.extend_from_slice(&77i64.to_le_bytes()); // blob_id
        resp.extend_from_slice(&2i16.to_le_bytes()); // group_id
        resp.extend_from_slice(&3i16.to_le_bytes()); // file_id
        resp.extend_from_slice(&4i32.to_le_bytes()); // page_no
        resp.extend_from_slice(&5i16.to_le_bytes()); // cur_file_id
        resp.extend_from_slice(&6i32.to_le_bytes()); // cur_page_no
        resp.extend_from_slice(&7i32.to_le_bytes()); // cur_offset
        resp.extend_from_slice(&120i32.to_le_bytes()); // total_offset
        let resp = LobSetDataResponse::from_bytes(&resp).unwrap();
        assert_eq!((resp.written, resp.blob_id, resp.group_id, resp.file_id, resp.page_no), (12, 77, 2, 3, 4));
        assert_eq!((resp.cur_file_id, resp.cur_page_no, resp.cur_offset, resp.total_offset), (5, 6, 7, 120));
        assert!(LobSetDataResponse::from_bytes(&[0; 12]).is_err());
    }

    fn resp_blob_only() -> Vec<u8> {
        vec![0; 12]
    }

    #[test]
    fn test_lob_getlen_encode() {
        let loc = make_test_locator();
        let getlen_msg = LobGetLenMessage::new(loc);
        let payload = getlen_msg.encode_payload(true);
        // JDBC 31-byte layout: lobFlag(1) + blobId(8) + groupId(2) + fileId(2)
        // + pageNo(4) + tabId(4) + colId(2) + rowId(8) — no extended tail
        // (the 39-byte ex-tail variant takes a different server branch that
        // does not register the LOB for a subsequent in-place write).
        assert_eq!(payload.len(), 31);
    }

    #[test]
    fn test_lob_getlen_response_parse() {
        let resp_data = 2048i32.to_le_bytes();
        let resp = LobGetLenResponse::from_bytes(&resp_data).unwrap();
        assert_eq!(resp.length, 2048);
    }

    #[test]
    fn test_lob_read_response_with_char_len() {
        // readOver=0, dataLen=5, curFileId=2, curPageNo=101, totalOffset=5, data="HELLO", charLen=5
        let mut resp_data = vec![0u8; 29];
        resp_data[0] = 0; // readOver = false
        resp_data[1..5].copy_from_slice(&5i32.to_le_bytes()); // dataLen
        resp_data[5..7].copy_from_slice(&2i16.to_le_bytes()); // curFileId
        resp_data[7..11].copy_from_slice(&101i32.to_le_bytes()); // curPageNo
        resp_data[11..15].copy_from_slice(&5i32.to_le_bytes()); // totalOffset
        resp_data[15..20].copy_from_slice(b"HELLO");
        resp_data[20..24].copy_from_slice(&5i32.to_le_bytes()); // charLen
        let resp = LobReadResponse::from_bytes(&resp_data).unwrap();
        assert!(!resp.read_over);
        assert_eq!(resp.data, b"HELLO");
        assert_eq!(resp.char_len, 5);
    }
}
