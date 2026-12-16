//! FETCH message (type 7) for retrieving more rows from a result set.
//!
//! Based on Go driver wire format. The FETCH request uses absolute row positions
//! — the client specifies which row to start from, and the server returns a batch
//! of rows up to a byte budget.
//!
//! Request wire format (after 64-byte Frame header):
//! ```text
//! Offset  Size  Field
//! 0       20    Reserved (zeros)
//! 20      8     startRow (i64 LE) — starting row index (absolute, 0-based)
//! 28      8     endRow   (i64 LE) — ending row index (use i64::MAX for all remaining)
//! 36      2     cursorId (i16 LE) — result set cursor ID
//! 38      4     prefetchBytes (i32 LE) — max bytes to fetch, clamped [32, 65536]
//! ```
//!
//! Response wire format:
//! ```text
//! Offset  Size  Field
//! 0       20    Reserved
//! 20      8     updateCount (i64 LE) — total row count in result set
//! 28      4     rsSizeof    (i32 LE) — byte size of row data
//! 32      N     row data (same format as EXEC_RESPONSE inline rows)
//! ```

use bytes::{BufMut, BytesMut};
use std::sync::Arc;

use crate::error::Result;
use dameng_types::complex::is_complex_type;
use dameng_types::encoding::ServerEncoding;

use super::response::{Column, Row, NULL_MARKER, OFFROW_MARKER};

/// Default prefetch byte budget for FETCH requests.
pub const DEFAULT_PREFETCH_BYTES: i32 = 8192;

/// Minimum prefetch byte budget.
pub const MIN_PREFETCH_BYTES: i32 = 32;

/// Maximum prefetch byte budget.
pub const MAX_PREFETCH_BYTES: i32 = 65536;

/// Client->Server FETCH message (type 7).
///
/// Requests the next batch of rows from a previously executed query.
/// Uses absolute row positioning — `start_row` specifies which row to begin
/// fetching from, and the server returns up to `prefetch_bytes` of row data.
#[derive(Debug, Clone)]
pub struct FetchMessage {
    /// Starting row index (absolute, 0-based).
    pub start_row: i64,
    /// Ending row index (use i64::MAX to fetch all remaining).
    pub end_row: i64,
    /// Result set cursor ID.
    pub cursor_id: i16,
    /// Maximum bytes to fetch (clamped to [32, 65536]).
    pub prefetch_bytes: i32,
}

impl FetchMessage {
    /// Create a new fetch message.
    ///
    /// # Arguments
    /// * `start_row` — The row index to start fetching from (0-based, absolute).
    /// * `cursor_id` — The result set cursor ID from the initial query.
    /// * `prefetch_bytes` — The maximum bytes to fetch (clamped to [32, 65536]).
    pub fn new(start_row: i64, cursor_id: i16, prefetch_bytes: i32) -> Self {
        let clamped = prefetch_bytes.clamp(MIN_PREFETCH_BYTES, MAX_PREFETCH_BYTES);
        Self {
            start_row,
            end_row: i64::MAX, // Fetch all remaining rows
            cursor_id,
            prefetch_bytes: clamped,
        }
    }

    /// Create a new fetch message requesting from the given row, fetching all remaining.
    ///
    /// This is the most common case — fetch from a specific row position to the end.
    pub fn fetch_from(start_row: i64, cursor_id: i16) -> Self {
        Self::new(start_row, cursor_id, DEFAULT_PREFETCH_BYTES)
    }

    /// Encode to payload bytes.
    ///
    /// Wire format:
    /// - 20 bytes reserved (zeros)
    /// - startRow (i64 LE)
    /// - endRow (i64 LE)
    /// - cursorId (i16 LE)
    /// - prefetchBytes (i32 LE)
    pub fn encode_payload(&self) -> BytesMut {
        let mut buf = BytesMut::with_capacity(42);
        // 20 bytes reserved
        buf.put_bytes(0, 20);
        // startRow (i64 LE)
        buf.put_i64_le(self.start_row);
        // endRow (i64 LE)
        buf.put_i64_le(self.end_row);
        // cursorId (i16 LE)
        buf.put_i16_le(self.cursor_id);
        // prefetchBytes (i32 LE)
        buf.put_i32_le(self.prefetch_bytes);
        buf
    }
}

/// Response from a FETCH request (msg_type=7).
#[derive(Debug, Clone)]
pub struct FetchResponse {
    /// Total number of rows in the entire result set.
    pub total_row_count: i64,
    /// Column metadata (may be empty if already known from initial query).
    pub columns: Vec<Column>,
    /// Row data fetched in this batch.
    pub rows: Vec<Row>,
}

impl FetchResponse {
    /// Parse exactly `n` column descriptors, the type descriptors of any
    /// composite columns among them, and require the rows to start right
    /// after. `None` when the frame does not match that layout.
    fn parse_descriptors(payload: &[u8], n: usize, encoding: ServerEncoding) -> Option<(Vec<Column>, usize)> {
        let mut cur = 0usize;
        let mut cols = Vec::with_capacity(n);
        for _ in 0..n {
            cols.push(super::response::parse_column(payload, &mut cur, encoding).ok()?);
        }
        super::response::parse_type_descriptors(payload, &mut cur, &mut cols, encoding).ok()?;
        Self::at_rows(payload, cur).then_some((cols, cur))
    }

    /// Locate the column descriptors without a column count: parse columns
    /// until the rows start, allowing for the type descriptors that follow
    /// the column list when a composite column is present.
    fn locate_descriptors(payload: &[u8], encoding: ServerEncoding) -> (Vec<Column>, usize) {
        let mut cols: Vec<Column> = Vec::new();
        let mut cur = 0usize;
        while cur + 32 <= payload.len() && cols.len() < 512 {
            let before = cur;
            match super::response::parse_column(payload, &mut cur, encoding) {
                Ok(col) => cols.push(col),
                Err(_) => {
                    cur = before;
                    break;
                }
            }
            if Self::at_rows(payload, cur) {
                break;
            }
            if cols.iter().any(|c| is_complex_type(c.type_code, i32::from(c.scale))) {
                let mut attempt = cols.clone();
                let mut after = cur;
                if super::response::parse_type_descriptors(payload, &mut after, &mut attempt, encoding).is_ok()
                    && Self::at_rows(payload, after)
                {
                    cols = attempt;
                    cur = after;
                    break;
                }
            }
        }
        (cols, cur)
    }

    /// Whether the rows start at `pos`: a valid row chain, or too little
    /// left to hold a row (an empty result set).
    fn at_rows(payload: &[u8], pos: usize) -> bool {
        Self::row_chain_valid(payload, pos) || payload.len().saturating_sub(pos) <= 4
    }

    /// Check whether a contiguous length-prefixed row chain starts at
    /// `start` and covers the payload exactly. Each row is a u16 rlen
    /// covering the whole row; a valid chain ends precisely at the payload
    /// end. Used to tell "rows only" frames from "descriptors + rows".
    fn row_chain_valid(payload: &[u8], start: usize) -> bool {
        let mut p = start;
        let mut n = 0usize;
        while p + 2 <= payload.len() {
            let rlen = u16::from_le_bytes([payload[p], payload[p + 1]]) as usize;
            if rlen < 12 || p + rlen > payload.len() {
                return false;
            }
            p += rlen;
            n += 1;
            if n > 1_000_000 {
                return false;
            }
        }
        p == payload.len() && n > 0
    }

    /// Parse a FETCH response from the frame header reserved area + payload.
    ///
    /// Official layout (zq.go:1767-1802):
    /// - header @20: updateCount (i64 LE) — total rows in the result set
    /// - header @28: rowCount (u32 LE) — rows in this batch
    /// - payload offset 0: row data, parsed with the column count taken from
    ///   the statement's known columns (no column metadata in FETCH responses).
    pub fn from_wire(
        header_area: &[u8],
        payload: &[u8],
        columns: &[Column],
        server_encoding: ServerEncoding,
    ) -> Result<Self> {
        if header_area.len() < 44 {
            return Err(crate::error::Error::Incomplete);
        }
        let total_row_count =
            i64::from_le_bytes(header_area[0..8].try_into().unwrap()); // abs offset 20
        let row_count = u32::from_le_bytes(header_area[8..12].try_into().unwrap()); // abs 28
        let _ = row_count;

        let mut rows: Vec<Row> = Vec::new();
        // Two frame shapes reach this parser:
        // - EXEC inline data frame: column descriptors followed by the first
        //   row batch (the header @22..24 "col_field" is unreliable — the
        //   server writes 1 for a 2-column query);
        // - pure FETCH frames: rows only.
        // Adaptive detection: if the payload is already a valid row chain,
        // walk from 0; otherwise parse descriptors until a valid row chain
        // appears (validated by walking it to the exact end of the payload).
        // The rows start right after the last descriptor that parsed — also
        // when nothing follows (an empty result set: descriptors only), in
        // which case the walk finds no row. Only a payload with no parsable
        // descriptor at all is treated as rows from offset 0.
        let header_cols = u16::from_le_bytes([header_area[2], header_area[3]]) as usize;
        let mut walk_from = 0usize;
        let mut cols: Vec<Column> = Vec::new();
        if !Self::row_chain_valid(payload, 0) {
            // Prefer the header's column count (deterministic); fall back to
            // locating the row chain adaptively.
            let located = (1..=512)
                .contains(&header_cols)
                .then(|| Self::parse_descriptors(payload, header_cols, server_encoding))
                .flatten();
            let (c, from) = located
                .unwrap_or_else(|| Self::locate_descriptors(payload, server_encoding));
            cols = c;
            walk_from = from;
        }
        // Row width: the caller-known columns if provided (pure FETCH
        // frames), otherwise the descriptors parsed above (EXEC inline
        // data frame).
        let col_count = if columns.is_empty() { cols.len() } else { columns.len() };
        if col_count == 0 {
            return Ok(FetchResponse { total_row_count, columns: cols, rows: Vec::new() });
        }
        // Body-driven row walk (dm-pure parse_rows_param): each row is
        // length-prefixed (u16 rlen covering the whole row) and the loop
        // runs until the body is exhausted. The frame's declared row count
        // is only a hint — trusting it drops trailing rows in the final
        // batch (e.g. 1120 declared vs 1189 present).
        // One Arc per batch: cloning the column Vec inside the row loop
        // cost ~6 String allocations per row (20000-row fetch = 120k+).
        let col_arc = Arc::new(if columns.is_empty() {
            cols.clone()
        } else {
            columns.to_vec()
        });
        let mut pos = walk_from;
        while pos + 2 <= payload.len() {
            let rlen = u16::from_le_bytes([payload[pos], payload[pos + 1]]) as usize;
            let row_end = pos + rlen;
            if rlen == 0 || row_end <= pos + 2 || row_end > payload.len() {
                break; // rlen=0 or invalid (trailing residue)
            }
            let rec_id = i64::from_le_bytes(payload[pos + 2..pos + 10].try_into().unwrap());
            let mut cur = pos + 10; // rlen(2) + rec_id(8)
            cur += 2 * col_count; // offsets table
            let mut values: Vec<Option<Vec<u8>>> = Vec::with_capacity(col_count);
            for _ in 0..col_count {
                if cur + 2 > row_end {
                    values.push(None);
                    continue;
                }
                let len = u16::from_le_bytes([payload[cur], payload[cur + 1]]);
                cur += 2;
                match len {
                    NULL_MARKER => values.push(None),
                    OFFROW_MARKER => {
                        if cur + 4 > row_end {
                            values.push(None);
                            continue;
                        }
                        let dlen =
                            u32::from_le_bytes(payload[cur..cur + 4].try_into().unwrap()) as usize;
                        cur += 4;
                        if cur + dlen > row_end {
                            values.push(None);
                            continue;
                        }
                        values.push(Some(payload[cur..cur + dlen].to_vec()));
                        cur += dlen;
                    }
                    n => {
                        let n = n as usize;
                        if cur + n > row_end {
                            values.push(None);
                            continue;
                        }
                        values.push(Some(payload[cur..cur + n as usize].to_vec()));
                        cur += n as usize;
                    }
                }
            }
            let mut row = Row::new(values, Arc::clone(&col_arc), server_encoding);
            row.row_id = (rec_id & 0xffff) as u16;
            rows.push(row);
            pos = row_end;
        }

        Ok(FetchResponse {
            total_row_count,
            columns: cols,
            rows,
        })
    }

    /// Check if there are more rows to fetch.
    pub fn has_more(&self, current_pos: usize) -> bool {
        current_pos < self.total_row_count as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dameng_types::encoding::ServerEncoding;

    /// A FETCH response header with total=100 rows and 1 row in this batch.
    /// An empty result set: the data frame carries the column descriptors
    /// and nothing else. It used to be walked from offset 0, parsing the
    /// descriptor bytes as one all-NULL row.
    #[test]
    fn descriptors_only_frame_has_no_rows() {
        let mut header = [0u8; 44];
        header[2..4].copy_from_slice(&2u16.to_le_bytes());
        let col = |name: &[u8]| -> Vec<u8> {
            let mut d = vec![0u8; 32];
            d[0..4].copy_from_slice(&7i32.to_le_bytes());
            d[24..26].copy_from_slice(&(name.len() as u16).to_le_bytes());
            d[26..28].copy_from_slice(&7u16.to_le_bytes());
            d.extend_from_slice(name);
            d.extend_from_slice(b"INTEGER");
            d.extend_from_slice(&[0, 0]);
            d
        };
        let mut payload = col(b"ID");
        payload.extend(col(b"N"));
        let resp = FetchResponse::from_wire(&header, &payload, &[], ServerEncoding::Utf8).unwrap();
        assert_eq!(resp.columns.len(), 2);
        assert!(resp.rows.is_empty(), "empty result must not fabricate a row");

        // A trailing pad byte after the descriptors changes nothing.
        payload.push(0);
        let resp = FetchResponse::from_wire(&header, &payload, &[], ServerEncoding::Utf8).unwrap();
        assert_eq!(resp.columns.len(), 2);
        assert!(resp.rows.is_empty());
    }

    #[test]
    fn fetch_response_parses_header_counts() {
        let mut header = [0u8; 44];
        header[0..8].copy_from_slice(&100i64.to_le_bytes()); // @20 total
        header[8..12].copy_from_slice(&1u32.to_le_bytes()); // @28 batch rows
        // payload: one row of one INT column = [rlen=18][rec_id 8B][offset 2B][len 2B][4B data]
        let mut payload = vec![0u8; 2 + 8 + 2 + 2 + 4];
        payload[0..2].copy_from_slice(&18u16.to_le_bytes()); // rlen covers the whole row
        payload[12] = 4; // cell length u16 LE at 12..14 = 4
        payload[14..18].copy_from_slice(&7i32.to_le_bytes());

        let col = Column {
            name: "N".into(),
            type_code: crate::message::response::code::INT,
            type_name: "INT".into(),
            precision: 10,
            scale: 0,
            nullable: true,
            display_size: 0,
            table_name: String::new(),
            schema_name: String::new(),
            lob_tab_id: 0,
            lob_col_id: 0,
            base_name: String::new(),
            type_desc: None,
        };
        let resp = FetchResponse::from_wire(&header, &payload, &[col], ServerEncoding::Utf8)
            .expect("parse");
        assert_eq!(resp.total_row_count, 100);
        assert_eq!(resp.rows.len(), 1);
        assert_eq!(resp.rows[0].get_i32(0).unwrap(), 7);
    }

    #[test]
    fn fetch_request_encodes_absolute_positions() {
        let f = FetchMessage::new(10, 3, 4096);
        let payload = f.encode_payload();
        assert_eq!(i64::from_le_bytes(payload[20..28].try_into().unwrap()), 10);
        assert_eq!(i64::from_le_bytes(payload[28..36].try_into().unwrap()), i64::MAX);
        assert_eq!(i16::from_le_bytes(payload[36..38].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(payload[38..42].try_into().unwrap()), 4096);
    }
}
