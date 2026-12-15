//! EXEC message (type 5) for preparing and executing SQL statements.
//!
//! Two variants are provided:
//! - `ExecMessage`: simple format (SQL + null terminator) for direct execution.
//! - `ExecMessageV2`: full Go driver-compatible format with auto_commit,
//!   has_result_set, exec_type, max_rows, timeout, and UTF-16 SQL encoding.

use bytes::{BufMut, BytesMut};

use crate::frame::FRAME_HEADER_SIZE;
use crate::message::response::Column;
use dameng_types::encoding::{decode_from_server, ServerEncoding};

/// Client->Server EXEC message (type 5).
///
/// Simple format: SQL string followed by a null terminator.
/// Used for direct execution without parameters.

/// Build an OPE(91) frame with the official exec options in the header
/// parameter area (zq.go dm_build_275): autoCommit@20, paramCount u16@21,
/// 1@23, batchCount i64@24, cursorUpdateRow i64@32, maxRows i64@40
/// (INT64_MAX), bdta@48 (off — default row format), queryTimeout i32@52
/// (-1 = unset), innerExec@60. Payload = SQL + null terminator.
pub fn encode_ope_frame(
    handle: u32,
    auto_commit: bool,
    has_result_set: bool,
    payload: &[u8],
) -> Vec<u8> {
    let mut frame = vec![0u8; FRAME_HEADER_SIZE + payload.len()];
    frame[0..4].copy_from_slice(&handle.to_le_bytes());
    frame[4] = crate::message::OPTIMIZED_PREPARE_EXEC;
    frame[6..10].copy_from_slice(&(payload.len() as i32).to_le_bytes());

    let mut o = 20usize;
    frame[o] = if auto_commit { 1 } else { 0 };
    o += 1; // 21
    frame[o..o + 2].copy_from_slice(&0u16.to_le_bytes()); // paramCount = 0
    o += 2; // 23
    frame[o] = 1; // constant 1
    o += 1; // 24
    frame[o..o + 8].copy_from_slice(&1i64.to_le_bytes()); // batchCount = 1
    o += 8; // 32
    frame[o..o + 8].copy_from_slice(&0i64.to_le_bytes()); // cursorUpdateRow
    o += 8; // 40
    frame[o..o + 8].copy_from_slice(&i64::MAX.to_le_bytes()); // maxRows
    o += 8; // 48
    frame[o] = 0; // bdta off
    o += 1; // 49
    frame[o] = 0; // continueBatchOnError
    o += 1; // 50
    frame[o] = 0;
    o += 1; // 51
    frame[o] = 0;
    o += 1; // 52
    frame[o..o + 4].copy_from_slice(&(-1i32).to_le_bytes()); // queryTimeout
    o += 4; // 56
    frame[o..o + 4].copy_from_slice(&0i32.to_le_bytes()); // batchAllowMaxErrors
    o += 4; // 60
    frame[o] = 0; // innerExec
    let _ = has_result_set; // @21 is paramCount here; SELECT-ness is @38 rsEncoding on EXEC(5)

    let mut cs = 0u8;
    for b in &frame[0..19] {
        cs ^= b;
    }
    frame[19] = cs;

    frame[FRAME_HEADER_SIZE..].copy_from_slice(payload);
    frame
}

/// Client->Server EXEC message (type 5).
///
/// Simple format: SQL string followed by a null terminator.
/// Used for direct execution without parameters.
#[derive(Debug, Clone)]
pub struct ExecMessage {
    /// Whether this is a prepared statement (1) or direct execution (0).
    pub is_prepared: u8,
    /// Number of parameters in the SQL.
    pub param_count: u16,
    /// The SQL string.
    pub sql: String,
}

impl ExecMessage {
    /// Create a new direct execution message.
    pub fn new(sql: &str, param_count: u16) -> Self {
        Self {
            is_prepared: if param_count > 0 { 1 } else { 0 },
            param_count,
            sql: sql.to_string(),
        }
    }

    /// Create a new prepared statement message.
    pub fn prepare(sql: &str, param_count: u16) -> Self {
        Self {
            is_prepared: 1,
            param_count,
            sql: sql.to_string(),
        }
    }

    /// Encode to payload bytes (simple format: SQL + null terminator).
    pub fn encode_payload(&self) -> BytesMut {
        let mut buf = BytesMut::new();
        buf.put_slice(self.sql.as_bytes());
        buf.put_u8(0); // null terminator
        buf
    }
}

/// Client->Server EXEC message for PREPARE (type 5).
///
/// This matches the Go driver's EXEC(5) format used for preparing
/// statements with parameters. The server parses this to extract
/// parameter metadata before the BIND_EXEC2 step.
///
/// Wire format:
/// ```text
/// Offset  Size  Field
/// 0       1     auto_commit (0/1)
/// 1       1     is_prepare (0=prepare, 1=exec)
/// 2       1     reserved (0)
/// 3       1     exec_flag (1)
/// 4       1     reserved (0)
/// 5       2     exec_type (i16 LE) = 0
/// 7       8     max_rows (i64 LE) = INT64_MAX
/// 15      1     bdta_flag (0/2)
/// 16      2     reserved (0)
/// 18      1     bind_options (0 for MsgVersion < 8)
/// 19      1     reserved (0)
/// 20      1     reserved (0)
/// 21      4     query_timeout (i32 LE) = 0
/// 25      1     inner_exec (0/1)
/// 26      N     SQL text (raw bytes + null terminator)
/// ```
///
/// For MsgVersion >= 3 (default for DM 8.x), an extra byte follows the 26-byte
/// header: the result-set-encoding byte. 0 = default row format.
#[derive(Debug, Clone)]
pub struct PrepareMessage {
    /// The SQL string to prepare.
    pub sql: String,
    /// Whether this returns a result set (SELECT).
    pub has_result_set: bool,
    /// Auto-commit mode.
    pub auto_commit: bool,
    /// DM protocol message version (defaults to 8 as of DM 8.x).
    /// Controls whether the extra result-set-encoding byte is emitted.
    pub msg_version: i32,
}

impl PrepareMessage {
    /// Create a new PREPARE message.
    pub fn new(sql: &str, has_result_set: bool) -> Self {
        Self {
            sql: sql.to_string(),
            has_result_set,
            auto_commit: true,
            msg_version: 8,
        }
    }

    /// Encode to payload bytes matching Go driver's EXEC(5) format.
    ///
    /// Layout is the 27-byte exec params header (26 bytes + optional byte for
    /// MsgVersion >= 3) + raw SQL bytes + null terminator.
    /// Matches Go dm_build_784.dm_build_421() implementation.
    pub fn encode_payload(&self) -> BytesMut {
        let mut buf = BytesMut::new();

        // 0: auto_commit
        buf.put_u8(if self.auto_commit { 1 } else { 0 });
        // 1: has_result_set (matches Go byte 1 — dm_build_785)
        buf.put_u8(if self.has_result_set { 1 } else { 0 });
        // 2: reserved
        buf.put_u8(0);
        // 3: exec_flag = 1
        buf.put_u8(1);
        // 4: reserved
        buf.put_u8(0);
        // 5-6: exec_type (i16 LE) = 0
        buf.put_i16_le(0);
        // 7-14: max_rows (i64 LE) = INT64_MAX
        buf.put_i64_le(i64::MAX);
        // 15: bdta_flag = 0
        buf.put_u8(0);
        // 16-17: reserved (i16 LE) = 0
        buf.put_i16_le(0);
        // 18: bind_options = 1 (Go driver writes 1 here — critical for BIND_EXEC2)
        buf.put_u8(1);
        // 19: reserved
        buf.put_u8(0);
        // 20: reserved
        buf.put_u8(0);
        // 21-24: query_timeout (i32 LE) = 0
        buf.put_i32_le(0);
        // 25: inner_exec = 0
        buf.put_u8(0);

        // Extra byte for MsgVersion >= 3 (Go driver Dm_build_783 / offset 38).
        // Result-set encoding byte: 0 = default row format.
        if self.msg_version >= 3 {
            let rs_encoding: u8 = 0; // Dm_build_537 = 0x00
            buf.put_u8(rs_encoding);
        }

        // SQL text as raw bytes + null terminator (no length prefix)
        buf.put_slice(self.sql.as_bytes());
        buf.put_u8(0); // null terminator

        buf
    }
}

/// Client->Server EXEC message v2 (type 5).
///
/// Full Go driver-compatible format. Supports:
/// - auto_commit control
/// - has_result_set flag (SELECT vs DML)
/// - max_rows for pagination
/// - query timeout
/// - UTF-16 LE encoded SQL string
///
/// Wire format:
/// ```text
/// Offset  Size  Field
/// 0       1     auto_commit (0 or 1)
/// 1       1     has_result_set (1=SELECT, 0=DML)
/// 2       4     reserved (zeros)
/// 6       2     exec_type (u16 LE)
/// 8       8     max_rows (i64 LE) - 0=unlimited
/// 16      1     bdta flag
/// 17      4     timeout (i32 LE) - 0=default
/// 21      2     bind_options (u16 LE)
/// 23      2     sql_length (u16 LE) - number of UTF-16 chars
/// 25      N     SQL text (UTF-16 LE, 2 bytes per char)
/// ```
#[derive(Debug, Clone)]
pub struct ExecMessageV2 {
    /// Auto-commit mode (true = commit after execution).
    pub auto_commit: bool,
    /// Whether this query returns a result set.
    pub has_result_set: bool,
    /// Maximum rows to return (0 = unlimited).
    pub max_rows: i64,
    /// Query timeout in seconds (0 = default).
    pub timeout: i32,
    /// The SQL string.
    pub sql: String,
}

impl ExecMessageV2 {
    /// Create a new v2 exec message with default settings.
    pub fn new(sql: &str) -> Self {
        Self {
            auto_commit: true,
            has_result_set: sql.trim_start().to_uppercase().starts_with("SELECT"),
            max_rows: 0,
            timeout: 0,
            sql: sql.to_string(),
        }
    }

    /// Create for DML statements (INSERT/UPDATE/DELETE).
    pub fn dml(sql: &str) -> Self {
        Self {
            auto_commit: true,
            has_result_set: false,
            max_rows: 0,
            timeout: 0,
            sql: sql.to_string(),
        }
    }

    /// Create for SELECT statements.
    pub fn select(sql: &str) -> Self {
        Self {
            auto_commit: true,
            has_result_set: true,
            max_rows: 0,
            timeout: 0,
            sql: sql.to_string(),
        }
    }

    /// Encode to payload bytes (v2 format with UTF-16 SQL).
    ///
    /// NOTE: For EXEC(5) with stmt_id (PREPARE), the server expects UTF-8
    /// encoded SQL, NOT UTF-16. Use `encode_payload_utf8()` for that case.
    /// This UTF-16 format is used for OPTIMIZED_PREPARE_EXEC(91) only.
    pub fn encode_payload(&self) -> BytesMut {
        let mut buf = BytesMut::new();

        // Header
        buf.put_u8(if self.auto_commit { 1 } else { 0 });
        buf.put_u8(if self.has_result_set { 1 } else { 0 });
        buf.put_u32_le(0); // reserved
        buf.put_u16_le(0); // exec_type

        // Execution options
        buf.put_i64_le(self.max_rows); // max_rows
        buf.put_u8(0); // bdta flag
        buf.put_i32_le(self.timeout); // timeout
        buf.put_u16_le(0); // bind_options

        // SQL as UTF-16 LE
        let sql_utf16: Vec<u16> = self.sql.encode_utf16().collect();
        buf.put_u16_le(sql_utf16.len() as u16); // sql_length (char count)
        for &ch in &sql_utf16 {
            buf.put_u16_le(ch);
        }

        buf
    }

    /// Encode SQL as UTF-8 (for EXEC(5) PREPARE step matching Go driver).
    pub fn encode_payload_utf8(&self) -> BytesMut {
        let mut buf = BytesMut::new();

        // Header
        buf.put_u8(if self.auto_commit { 1 } else { 0 });
        buf.put_u8(if self.has_result_set { 1 } else { 0 });
        buf.put_u32_le(0); // reserved
        buf.put_u16_le(0); // exec_type

        // Execution options
        buf.put_i64_le(self.max_rows); // max_rows
        buf.put_u8(0); // bdta flag
        buf.put_i32_le(self.timeout); // timeout
        buf.put_u16_le(0); // bind_options

        // SQL as UTF-8 with length prefix (4-byte LE) + null terminator
        let sql_bytes = self.sql.as_bytes();
        buf.put_u32_le(sql_bytes.len() as u32); // sql_length (byte count)
        buf.put_slice(sql_bytes);
        buf.put_u8(0); // null terminator

        buf
    }
}

/// One parameter's metadata from an EXEC(5) prepare response.
///
/// The server reports each ?-placeholder's inferred type; Go binds adopt
/// the server's type/precision/scale when reported (u.go:656-663) — the
/// Rust driver applies the same merge in the statement-cache paths.
#[derive(Debug, Clone, PartialEq)]
pub struct PrepareParam {
    /// Server-assigned parameter name (usually empty for `?` markers).
    pub name: String,
    /// Inferred type name, e.g. "INT", "VARCHAR", "BLOB".
    pub type_name: String,
    /// Server type code — same wire enum as bind descriptors (INT=7,
    /// VARCHAR=2, BLOB=12 verified against DM 8.1.2.128).
    pub type_code: i32,
    /// Precision (BLOB/CLOB report i32::MAX).
    pub precision: i32,
    /// Scale.
    pub scale: i32,
    /// Whether the parameter accepts NULL.
    pub nullable: bool,
    /// IO direction (0 = IN, 1 = OUT, 2 = INOUT).
    pub io_type: i32,
    /// Whether the server insists on [`Self::type_code`] (item flag without
    /// bit 0x08, go-dm TYPE_FLAG_EXACT). When it merely recommends a type, the
    /// client's own type is bound instead — a collection as ARRAY, an object
    /// as CLASS (go-dm u.go bindInParam / resetType).
    pub exact: bool,
    /// Type descriptor of a composite parameter (go-dm zq.go:2519-2526:
    /// after the whole parameter descriptor array, one TypeDescriptor per
    /// parameter for which [`is_complex_type`](dameng_types::complex::is_complex_type)
    /// holds). `None` for scalars.
    pub type_desc: Option<dameng_types::TypeDescriptor>,
}

/// Parsed EXEC(5) prepare response (go-dm zq.go dm_build_480/857).
///
/// Frame header: `@22 paramCount (u16)`, `@24 colCount (u16)`. Payload:
/// `paramCount` parameter descriptors, then `colCount` result column
/// descriptors (same layout as in result data frames), then a trailing
/// byte:
///
/// ```text
/// per parameter:
///   type_code   i32 LE
///   precision   i32 LE
///   scale       i32 LE
///   nullable    i32 LE   (!= 0)
///   item_flag   u16 LE   (bit 0x02 lob)
///   reserved    4 bytes
///   io_type     u16 LE
///   name_len, type_name_len, table_len, schema_len   u16 LE each
///   name, type_name, table, schema
///   [lob only] lob_tab_id i32 LE, lob_col_id u16 LE
/// ```
///
/// After the parameter descriptors, every composite parameter (same rule as
/// composite columns) is followed by its TypeDescriptor, then come the
/// result column descriptors and their type descriptors.
///
/// Parsing is count-driven and tolerant: it stops at the first incomplete
/// descriptor.
#[derive(Debug, Clone, Default)]
pub struct PrepareMeta {
    pub params: Vec<PrepareParam>,
    /// Result columns of a SELECT statement (empty for DML).
    pub columns: Vec<Column>,
}

impl PrepareMeta {
    /// Parse the prepare response from the frame header reserved area
    /// (`frame[20..64]`) and the payload.
    pub fn from_frame(header_area: &[u8], payload: &[u8], encoding: ServerEncoding) -> Self {
        let u16at = |o: usize| -> usize {
            header_area.get(o..o + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as usize)
        };
        let param_count = u16at(2);
        let col_count = u16at(4);

        let mut params = Vec::new();
        let mut off = 0usize;
        for _ in 0..param_count {
            match parse_prepare_param(payload, &mut off, encoding) {
                Some(p) => params.push(p),
                None => return Self { params, columns: Vec::new() },
            }
        }
        for p in &mut params {
            if dameng_types::complex::is_complex_type(p.type_code, p.scale) {
                match dameng_types::TypeDescriptor::unpack(payload, &mut off, encoding) {
                    Some(desc) => p.type_desc = Some(desc),
                    None => return Self { params, columns: Vec::new() },
                }
            }
        }
        let mut columns = Vec::new();
        for _ in 0..col_count {
            match super::response::parse_column(payload, &mut off, encoding) {
                Ok(c) => columns.push(c),
                Err(_) => break,
            }
        }
        // Composite columns are followed by their type descriptors.
        let _ = super::response::parse_type_descriptors(payload, &mut off, &mut columns, encoding);
        Self { params, columns }
    }
}

/// Read one parameter descriptor, advancing `off`. `None` when truncated.
fn parse_prepare_param(
    payload: &[u8],
    off: &mut usize,
    encoding: ServerEncoding,
) -> Option<PrepareParam> {
    let base = *off;
    let rd_i32 = |o: usize| i32::from_le_bytes(payload[o..o + 4].try_into().unwrap());
    let rd_u16 = |o: usize| u16::from_le_bytes([payload[o], payload[o + 1]]);
    if base + 32 > payload.len() {
        return None;
    }
    let type_code = rd_i32(base);
    let precision = rd_i32(base + 4);
    let scale = rd_i32(base + 8);
    let nullable = rd_i32(base + 12) != 0;
    let item_flag = rd_u16(base + 16);
    let io_type = rd_u16(base + 22) as i32;
    let lob = item_flag & 0x02 != 0;

    let mut cur = base + 32;
    let mut take = |n: usize| -> String {
        let end = (cur + n).min(payload.len());
        let s = decode_from_server(encoding, &payload[cur..end]);
        cur = end;
        s
    };
    let name = take(rd_u16(base + 24) as usize);
    let type_name = take(rd_u16(base + 26) as usize);
    let _table = take(rd_u16(base + 28) as usize);
    let _schema = take(rd_u16(base + 30) as usize);
    if lob {
        cur += 6;
    }
    if cur > payload.len() {
        return None;
    }
    *off = cur;
    Some(PrepareParam {
        name,
        type_name,
        type_code,
        precision,
        scale,
        nullable,
        io_type,
        exact: item_flag & 0x08 == 0,
        type_desc: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured prepare response for `INSERT INTO T VALUES (?, ?)` on a
    /// table with INT + VARCHAR(20) columns (DM 8.1.2.128, 75 bytes).
    /// param1 = INT {7, prec 4, scale 0, io 1}; param2 = VARCHAR {2, prec 80}.
    const TWO_PARAM_PREPARE: &[u8] = &[
        0x07, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, b'I', b'N', b'T',
        0x02, 0x00, 0x00, 0x00, 0x50, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, b'V', b'A', b'R', b'C',
        b'H', b'A', b'R', 0x00,
    ];

    /// Captured prepare response for a single BLOB param (37 bytes):
    /// {type 12, prec i32::MAX, scale 0, io 1, name "BLOB"}.
    const BLOB_PREPARE: &[u8] = &[
        0x0c, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0x7f, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, b'B', b'L', b'O', b'B',
        0x00,
    ];

    fn header(param_count: u16, col_count: u16) -> [u8; 44] {
        let mut h = [0u8; 44];
        h[2..4].copy_from_slice(&param_count.to_le_bytes());
        h[4..6].copy_from_slice(&col_count.to_le_bytes());
        h
    }

    #[test]
    fn test_prepare_meta_two_params() {
        let meta = PrepareMeta::from_frame(&header(2, 0), TWO_PARAM_PREPARE, ServerEncoding::Utf8);
        assert_eq!(meta.params.len(), 2);
        assert!(meta.columns.is_empty());
        assert_eq!(meta.params[0].type_name, "INT");
        assert_eq!(meta.params[0].type_code, 7);
        assert_eq!(meta.params[0].precision, 4);
        assert_eq!(meta.params[0].scale, 0);
        assert!(meta.params[0].nullable);
        assert_eq!(meta.params[0].io_type, 0);
        assert_eq!(meta.params[1].type_name, "VARCHAR");
        assert_eq!(meta.params[1].type_code, 2);
        assert_eq!(meta.params[1].precision, 80);
    }

    #[test]
    fn test_prepare_meta_blob_param() {
        let meta = PrepareMeta::from_frame(&header(1, 0), BLOB_PREPARE, ServerEncoding::Utf8);
        assert_eq!(meta.params.len(), 1);
        assert_eq!(meta.params[0].type_name, "BLOB");
        assert_eq!(meta.params[0].type_code, 12);
        assert_eq!(meta.params[0].precision, i32::MAX);
        assert!(meta.params[0].nullable);
    }

    #[test]
    fn test_prepare_meta_short_payload() {
        let meta = PrepareMeta::from_frame(&header(1, 0), &[0u8; 10], ServerEncoding::Utf8);
        assert!(meta.params.is_empty());
        let meta = PrepareMeta::from_frame(&header(1, 1), &[], ServerEncoding::Utf8);
        assert!(meta.params.is_empty() && meta.columns.is_empty());
        let meta = PrepareMeta::from_frame(&[], &[], ServerEncoding::Utf8);
        assert!(meta.params.is_empty());
    }

    /// Unnamed parameters are valid descriptors, not a terminator: the
    /// old parser stopped at the first zero-length name and lost them.
    #[test]
    fn test_prepare_meta_unnamed_params_are_counted() {
        let mut data = vec![0u8; 32]; // INT param without any name
        data[0..4].copy_from_slice(&7i32.to_le_bytes());
        data[12..16].copy_from_slice(&1i32.to_le_bytes());
        let meta = PrepareMeta::from_frame(&header(1, 0), &data, ServerEncoding::Utf8);
        assert_eq!(meta.params.len(), 1);
        assert_eq!(meta.params[0].type_code, 7);
        assert_eq!(meta.params[0].type_name, "");
    }

    /// Captured prepare response for
    /// `SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= ?` on DM
    /// 8.1.2.128: one unnamed INT parameter, then the two result columns.
    #[test]
    fn test_prepare_meta_params_then_columns() {
        let col = |name: &[u8], prec: i32| -> Vec<u8> {
            let mut d = vec![0u8; 32];
            d[0..4].copy_from_slice(&7i32.to_le_bytes());
            d[4..8].copy_from_slice(&prec.to_le_bytes());
            d[12..16].copy_from_slice(&1i32.to_le_bytes());
            d[16..18].copy_from_slice(&4u16.to_le_bytes());
            d[24..26].copy_from_slice(&(name.len() as u16).to_le_bytes());
            d[26..28].copy_from_slice(&7u16.to_le_bytes());
            d.extend_from_slice(name);
            d.extend_from_slice(b"INTEGER");
            d.extend_from_slice(&[0, 0]); // baseName (length-prefixed, empty)
            d
        };
        let mut param = vec![0u8; 32];
        param[0..4].copy_from_slice(&7i32.to_le_bytes());
        param[12..16].copy_from_slice(&1i32.to_le_bytes());
        param[16..18].copy_from_slice(&8u16.to_le_bytes());
        let mut data = param;
        data.extend(col(b"LEVEL", 4));
        data.extend(col(b"LEVEL*2", 4));
        data.push(0);

        let meta = PrepareMeta::from_frame(&header(1, 2), &data, ServerEncoding::Utf8);
        assert_eq!(meta.params.len(), 1);
        assert_eq!(meta.params[0].type_code, 7);
        assert_eq!(meta.columns.len(), 2);
        assert_eq!(meta.columns[0].name, "LEVEL");
        assert_eq!(meta.columns[0].type_name, "INTEGER");
        assert_eq!(meta.columns[0].type_code, 7);
        assert_eq!(meta.columns[1].name, "LEVEL*2");
    }

    // --- ExecMessage (simple) tests ---

    #[test]
    fn test_exec_new_direct() {
        let exec = ExecMessage::new("SELECT * FROM SAMPLE", 0);
        assert_eq!(exec.is_prepared, 0);
        assert_eq!(exec.param_count, 0);
    }

    #[test]
    fn test_exec_new_prepared() {
        let exec = ExecMessage::new("SELECT * FROM SAMPLE WHERE ID = ?", 1);
        assert_eq!(exec.is_prepared, 1);
        assert_eq!(exec.param_count, 1);
    }

    #[test]
    fn test_exec_encode_contains_sql() {
        let sql = "DELETE FROM SAMPLE WHERE ID = 998";
        let exec = ExecMessage::new(sql, 0);
        let payload = exec.encode_payload();
        let sql_in_payload = &payload[payload.len() - sql.len() - 1..payload.len() - 1];
        assert_eq!(sql_in_payload, sql.as_bytes());
    }

    #[test]
    fn test_exec_encode_null_terminated() {
        let exec = ExecMessage::new("COMMIT", 0);
        let payload = exec.encode_payload();
        assert_eq!(payload[payload.len() - 1], 0);
    }

    #[test]
    fn test_exec_prepare() {
        let exec = ExecMessage::prepare("INSERT INTO SAMPLE VALUES (?, ?)", 2);
        assert_eq!(exec.is_prepared, 1);
        assert_eq!(exec.param_count, 2);
        assert_eq!(exec.sql, "INSERT INTO SAMPLE VALUES (?, ?)");
    }

    #[test]
    fn test_exec_payload_size() {
        let exec = ExecMessage::new("SELECT 1", 0);
        let payload = exec.encode_payload();
        assert_eq!(payload.len(), "SELECT 1".len() + 1);
    }

    // --- ExecMessageV2 tests ---

    #[test]
    fn test_exec_v2_new_select() {
        let exec = ExecMessageV2::new("SELECT * FROM SAMPLE");
        assert!(exec.auto_commit);
        assert!(exec.has_result_set);
        assert_eq!(exec.max_rows, 0);
    }

    #[test]
    fn test_exec_v2_dml() {
        let exec = ExecMessageV2::dml("DELETE FROM SAMPLE WHERE ID = 1");
        assert!(exec.auto_commit);
        assert!(!exec.has_result_set);
    }

    #[test]
    fn test_exec_v2_select() {
        let exec = ExecMessageV2::select("SELECT ID FROM SAMPLE");
        assert!(exec.has_result_set);
    }

    #[test]
    fn test_exec_v2_encode_minimal() {
        let exec = ExecMessageV2::new("SELECT 1");
        let payload = exec.encode_payload();
        // Header: 25 bytes + UTF-16 SQL (8 chars * 2 = 16 bytes for "SELECT 1")
        assert_eq!(payload.len(), 41);
        assert_eq!(payload[0], 1); // auto_commit
        assert_eq!(payload[1], 1); // has_result_set (SELECT inferred)
    }

    #[test]
    fn test_exec_v2_encode_sql_utf16() {
        let exec = ExecMessageV2::new("AB");
        let payload = exec.encode_payload();
        // After 25-byte header: sql_len(u16) + 'A'(u16 LE) + 'B'(u16 LE)
        assert_eq!(payload[23], 2); // sql_length low byte
        assert_eq!(payload[24], 0); // sql_length high byte
        assert_eq!(payload[25], 0x41); assert_eq!(payload[26], 0); // 'A'
        assert_eq!(payload[27], 0x42); assert_eq!(payload[28], 0); // 'B'
    }

    #[test]
    fn test_exec_v2_encode_cjk_utf16() {
        let exec = ExecMessageV2::new("测");
        let payload = exec.encode_payload();
        // '测' = U+6D4B -> LE bytes: 0x4B 0x6D
        assert_eq!(payload[25], 0x4B);
        assert_eq!(payload[26], 0x6D);
    }

    #[test]
    fn test_exec_v2_no_auto_commit() {
        let mut exec = ExecMessageV2::select("SELECT 1");
        exec.auto_commit = false;
        let payload = exec.encode_payload();
        assert_eq!(payload[0], 0);
    }

    #[test]
    fn test_exec_v2_max_rows() {
        let mut exec = ExecMessageV2::select("SELECT 1");
        exec.max_rows = 100;
        let payload = exec.encode_payload();
        // max_rows at offset 8-15
        assert_eq!(i64::from_le_bytes([payload[8], payload[9], payload[10], payload[11], payload[12], payload[13], payload[14], payload[15]]), 100);
    }

    #[test]
    fn test_exec_v2_timeout() {
        let mut exec = ExecMessageV2::select("SELECT 1");
        exec.timeout = 30;
        let payload = exec.encode_payload();
        // timeout at offset 17-20
        assert_eq!(i32::from_le_bytes([payload[17], payload[18], payload[19], payload[20]]), 30);
    }

    #[test]
    fn test_exec_v2_empty_sql() {
        let exec = ExecMessageV2::new("");
        let payload = exec.encode_payload();
        assert_eq!(payload.len(), 25); // header only
        assert_eq!(u16::from_le_bytes([payload[23], payload[24]]), 0); // sql_length = 0
    }
}
