//! Dameng database type definitions and conversions.
//!
//! This crate provides type mappings between Dameng database types
//! and Rust native types, along with encoding/decoding utilities.

use std::str::FromStr;

pub mod encoding;
pub use encoding::{ServerEncoding, encode_to_server, decode_from_server};
pub mod interval;
pub use interval::{IntervalDs, IntervalDsKind, IntervalYm, IntervalYmKind};
pub mod complex;
pub use complex::{TypeDescriptor, TypeKind};

/// Dameng SQL value type enum.
///
/// Maps DM type codes to Rust types for encoding and decoding.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmValueType {
    BIT,           // 1
    TINYINT,       // 2
    VARCHAR,       // 3
    INT,           // 4
    BIGINT,        // 5
    SMALLINT,      // 6
    FLOAT,         // 7
    DOUBLE,        // 8
    DECIMAL,       // 9
    DATE,          // 10
    TIME,          // 11
    TIMESTAMP,     // 12
    BLOB,          // 13
    CLOB,          // 14
    INTERVAL,      // 15
    CHAR,          // 16
    BINARY,        // 17
    VARBINARY,     // 18
    NUMERIC,       // 20 - alias for DECIMAL
    BOOLEAN,       // 21 - alias for BIT
    DATETIME,      // 22 - alias for TIMESTAMP
    VARCHAR2,      // 23 - alias for VARCHAR
    DATETIME2,     // 24 - alias for TIMESTAMP
    TIME_TZ,       // 25 - time with time zone
    DATETIME_TZ,   // 26 - timestamp with time zone
    INTERVAL_YM,   // 27 - interval year to month
    INTERVAL_DT,   // 28 - interval day to second
    RAW,           // 29 - alias for BINARY
    DATETIME2_TZ,  // 30 - timestamp2 with time zone
    REAL,          // 31 - alias for FLOAT
}

impl DmValueType {
    /// Create a DmValueType from a DM type code.
    pub fn from_type_code(code: i32) -> Option<Self> {
        // Wire type codes — authoritative table in dm8/zzn.go:64-146.
        match code {
            0 => Some(DmValueType::CHAR),
            1 => Some(DmValueType::VARCHAR2),
            2 => Some(DmValueType::VARCHAR),
            3 => Some(DmValueType::BIT),
            5 => Some(DmValueType::TINYINT),
            6 => Some(DmValueType::SMALLINT),
            7 => Some(DmValueType::INT),
            8 => Some(DmValueType::BIGINT),
            9 => Some(DmValueType::DECIMAL),
            10 => Some(DmValueType::REAL),
            11 => Some(DmValueType::DOUBLE),
            12 => Some(DmValueType::BLOB),
            13 => Some(DmValueType::BOOLEAN),
            14 => Some(DmValueType::DATE),
            15 => Some(DmValueType::TIME),
            16 => Some(DmValueType::DATETIME),
            17 => Some(DmValueType::BINARY),
            18 => Some(DmValueType::VARBINARY),
            19 => Some(DmValueType::CLOB),
            20 => Some(DmValueType::INTERVAL_YM),
            21 => Some(DmValueType::INTERVAL_DT),
            22 => Some(DmValueType::TIME_TZ),
            23 => Some(DmValueType::DATETIME_TZ),
            24 => Some(DmValueType::INT),     // XDEC_INT32
            25 => Some(DmValueType::BIGINT),  // XDEC_INT64
            26 => Some(DmValueType::DATETIME2),
            27 => Some(DmValueType::DATETIME2_TZ),
            _ => None,
        }
    }

    /// Get the wire type code for this value type (dm8/zzn.go).
    pub fn type_code(self) -> i32 {
        match self {
            DmValueType::CHAR => 0,
            DmValueType::VARCHAR2 => 1,
            DmValueType::VARCHAR => 2,
            DmValueType::BIT => 3,
            DmValueType::TINYINT => 5,
            DmValueType::SMALLINT => 6,
            DmValueType::INT => 7,
            DmValueType::BIGINT => 8,
            DmValueType::DECIMAL => 9,
            DmValueType::REAL => 10,
            DmValueType::DOUBLE => 11,
            DmValueType::BLOB => 12,
            DmValueType::BOOLEAN => 13,
            DmValueType::DATE => 14,
            DmValueType::TIME => 15,
            DmValueType::DATETIME => 16,
            DmValueType::TIMESTAMP => 16,   // alias for DATETIME
            DmValueType::BINARY => 17,
            DmValueType::VARBINARY => 18,
            DmValueType::CLOB => 19,
            DmValueType::INTERVAL_YM => 20,
            DmValueType::INTERVAL_DT => 21,
            DmValueType::TIME_TZ => 22,
            DmValueType::DATETIME_TZ => 23,
            DmValueType::DATETIME2 => 26,
            DmValueType::DATETIME2_TZ => 27,
            DmValueType::NUMERIC => 9,      // alias for DECIMAL
            DmValueType::INTERVAL => 20,
            DmValueType::RAW => 18,
            DmValueType::FLOAT => 11,
        }
    }

    /// Get the type name string for protocol messages.
    pub fn type_name(self) -> &'static str {
        match self {
            DmValueType::BIT => "BIT",
            DmValueType::TINYINT => "TINYINT",
            DmValueType::VARCHAR => "VARCHAR",
            DmValueType::INT => "INT",
            DmValueType::BIGINT => "BIGINT",
            DmValueType::SMALLINT => "SMALLINT",
            DmValueType::FLOAT => "FLOAT",
            DmValueType::DOUBLE => "DOUBLE",
            DmValueType::DECIMAL => "DECIMAL",
            DmValueType::DATE => "DATE",
            DmValueType::TIME => "TIME",
            DmValueType::TIMESTAMP => "TIMESTAMP",
            DmValueType::BLOB => "BLOB",
            DmValueType::CLOB => "CLOB",
            DmValueType::INTERVAL => "INTERVAL",
            DmValueType::CHAR => "CHAR",
            DmValueType::BINARY => "BINARY",
            DmValueType::VARBINARY => "VARBINARY",
            DmValueType::NUMERIC => "NUMERIC",
            DmValueType::BOOLEAN => "BOOLEAN",
            DmValueType::DATETIME => "DATETIME",
            DmValueType::VARCHAR2 => "VARCHAR2",
            DmValueType::DATETIME2 => "DATETIME2",
            DmValueType::TIME_TZ => "TIME_TZ",
            DmValueType::DATETIME_TZ => "DATETIME_TZ",
            DmValueType::INTERVAL_YM => "INTERVAL_YM",
            DmValueType::INTERVAL_DT => "INTERVAL_DT",
            DmValueType::RAW => "RAW",
            DmValueType::DATETIME2_TZ => "DATETIME2_TZ",
            DmValueType::REAL => "REAL",
        }
    }
}

/// A decoded DM value.
#[derive(Debug, Clone, PartialEq)]
pub enum DmValue {
    Null,
    Boolean(bool),
    TinyInt(i8),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    Float(f32),
    Double(f64),
    Text(String),
    Bytea(Vec<u8>),
    Decimal(rust_decimal::Decimal),
    /// DATE value (chrono::NaiveDate).
    Date(chrono::NaiveDate),
    /// TIME value (chrono::NaiveTime).
    Time(chrono::NaiveTime),
    /// TIMESTAMP / DATETIME value (chrono::NaiveDateTime).
    Timestamp(chrono::NaiveDateTime),
    /// LOB_LOCATOR: DM server returns a 16-byte locator handle when CLOB/BLOB
    /// data exceeds 2048 bytes. The actual content must be fetched via LOBREAD
    /// protocol messages. This variant stores the raw 16-byte locator.
    LobLocator(LobLocator),
    /// ARRAY / collection column value (`TYPE(v1,v2,…)`).
    Array { type_name: String, items: Vec<DmValue> },
    /// CLASS / RECORD column value (`TYPE(f1,f2,…)`).
    Struct { type_name: String, fields: Vec<DmValue> },
    /// INTERVAL YEAR TO MONTH (wire type 20).
    IntervalYm(IntervalYm),
    /// INTERVAL DAY TO SECOND (wire type 21).
    IntervalDs(IntervalDs),
}

impl DmValue {
    /// A collection / array value: `TYPE(v1,v2,…)`. Bindable as a
    /// composite parameter (see `dameng_types::complex`); `type_name` is
    /// informational — the server's parameter descriptor decides the layout.
    pub fn array(type_name: impl Into<String>, items: impl IntoIterator<Item = impl Into<DmValue>>) -> Self {
        DmValue::Array { type_name: type_name.into(), items: items.into_iter().map(Into::into).collect() }
    }

    /// An object / record value: `TYPE(f1,f2,…)`; one value per field, in
    /// declaration order. Bindable as a composite parameter.
    pub fn structure(type_name: impl Into<String>, fields: impl IntoIterator<Item = impl Into<DmValue>>) -> Self {
        DmValue::Struct { type_name: type_name.into(), fields: fields.into_iter().map(Into::into).collect() }
    }
}

impl ToDmValue for DmValue {
    fn to_dm_value(&self) -> DmValue {
        self.clone()
    }
}

/// One chunk of a LOB as read from the server: `data` is bytes for a BLOB
/// and UTF-8 text for a CLOB; `read_over` says the LOB ended with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LobChunk {
    /// The chunk's bytes.
    pub data: Vec<u8>,
    /// Whether the LOB ended with this chunk.
    pub read_over: bool,
}

/// Where a result set's LOB cells are once the statement has run (go-dm
/// `lobMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LobMode {
    /// Cells hold a [`DmValue::LobLocator`]; read the content on demand with
    /// `read_lob` / `read_lob_chunk` / `lob_chunks` while the statement's
    /// transaction is still the connection's current one (go-dm lobMode 1).
    #[default]
    Locator,
    /// The driver reads every LOB of a result set right after fetching it, so
    /// cells hold the content itself — a BLOB as bytes, a CLOB as text, a
    /// composite decoded — and stay valid after the transaction ends. Costs
    /// two round trips per LOB (go-dm lobMode 2).
    FetchAll,
}

/// NBLOB_HEAD flag of an in-row LOB (go-dm LOB_IN_ROW).
pub const LOB_IN_ROW_FLAG: u8 = 0x01;
/// NBLOB_HEAD flag of an out-of-row LOB (go-dm LOB_OFF_ROW).
pub const LOB_OFF_ROW_FLAG: u8 = 0x02;

/// The inline data of an in-row LOB cell: the head is 43 bytes in the
/// extended LOB format, 13 in the old one.
pub fn lob_in_row_data(cell: &[u8]) -> Option<&[u8]> {
    if cell.len() < 13 || cell[0] != LOB_IN_ROW_FLAG {
        return None;
    }
    let len = i32::from_le_bytes(cell[9..13].try_into().unwrap()) as usize;
    let head = if cell.len() >= 43 + len {
        43
    } else if cell.len() >= 13 + len {
        13
    } else {
        return None;
    };
    Some(&cell[head..head + len])
}

/// A LOB (Large Object) locator returned by the DM server.
///
/// When CLOB/BLOB data exceeds 2048 bytes, DM returns a 16-byte locator
/// instead of the actual data. The locator contains server-side pointers
/// (table ID, column ID, row ID, group/file/page numbers) that can be
/// used with LOBREAD protocol messages to fetch the actual content.
#[derive(Debug, Clone, PartialEq)]
pub struct LobLocator {
    /// Raw NBLOB_HEAD bytes from DM server (may be >16 for new LOB format).
    pub raw: Vec<u8>,
    /// Whether this is a CLOB (true) or BLOB (false).
    pub is_clob: bool,
    /// Table ID from column metadata or NBLOB_HEAD extended section.
    /// Used by LOBREAD protocol to locate the LOB data on the server.
    pub tab_id: i32,
    /// Column ID from column metadata.
    /// Used by LOBREAD protocol to locate the LOB data on the server.
    pub col_id: i16,
    /// Current file ID for LOBREAD cursor tracking. Updated after each read.
    pub cur_file_id: i16,
    /// Current page number for LOBREAD cursor tracking. Updated after each read.
    pub cur_page_no: i32,
    /// Accumulated offset for LOBREAD cursor tracking. Updated after each read.
    pub total_offset: i32,
}

#[allow(unused)]
impl LobLocator {
    /// NBLOB_HEAD offsets (matching dm_go constants).
    /// NBLOB_HEAD_IN_ROW_FLAG = 0 (1 byte)
    /// NBLOB_HEAD_BLOBID = 1 (8 bytes)
    /// NBLOB_HEAD_BLOB_LEN = 9 (4 bytes)
    /// NBLOB_HEAD_OUTROW_GROUPID = 13 (2 bytes - USINT)
    /// NBLOB_HEAD_OUTROW_FILEID = 15 (2 bytes - USINT)
    /// NBLOB_HEAD_OUTROW_PAGENO = 17 (4 bytes - ULINT)
    /// NBLOB_EX_HEAD_TABLE_ID = 21 (4 bytes - ULINT)
    /// NBLOB_EX_HEAD_COL_ID = 25 (2 bytes - USINT)
    /// NBLOB_EX_HEAD_ROW_ID = 27 (8 bytes - DDWORD)
    /// NBLOB_EX_HEAD_FPA_GRPID = 35 (2 bytes - USINT)
    /// NBLOB_EX_HEAD_FPA_FILEID = 37 (2 bytes - USINT)
    /// NBLOB_EX_HEAD_FPA_PAGENO = 39 (4 bytes - ULINT)
    const IN_ROW_FLAG: usize = 0;
    const BLOBID: usize = 1;
    const BLOB_LEN: usize = 9;
    const GROUPID: usize = 13;
    const FILEID: usize = 15;
    const PAGENO: usize = 17;
    const EX_TABLE_ID: usize = 21;
    const EX_COL_ID: usize = 25;
    const EX_ROW_ID: usize = 27;
    const EX_FPA_GRPID: usize = 35;
    const EX_FPA_FILEID: usize = 37;
    const EX_FPA_PAGENO: usize = 39;

    /// Create a LOB locator from NBLOB_HEAD raw bytes returned by DM server.
    ///
    /// NBLOB_HEAD layout (out-of-row):
    /// - Off 0:  in_row_flag (1 byte, 0x02 = out-of-row)
    /// - Off 1:  blob_id (8 bytes LE i64)
    /// - Off 9:  group_id (2 bytes LE i16)
    /// - Off 11: file_id (2 bytes LE i16)
    /// - Off 13: page_no (4 bytes LE i32)
    /// - Off 17: (extended section if present)
    /// - Off 21: tab_id (4 bytes LE i32)
    /// - Off 25: col_id (2 bytes LE i16)
    /// - Off 27: row_id (8 bytes LE i64)
    ///
    /// tab_id and col_id can also come from the column metadata in the
    /// EXEC_RESPONSE header (parsed separately), in which case use
    /// `with_tab_col_id()` to set them.
    pub fn from_nblob_head(data: Vec<u8>, is_clob: bool) -> Self {
        let mut tab_id = 0;
        let mut col_id = 0;

        // Try to extract tab_id/col_id from extended NBLOB_HEAD section
        if data.len() >= 29 {
            tab_id = i32::from_le_bytes([
                data[Self::EX_TABLE_ID],
                data[Self::EX_TABLE_ID + 1],
                data[Self::EX_TABLE_ID + 2],
                data[Self::EX_TABLE_ID + 3],
            ]);
            col_id = i16::from_le_bytes([
                data[Self::EX_COL_ID],
                data[Self::EX_COL_ID + 1],
            ]);
        }

        Self {
            raw: data,
            is_clob,
            tab_id,
            col_id,
            cur_file_id: 0,
            cur_page_no: 0,
            total_offset: 0,
        }
    }

    /// Set tab_id/col_id from column metadata (overrides NBLOB_HEAD values).
    /// This is called by the response parser after reading the column header.
    pub fn with_tab_col_id(mut self, tab_id: i32, col_id: i16) -> Self {
        self.tab_id = tab_id;
        self.col_id = col_id;
        self
    }

    /// Get the lob_flag value: 0 = BLOB (byte), 1 = CLOB (char).
    pub fn lob_flag(&self) -> u8 {
        if self.is_clob { 1 } else { 0 }
    }

    /// Get the blob_id from the NBLOB_HEAD format (offset 1, 8 bytes LE).
    pub fn blob_id(&self) -> i64 {
        if self.raw.len() >= Self::BLOBID + 8 {
            let bytes: [u8; 8] = self.raw[Self::BLOBID..Self::BLOBID + 8].try_into().unwrap();
            i64::from_le_bytes(bytes)
        } else {
            0
        }
    }

    /// Get the group ID for out-of-row locators (offset 13, 2 bytes LE i16).
    pub fn group_id(&self) -> i16 {
        if self.raw.len() >= Self::GROUPID + 2 {
            i16::from_le_bytes([
                self.raw[Self::GROUPID],
                self.raw[Self::GROUPID + 1],
            ])
        } else {
            -1
        }
    }

    /// Get the file ID for out-of-row locators (offset 15, 2 bytes LE i16).
    pub fn file_id(&self) -> i16 {
        if self.raw.len() >= Self::FILEID + 2 {
            i16::from_le_bytes([
                self.raw[Self::FILEID],
                self.raw[Self::FILEID + 1],
            ])
        } else {
            -1
        }
    }

    /// Get the page number for out-of-row locators (offset 17, 4 bytes LE i32).
    pub fn page_no(&self) -> i32 {
        if self.raw.len() >= Self::PAGENO + 4 {
            let bytes: [u8; 4] = self.raw[Self::PAGENO..Self::PAGENO + 4].try_into().unwrap();
            i32::from_le_bytes(bytes)
        } else {
            -1
        }
    }

    /// Get the row_id from extended section (offset 27, 8 bytes LE i64).
    pub fn row_id(&self) -> i64 {
        if self.raw.len() >= Self::EX_ROW_ID + 8 {
            let bytes: [u8; 8] = self.raw[Self::EX_ROW_ID..Self::EX_ROW_ID + 8].try_into().unwrap();
            i64::from_le_bytes(bytes)
        } else {
            0
        }
    }

    /// Get the extended group ID (offset 35, 2 bytes LE i16).
    pub fn ex_group_id(&self) -> i16 {
        if self.raw.len() >= Self::EX_FPA_GRPID + 2 {
            i16::from_le_bytes([
                self.raw[Self::EX_FPA_GRPID],
                self.raw[Self::EX_FPA_GRPID + 1],
            ])
        } else {
            0
        }
    }

    /// Get the extended file ID (offset 37, 2 bytes LE i16).
    pub fn ex_file_id(&self) -> i16 {
        if self.raw.len() >= Self::EX_FPA_FILEID + 2 {
            i16::from_le_bytes([
                self.raw[Self::EX_FPA_FILEID],
                self.raw[Self::EX_FPA_FILEID + 1],
            ])
        } else {
            0
        }
    }

    /// Get the extended page number (offset 39, 4 bytes LE i32).
    pub fn ex_page_no(&self) -> i32 {
        if self.raw.len() >= Self::EX_FPA_PAGENO + 4 {
            let bytes: [u8; 4] = self.raw[Self::EX_FPA_PAGENO..Self::EX_FPA_PAGENO + 4]
                .try_into()
                .unwrap();
            i32::from_le_bytes(bytes)
        } else {
            0
        }
    }

    /// Check if extended section is present (NewLobFlag).
    pub fn has_extended(&self) -> bool {
        self.raw.len() >= Self::EX_TABLE_ID + 4
    }

    /// Whether the data travels in the cell itself (`LOB_IN_ROW`, flag 1)
    /// rather than at an out-of-row location (flag 2).
    pub fn is_in_row(&self) -> bool {
        self.raw.first() == Some(&LOB_IN_ROW_FLAG)
    }

    /// The inline data of an in-row LOB; `None` for an out-of-row locator.
    pub fn in_row_data(&self) -> Option<&[u8]> {
        lob_in_row_data(&self.raw)
    }

    /// Control bytes that reference the LOB server-side (go-dm
    /// `lob.buildCtlData`): flag `LOB_OFF_ROW`, blob id, length -1, group /
    /// file / page, then — for the extended LOB format — table, column, row
    /// and the FPA location. Binding a locator sends these instead of the
    /// data, and the server copies the LOB.
    pub fn control_bytes(&self, extended: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(if extended { Self::EX_FPA_PAGENO + 4 } else { Self::EX_TABLE_ID });
        out.push(LOB_OFF_ROW_FLAG);
        out.extend_from_slice(&self.blob_id().to_le_bytes());
        out.extend_from_slice(&(-1i32).to_le_bytes()); // length unknown
        out.extend_from_slice(&self.group_id().to_le_bytes());
        out.extend_from_slice(&self.file_id().to_le_bytes());
        out.extend_from_slice(&self.page_no().to_le_bytes());
        if extended {
            out.extend_from_slice(&self.tab_id.to_le_bytes());
            out.extend_from_slice(&self.col_id.to_le_bytes());
            out.extend_from_slice(&self.row_id().to_le_bytes());
            out.extend_from_slice(&self.ex_group_id().to_le_bytes());
            out.extend_from_slice(&self.ex_file_id().to_le_bytes());
            out.extend_from_slice(&self.ex_page_no().to_le_bytes());
        }
        out
    }

    /// Point the locator at the LOB's new location after a write: a written
    /// LOB lives out-of-row from then on (go-dm DmBlob.Write).
    pub fn relocate(
        &mut self,
        blob_id: i64,
        file_id: i16,
        page_no: i32,
        cur_file_id: i16,
        cur_page_no: i32,
        total_offset: i32,
    ) {
        if self.raw.len() < Self::PAGENO + 4 {
            self.raw.resize(Self::PAGENO + 4, 0);
        }
        self.raw[0] = LOB_OFF_ROW_FLAG;
        self.raw[Self::BLOBID..Self::BLOBID + 8].copy_from_slice(&blob_id.to_le_bytes());
        self.raw[Self::FILEID..Self::FILEID + 2].copy_from_slice(&file_id.to_le_bytes());
        self.raw[Self::PAGENO..Self::PAGENO + 4].copy_from_slice(&page_no.to_le_bytes());
        self.update_cursor(cur_file_id, cur_page_no, total_offset);
    }

    /// Adopt the blob id the server assigned in a LOBTRUNCATE answer and
    /// restart the read cursor.
    pub fn set_blob_id(&mut self, blob_id: i64) {
        if self.raw.len() < Self::BLOBID + 8 {
            self.raw.resize(Self::BLOBID + 8, 0);
        }
        self.raw[Self::BLOBID..Self::BLOBID + 8].copy_from_slice(&blob_id.to_le_bytes());
        self.raw[0] = LOB_OFF_ROW_FLAG;
        self.init_cursor();
    }

    /// Update the cursor state from a LOBREAD response.
    ///
    /// After each LOBREAD, the server returns updated `curFileId`, `curPageNo`,
    /// and `totalOffset` values. This method updates the locator so subsequent
    /// reads continue from the correct position.
    ///
    /// This is a mutable reference — clone the locator before calling this
    /// if you need to preserve the original.
    pub fn update_cursor(&mut self, cur_file_id: i16, cur_page_no: i32, total_offset: i32) {
        self.cur_file_id = cur_file_id;
        self.cur_page_no = cur_page_no;
        self.total_offset = total_offset;
    }

    /// Initialize cursor from the initial LOB locator values.
    ///
    /// On the first read, `curFileId` = `fileId` and `curPageNo` = `pageNo`.
    pub fn init_cursor(&mut self) {
        self.cur_file_id = self.file_id();
        self.cur_page_no = self.page_no();
        self.total_offset = 0;
    }
}

impl From<i32> for DmValue {
    fn from(v: i32) -> Self {
        DmValue::Int(v)
    }
}

impl From<i64> for DmValue {
    fn from(v: i64) -> Self {
        DmValue::BigInt(v)
    }
}

impl From<String> for DmValue {
    fn from(v: String) -> Self {
        DmValue::Text(v)
    }
}

impl From<&str> for DmValue {
    fn from(v: &str) -> Self {
        DmValue::Text(v.to_string())
    }
}

impl From<bool> for DmValue {
    fn from(v: bool) -> Self {
        DmValue::Boolean(v)
    }
}

impl From<f64> for DmValue {
    fn from(v: f64) -> Self {
        DmValue::Double(v)
    }
}

impl From<Vec<u8>> for DmValue {
    fn from(v: Vec<u8>) -> Self {
        DmValue::Bytea(v)
    }
}

// --- Option<T> From impls ---

impl From<Option<i8>> for DmValue {
    fn from(v: Option<i8>) -> Self {
        v.map(DmValue::TinyInt).unwrap_or(DmValue::Null)
    }
}

impl From<Option<i16>> for DmValue {
    fn from(v: Option<i16>) -> Self {
        v.map(DmValue::SmallInt).unwrap_or(DmValue::Null)
    }
}

impl From<Option<i32>> for DmValue {
    fn from(v: Option<i32>) -> Self {
        v.map(DmValue::Int).unwrap_or(DmValue::Null)
    }
}

impl From<Option<i64>> for DmValue {
    fn from(v: Option<i64>) -> Self {
        v.map(DmValue::BigInt).unwrap_or(DmValue::Null)
    }
}

impl From<Option<f32>> for DmValue {
    fn from(v: Option<f32>) -> Self {
        v.map(DmValue::Float).unwrap_or(DmValue::Null)
    }
}

impl From<Option<f64>> for DmValue {
    fn from(v: Option<f64>) -> Self {
        v.map(DmValue::Double).unwrap_or(DmValue::Null)
    }
}

impl From<Option<String>> for DmValue {
    fn from(v: Option<String>) -> Self {
        v.map(DmValue::Text).unwrap_or(DmValue::Null)
    }
}

impl From<Option<&str>> for DmValue {
    fn from(v: Option<&str>) -> Self {
        v.map(|s| s.to_string())
            .map(DmValue::Text)
            .unwrap_or(DmValue::Null)
    }
}

impl From<Option<bool>> for DmValue {
    fn from(v: Option<bool>) -> Self {
        v.map(DmValue::Boolean).unwrap_or(DmValue::Null)
    }
}

impl From<Option<Vec<u8>>> for DmValue {
    fn from(v: Option<Vec<u8>>) -> Self {
        v.map(DmValue::Bytea).unwrap_or(DmValue::Null)
    }
}

/// Trait for dynamic parameter binding — SQLx-style `&[&dyn ToDmValue]` support.
///
/// # Example
///
/// ```ignore
/// let name = "Alice";
/// let age: i32 = 30;
/// let rows = client.query_with_params(
///     "SELECT * FROM person WHERE name = ? AND age > ?",
///     &[&name, &age],
/// )?;
/// ```
pub trait ToDmValue: Sync {
    /// Convert this value into a `DmValue`.
    fn to_dm_value(&self) -> DmValue;
}

// --- ToDmValue implementations for concrete types ---

macro_rules! impl_to_dm_value {
    ($($ty:ty => $variant:ident),* $(,)?) => {
        $(
            impl ToDmValue for $ty {
                fn to_dm_value(&self) -> DmValue {
                    DmValue::$variant(*self)
                }
            }
        )*
    };
}

impl_to_dm_value!(
    bool => Boolean,
    i8 => TinyInt,
    i16 => SmallInt,
    i32 => Int,
    i64 => BigInt,
    f32 => Float,
    f64 => Double,
);

impl ToDmValue for u8 {
    fn to_dm_value(&self) -> DmValue {
        DmValue::TinyInt(*self as i8)
    }
}

impl ToDmValue for u16 {
    fn to_dm_value(&self) -> DmValue {
        DmValue::SmallInt(*self as i16)
    }
}

impl ToDmValue for u32 {
    fn to_dm_value(&self) -> DmValue {
        if *self <= i32::MAX as u32 {
            DmValue::Int(*self as i32)
        } else {
            DmValue::BigInt(*self as i64)
        }
    }
}

impl ToDmValue for u64 {
    fn to_dm_value(&self) -> DmValue {
        if *self <= i64::MAX as u64 {
            DmValue::BigInt(*self as i64)
        } else {
            DmValue::Text(self.to_string())
        }
    }
}

// Blanket impl: `&T` where `T: ToDmValue` delegates to T.
// This lets `&[&id, &name]` work when `name: &str` (producing `&&str`).
impl<T: ToDmValue + ?Sized> ToDmValue for &T {
    fn to_dm_value(&self) -> DmValue {
        T::to_dm_value(*self)
    }
}

impl ToDmValue for str {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Text(self.to_string())
    }
}

impl ToDmValue for String {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Text(self.clone())
    }
}

impl ToDmValue for [u8] {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Bytea(self.to_vec())
    }
}

impl ToDmValue for Vec<u8> {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Bytea(self.clone())
    }
}

// --- Option<T> implementations ---

macro_rules! impl_option_to_dm_value {
    ($($ty:ty),* $(,)?) => {
        $(
            impl ToDmValue for Option<$ty> {
                fn to_dm_value(&self) -> DmValue {
                    match self {
                        Some(v) => v.to_dm_value(),
                        None => DmValue::Null,
                    }
                }
            }
        )*
    };
}

impl_option_to_dm_value!(bool, i8, i16, i32, i64, f32, f64, String);
impl_option_to_dm_value!(rust_decimal::Decimal);
impl_option_to_dm_value!(chrono::NaiveDate);
impl_option_to_dm_value!(chrono::NaiveDateTime);

impl ToDmValue for Option<&str> {
    fn to_dm_value(&self) -> DmValue {
        self.map(|s| s.to_string())
            .map(DmValue::Text)
            .unwrap_or(DmValue::Null)
    }
}

impl ToDmValue for Option<Vec<u8>> {
    fn to_dm_value(&self) -> DmValue {
        self.clone().map(DmValue::Bytea).unwrap_or(DmValue::Null)
    }
}

// --- ToDmValue for chrono / rust_decimal types ---

impl ToDmValue for rust_decimal::Decimal {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Decimal(*self)
    }
}

impl ToDmValue for chrono::NaiveDate {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Date(*self)
    }
}

impl ToDmValue for chrono::NaiveTime {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Time(*self)
    }
}

impl ToDmValue for chrono::NaiveDateTime {
    fn to_dm_value(&self) -> DmValue {
        DmValue::Timestamp(*self)
    }
}

/// Encode a Rust value to DM protocol bytes.
pub fn encode_value(ty: DmValueType, value: &DmValue) -> Vec<u8> {
    match ty {
        DmValueType::INT => {
            if let DmValue::Int(v) = value {
                v.to_le_bytes().to_vec()
            } else {
                vec![0; 4]
            }
        }
        DmValueType::BIGINT => {
            if let DmValue::BigInt(v) = value {
                v.to_le_bytes().to_vec()
            } else {
                vec![0; 8]
            }
        }
        DmValueType::SMALLINT => {
            if let DmValue::SmallInt(v) = value {
                v.to_le_bytes().to_vec()
            } else {
                vec![0; 2]
            }
        }
        DmValueType::FLOAT | DmValueType::REAL => {
            // Always 4 bytes
            if let DmValue::Float(v) = value {
                v.to_le_bytes().to_vec()
            } else if let DmValue::Double(v) = value {
                (*v as f32).to_le_bytes().to_vec()
            } else {
                vec![0u8; 4]
            }
        }
        DmValueType::DOUBLE => {
            // Always 8 bytes
            if let DmValue::Double(v) = value {
                v.to_le_bytes().to_vec()
            } else if let DmValue::Float(v) = value {
                (*v as f64).to_le_bytes().to_vec()
            } else {
                vec![0u8; 8]
            }
        }
        DmValueType::BIT | DmValueType::BOOLEAN => {
            if let DmValue::Boolean(v) = value {
                vec![if *v { 1 } else { 0 }]
            } else {
                vec![0]
            }
        }
        DmValueType::VARCHAR | DmValueType::CHAR | DmValueType::CLOB | DmValueType::VARCHAR2 => {
            if let DmValue::Text(v) = value {
                v.as_bytes().to_vec()
            } else {
                vec![]
            }
        }
        DmValueType::BLOB | DmValueType::BINARY | DmValueType::VARBINARY | DmValueType::RAW => {
            if let DmValue::Bytea(v) = value {
                v.clone()
            } else {
                vec![]
            }
        }
        DmValueType::DECIMAL | DmValueType::NUMERIC => {
            if let DmValue::Decimal(v) = value {
                v.to_string().as_bytes().to_vec()
            } else {
                vec![]
            }
        }
        DmValueType::TINYINT => {
            if let DmValue::TinyInt(v) = value {
                v.to_le_bytes().to_vec()
            } else {
                vec![0]
            }
        }
        DmValueType::DATE | DmValueType::TIME | DmValueType::TIMESTAMP
        | DmValueType::DATETIME | DmValueType::DATETIME2 | DmValueType::TIME_TZ
        | DmValueType::DATETIME_TZ | DmValueType::DATETIME2_TZ => {
            if let DmValue::Date(d) = value {
                d.format("%Y-%m-%d").to_string().as_bytes().to_vec()
            } else if let DmValue::Time(t) = value {
                t.format("%H:%M:%S").to_string().as_bytes().to_vec()
            } else if let DmValue::Timestamp(ts) = value {
                ts.format("%Y-%m-%d %H:%M:%S").to_string().as_bytes().to_vec()
            } else if let DmValue::Text(v) = value {
                v.as_bytes().to_vec()
            } else {
                vec![]
            }
        }
        // Generic INTERVAL (type_code=15) — send as text, server parses it.
        DmValueType::INTERVAL => {
            if let DmValue::Text(v) = value {
                v.as_bytes().to_vec()
            } else {
                vec![]
            }
        }
        // INTERVAL_YM (type_code=27): year-month interval, 12 bytes.
        // Binary layout: year(LE i32, 4) + month(LE i32, 4) + padding(4).
        // Text input: "Y-M" (e.g., "1-2" = 1 year 2 months) or just "Y".
        DmValueType::INTERVAL_YM => {
            if let DmValue::Text(v) = value {
                encode_interval_ym(v)
            } else {
                vec![0; 12]
            }
        }
        // INTERVAL_DT (type_code=28): day-time interval, 24 bytes.
        // Binary layout: day(LE i32, 4) + hour(LE i32, 4) + minute(LE i32, 4)
        //                  + second(LE i32, 4) + nanoseconds(LE i64, 8).
        // Text input: "D HH:MI:SS.FF" (e.g., "1 2:3:4.5" = 1 day, 2h 3m 4.5s)
        //            or "HH:MI:SS.FF" (day defaults to 0).
        DmValueType::INTERVAL_DT => {
            if let DmValue::Text(v) = value {
                encode_interval_dt(v)
            } else {
                vec![0; 24]
            }
        }
    }
}

/// Encode an INTERVAL YEAR TO MONTH text string to DM binary format (12 bytes).
///
/// Binary layout: year(LE i32, 4) + month(LE i32, 4) + padding(4 zero bytes).
///
/// Accepted text formats:
/// - "Y-M"  (e.g., "1-2" = 1 year 2 months)
/// - "+Y-M" or "-Y-M" for signed intervals
/// - "Y"     (months default to 0)
fn encode_interval_ym(s: &str) -> Vec<u8> {
    let mut year: i32 = 0;
    let mut month: i32 = 0;

    let trimmed = s.trim();
    let (sign, rest) = if let Some(stripped) = trimmed.strip_prefix('+') {
        (1i32, stripped.trim())
    } else if let Some(stripped) = trimmed.strip_prefix('-') {
        (-1, stripped.trim())
    } else {
        (1, trimmed)
    };

    if let Some((y_str, m_str)) = rest.split_once('-') {
        if let Ok(y) = y_str.trim().parse::<i32>() {
            year = y;
        }
        if let Ok(m) = m_str.trim().parse::<i32>() {
            month = m;
        }
    } else if let Ok(y) = rest.trim().parse::<i32>() {
        year = y;
    }

    let mut buf = Vec::with_capacity(12);
    buf.extend_from_slice(&(year * sign).to_le_bytes());
    buf.extend_from_slice(&(month * sign).to_le_bytes());
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf
}

/// Encode an INTERVAL DAY TO SECOND text string to DM binary format (24 bytes).
///
/// Binary layout: day(LE i32, 4) + hour(LE i32, 4) + minute(LE i32, 4)
///                  + second(LE i32, 4) + nanoseconds(LE i64, 8).
///
/// Accepted text formats:
/// - "D HH:MI:SS.FF"   (e.g., "1 2:3:4.5" = 1 day, 2h 3m 4.5s)
/// - "HH:MI:SS.FF"     (day defaults to 0)
/// - "+D HH:MI:SS.FF" or "-D HH:MI:SS.FF" for signed intervals
fn encode_interval_dt(s: &str) -> Vec<u8> {
    let mut day: i32 = 0;
    let mut hour: i32 = 0;
    let mut minute: i32 = 0;
    let mut second: i32 = 0;
    let mut nanosecond: i64 = 0;

    let trimmed = s.trim();
    let (sign, rest) = if let Some(stripped) = trimmed.strip_prefix('+') {
        (1i32, stripped.trim())
    } else if let Some(stripped) = trimmed.strip_prefix('-') {
        (-1, stripped.trim())
    } else {
        (1, trimmed)
    };

    // Try "D HH:MI:SS.FF" format first
    let rest_for_parse = if rest.contains(' ') {
        // "D HH:MI:SS.FF" — extract day
        if let Some((d_part, time_part)) = rest.split_once(' ') {
            if let Ok(d) = d_part.trim().parse::<i32>() {
                day = d;
            }
            time_part.trim()
        } else {
            rest
        }
    } else {
        rest
    };

    // Parse HH:MI:SS.FF
    if let Some((time, frac_str)) = rest_for_parse.split_once('.') {
        let parts: Vec<&str> = time.split(':').collect();
        if parts.len() >= 3 {
            if let Ok(h) = parts[0].parse::<i32>() { hour = h; }
            if let Ok(m) = parts[1].parse::<i32>() { minute = m; }
            if let Ok(s_val) = parts[2].parse::<i32>() { second = s_val; }
        } else if parts.len() == 2 {
            if let Ok(h) = parts[0].parse::<i32>() { hour = h; }
            if let Ok(m) = parts[1].parse::<i32>() { minute = m; }
        }
        // Nanoseconds from fractional seconds (scale the fractional digits)
        if let Ok(f) = frac_str.parse::<f64>() {
            nanosecond = (f * 1_000_000_000.0) as i64;
        }
    } else {
        let parts: Vec<&str> = rest_for_parse.split(':').collect();
        if parts.len() >= 3 {
            if let Ok(h) = parts[0].parse::<i32>() { hour = h; }
            if let Ok(m) = parts[1].parse::<i32>() { minute = m; }
            if let Ok(s_val) = parts[2].parse::<i32>() { second = s_val; }
        } else if parts.len() == 2 {
            if let Ok(h) = parts[0].parse::<i32>() { hour = h; }
            if let Ok(m) = parts[1].parse::<i32>() { minute = m; }
        }
    }

    let mut buf = Vec::with_capacity(24);
    buf.extend_from_slice(&(day * sign).to_le_bytes());
    buf.extend_from_slice(&(hour * sign).to_le_bytes());
    buf.extend_from_slice(&(minute * sign).to_le_bytes());
    buf.extend_from_slice(&(second * sign).to_le_bytes());
    buf.extend_from_slice(&(nanosecond * sign as i64).to_le_bytes());
    buf
}

/// Parse a raw output parameter value from the EXEC_RESPONSE frame.
///
/// After executing a stored procedure with OUTPUT or INPUT_OUTPUT parameters,
/// this helper decodes the raw bytes returned by the server into a `DmValue`
/// based on the parameter's type code.
///
/// # Arguments
/// * `bytes` - The raw bytes of the parameter value.
/// * `type_code` - The DM type code (e.g., 4 for INT, 3 for VARCHAR).
///
/// # Returns
/// * `Some(DmValue)` if the value could be decoded.
/// * `None` if the type is unknown or the data is empty/invalid.
pub fn parse_output_param_value(bytes: &[u8], type_code: i32) -> Option<DmValue> {
    if bytes.is_empty() {
        return Some(DmValue::Null);
    }
    let ty = DmValueType::from_type_code(type_code)?;
    decode_value(ty, bytes, None)
}

/// Decode DM binary DECIMAL format (matches Go driver dm8/o.go decodeDecimal).
/// Cell: [flag u8][digit-pair bytes...]; flag bit7 = sign; exp = flag - 0xC1
/// (positive) / 0x3E - flag (negative); weight = exp*2 - (len(digits)-2).
fn decode_dm_binary_decimal(data: &[u8]) -> Option<rust_decimal::Decimal> {
    const FLAG_ZERO: u8 = 0x80;
    const FLAG_POSITIVE: i32 = 0xC1;
    const FLAG_NEGTIVE: i32 = 0x3E;
    const NUM_POSITIVE: i32 = 1;
    const NUM_NEGTIVE: i32 = 101;

    if data.is_empty() || data.len() > 21 {
        return None;
    }
    if data[0] == FLAG_ZERO || data.len() == 1 {
        return Some(rust_decimal::Decimal::ZERO);
    }
    let positive = data[0] & FLAG_ZERO != 0;
    let flag = data[0] as i32;
    let exp = if positive { flag - FLAG_POSITIVE } else { FLAG_NEGTIVE - flag };
    let mut sf = String::new();
    for &b in &data[1..] {
        let digit = if positive {
            b as i32 - NUM_POSITIVE
        } else {
            NUM_NEGTIVE - b as i32
        };
        if !(0..=99).contains(&digit) {
            break;
        }
        if digit < 10 {
            sf.push('0');
        }
        sf.push_str(&digit.to_string());
    }
    if sf.is_empty() {
        return None;
    }
    // weight = exp*2 - (len(digits) - 2) — decimal point position vs digits
    let weight = exp * 2 - (sf.len() as i32 - 2);
    let int_val: i128 = sf.parse().ok()?;
    let scale: u32 = if weight < 0 { (-weight) as u32 } else { 0 };
    let magnitude = if weight < 0 {
        int_val
    } else {
        int_val * 10i128.pow(weight as u32)
    };
    let d = rust_decimal::Decimal::from_i128_with_scale(magnitude, scale);
    Some(if positive { d } else { -d })
}

/// Decode DM protocol bytes to a Rust value.
///
/// # Arguments
/// * `ty` - The DM value type
/// * `data` - The raw bytes to decode
/// * `lob_meta` - Optional LOB column metadata (tab_id, col_id). Used to populate
///   the LobLocator when decoding out-of-row BLOB/CLOB values.
pub fn decode_value(ty: DmValueType, data: &[u8], lob_meta: Option<(i32, i16)>) -> Option<DmValue> {
    if data.is_empty() {
        return Some(DmValue::Null);
    }

    match ty {
        DmValueType::INT => {
            if data.len() >= 4 {
                let v = i32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                Some(DmValue::Int(v))
            } else {
                None
            }
        }
        DmValueType::BIGINT => {
            if data.len() >= 8 {
                let v = i64::from_le_bytes([
                    data[0], data[1], data[2], data[3],
                    data[4], data[5], data[6], data[7],
                ]);
                Some(DmValue::BigInt(v))
            } else {
                None
            }
        }
        DmValueType::SMALLINT => {
            if data.len() >= 2 {
                let v = i16::from_le_bytes([data[0], data[1]]);
                Some(DmValue::SmallInt(v))
            } else {
                None
            }
        }
        DmValueType::DOUBLE => {
            if data.len() >= 8 {
                let bytes: [u8; 8] = data[..8].try_into().ok()?;
                let v = f64::from_le_bytes(bytes);
                Some(DmValue::Double(v))
            } else {
                None
            }
        }
        DmValueType::FLOAT | DmValueType::REAL => {
            if data.len() >= 4 {
                let v = f32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                Some(DmValue::Float(v))
            } else {
                None
            }
        }
        DmValueType::BIT | DmValueType::BOOLEAN => {
            Some(DmValue::Boolean(data[0] != 0))
        }
        DmValueType::VARCHAR | DmValueType::CHAR | DmValueType::VARCHAR2 => {
            String::from_utf8(data.to_vec()).ok().map(DmValue::Text)
        }
        DmValueType::CLOB => {
            // DM returns NBLOB_HEAD format for CLOB values:
            // - in_row=0x01: inline data follows (13-byte header: flag(1) + blob_id(8) + blob_len(4) + data)
            // - in_row=0x02: out-of-row LOB locator (needs LOBREAD protocol)
            // - legacy: exactly 16 bytes (old LOB_LOCATOR format)
            if data.len() >= 13 && data[0] == 0x01 {
                // Inline LOB data: the head is 13 bytes in the old LOB format,
                // 43 in the extended one (see `lob_in_row_data`).
                let blob_len = u32::from_le_bytes([data[9], data[10], data[11], data[12]]) as usize;
                match lob_in_row_data(data) {
                    Some(inline_data) if inline_data.len() == blob_len => {
                        String::from_utf8(inline_data.to_vec()).ok().map(DmValue::Text)
                    }
                    _ => None,
                }
            } else if data.len() >= 13 && data[0] == 0x02 {
                // Out-of-row CLOB locator
                let mut loc = LobLocator::from_nblob_head(data.to_vec(), true);
                if let Some((tab_id, col_id)) = lob_meta {
                    loc = loc.with_tab_col_id(tab_id, col_id);
                }
                Some(DmValue::LobLocator(loc))
            } else if data.len() == 16 {
                // Legacy 16-byte LOB_LOCATOR format
                let mut loc = LobLocator::from_nblob_head(data.to_vec(), true);
                if let Some((tab_id, col_id)) = lob_meta {
                    loc = loc.with_tab_col_id(tab_id, col_id);
                }
                Some(DmValue::LobLocator(loc))
            } else {
                String::from_utf8(data.to_vec()).ok().map(DmValue::Text)
            }
        }
        DmValueType::BINARY | DmValueType::VARBINARY | DmValueType::RAW => {
            Some(DmValue::Bytea(data.to_vec()))
        }
        DmValueType::BLOB => {
            // DM returns NBLOB_HEAD format for BLOB values (same as CLOB):
            // - in_row=0x01: inline data follows
            // - in_row=0x02: out-of-row LOB locator
            if data.len() >= 13 && data[0] == 0x01 {
                // Inline BLOB data
                match lob_in_row_data(data) {
                    Some(inline_data) => Some(DmValue::Bytea(inline_data.to_vec())),
                    None => None,
                }
            } else if data.len() >= 13 && data[0] == 0x02 {
                // Out-of-row BLOB locator
                let mut loc = LobLocator::from_nblob_head(data.to_vec(), false);
                if let Some((tab_id, col_id)) = lob_meta {
                    loc = loc.with_tab_col_id(tab_id, col_id);
                }
                Some(DmValue::LobLocator(loc))
            } else if data.len() == 16 {
                // Legacy 16-byte LOB_LOCATOR format
                let mut loc = LobLocator::from_nblob_head(data.to_vec(), false);
                if let Some((tab_id, col_id)) = lob_meta {
                    loc = loc.with_tab_col_id(tab_id, col_id);
                }
                Some(DmValue::LobLocator(loc))
            } else {
                Some(DmValue::Bytea(data.to_vec()))
            }
        }
        DmValueType::DECIMAL | DmValueType::NUMERIC => {
            // Try text format first (ASCII digits)
            if let Ok(s) = std::str::from_utf8(data) {
                if let Ok(d) = rust_decimal::Decimal::from_str(s.trim()) {
                    return Some(DmValue::Decimal(d));
                }
            }
            // Try DM binary DECIMAL format (matches Go driver o.go)
            decode_dm_binary_decimal(data).map(DmValue::Decimal)
        }
        DmValueType::TINYINT => Some(DmValue::TinyInt(data[0] as i8)),
        // Intervals are fixed-layout cells, not packed datetimes:
        // YEAR TO MONTH = 12 bytes, DAY TO SECOND = 24 bytes.
        DmValueType::INTERVAL | DmValueType::INTERVAL_YM => {
            IntervalYm::from_bytes(data).map(DmValue::IntervalYm)
        }
        DmValueType::INTERVAL_DT => IntervalDs::from_bytes(data).map(DmValue::IntervalDs),
        DmValueType::DATE
        | DmValueType::TIME
        | DmValueType::TIMESTAMP
        | DmValueType::DATETIME
        | DmValueType::DATETIME2
        | DmValueType::TIME_TZ
        | DmValueType::DATETIME_TZ
        | DmValueType::DATETIME2_TZ => {
            // Packed temporal cells (h.go dmdtDecodeFast): DATE=3B, TIME=5B,
            // DATETIME=8B, DATETIME2=9B, TZ variants +2B. Decode binary FIRST —
            // packed bytes must never fall through to a UTF-8 text guess.
            let packed: Option<DmValue> = match data.len() {
                3 => {
                    let year = (i32::from(u16::from_le_bytes([data[0], data[1]])) & 0x7FFF).into();
                    let month = (((data[1] >> 7) & 0x1) as u32) + (((data[2] & 0x07) as u32) << 1);
                    let day = (((data[2] & 0xF8) >> 3) & 0x1F) as u32;
                    chrono::NaiveDate::from_ymd_opt(year, month, day).map(DmValue::Date)
                }
                5 => {
                    let hour = (data[0] & 0x1F) as u32;
                    let minute = (((data[0] >> 5) & 0x07) + ((data[1] & 0x07) << 3)) as u32;
                    let second = (((data[1] >> 3) & 0x1f) + ((data[2] & 0x01) << 5)) as u32;
                    let nano = ((((data[2] >> 1) & 0x7f) as u32)
                        + (((data[3] & 0xff) as u32) << 7)
                        + (((data[4] & 0x1F) as u32) << 15))
                        * 1000;
                    chrono::NaiveTime::from_hms_nano_opt(hour, minute, second, nano).map(DmValue::Time)
                }
                8 | 10 => {
                    let year = (i32::from(u16::from_le_bytes([data[0], data[1]])) & 0x7FFF).into();
                    let month = (((data[1] >> 7) & 0x1) as u32) + (((data[2] & 0x07) as u32) << 1);
                    let day = (((data[2] & 0xF8) >> 3) & 0x1F) as u32;
                    let hour = (data[3] & 0x1F) as u32;
                    let minute = (((data[3] >> 5) & 0x07) + ((data[4] & 0x07) << 3)) as u32;
                    let second = (((data[4] >> 3) & 0x1f) + ((data[5] & 0x01) << 5)) as u32;
                    let nano = ((((data[5] >> 1) & 0x7f) as u32)
                        + (((data[6] & 0x00ff) as u32) << 7)
                        + (((data[7] & 0x1F) as u32) << 15))
                        * 1000;
                    chrono::NaiveDate::from_ymd_opt(year, month, day)
                        .and_then(|d| d.and_hms_nano_opt(hour, minute, second, nano))
                        .map(DmValue::Timestamp)
                }
                9 | 11 => {
                    let year = (i32::from(u16::from_le_bytes([data[0], data[1]])) & 0x7FFF).into();
                    let month = (((data[1] >> 7) & 0x1) as u32) + (((data[2] & 0x07) as u32) << 1);
                    let day = (((data[2] & 0xF8) >> 3) & 0x1F) as u32;
                    let hour = (data[3] & 0x1F) as u32;
                    let minute = (((data[3] >> 5) & 0x07) + ((data[4] & 0x07) << 3)) as u32;
                    let second = (((data[4] >> 3) & 0x1f) + ((data[5] & 0x01) << 5)) as u32;
                    let nano = (((data[5] >> 1) & 0x7f) as u32)
                        + (((data[6] & 0x00ff) as u32) << 7)
                        + (((data[7] & 0x00ff) as u32) << 15)
                        + (((data[8] & 0x7F) as u32) << 23);
                    chrono::NaiveDate::from_ymd_opt(year, month, day)
                        .and_then(|d| d.and_hms_nano_opt(hour, minute, second, nano))
                        .map(DmValue::Timestamp)
                }
                _ => None,
            };
            match packed {
                Some(v) => Some(v),
                None => Some(DmValue::Text(String::from_utf8_lossy(data).to_string())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wire type codes — the authoritative DM table (go-dm zzn.go:64-146),
    /// verified against DM 8.1.2.128.
    #[test]
    fn test_dmvtype_from_type_code() {
        assert_eq!(DmValueType::from_type_code(0), Some(DmValueType::CHAR));
        assert_eq!(DmValueType::from_type_code(2), Some(DmValueType::VARCHAR));
        assert_eq!(DmValueType::from_type_code(7), Some(DmValueType::INT));
        assert_eq!(DmValueType::from_type_code(12), Some(DmValueType::BLOB));
        assert_eq!(DmValueType::from_type_code(19), Some(DmValueType::CLOB));
        assert_eq!(DmValueType::from_type_code(4), None);
        assert_eq!(DmValueType::from_type_code(99), None);
    }

    #[test]
    fn test_dmvtype_type_code() {
        assert_eq!(DmValueType::INT.type_code(), 7);
        assert_eq!(DmValueType::BIGINT.type_code(), 8);
        assert_eq!(DmValueType::VARCHAR.type_code(), 2);
        assert_eq!(DmValueType::BIT.type_code(), 3);
        assert_eq!(DmValueType::BLOB.type_code(), 12);
        assert_eq!(DmValueType::CLOB.type_code(), 19);
    }

    #[test]
    fn test_dmvtype_type_name() {
        assert_eq!(DmValueType::INT.type_name(), "INT");
        assert_eq!(DmValueType::VARCHAR.type_name(), "VARCHAR");
        assert_eq!(DmValueType::TIMESTAMP.type_name(), "TIMESTAMP");
    }

    #[test]
    fn test_encode_decode_int() {
        let val = DmValue::Int(42);
        let encoded = encode_value(DmValueType::INT, &val);
        assert_eq!(encoded, vec![42, 0, 0, 0]);
        let decoded = decode_value(DmValueType::INT, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_bigint() {
        let val = DmValue::BigInt(1000);
        let encoded = encode_value(DmValueType::BIGINT, &val);
        assert_eq!(encoded, vec![0xE8, 0x03, 0, 0, 0, 0, 0, 0]);
        let decoded = decode_value(DmValueType::BIGINT, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_text() {
        let val = DmValue::Text("hello".to_string());
        let encoded = encode_value(DmValueType::VARCHAR, &val);
        assert_eq!(encoded, b"hello");
        let decoded = decode_value(DmValueType::VARCHAR, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_bool() {
        let val = DmValue::Boolean(true);
        let encoded = encode_value(DmValueType::BIT, &val);
        assert_eq!(encoded, vec![1]);
        let decoded = decode_value(DmValueType::BIT, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_decode_empty() {
        let result = decode_value(DmValueType::INT, &[], None);
        assert_eq!(result, Some(DmValue::Null));
    }

    #[test]
    fn test_encode_decode_bytea() {
        let val = DmValue::Bytea(vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let encoded = encode_value(DmValueType::BLOB, &val);
        assert_eq!(encoded, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let decoded = decode_value(DmValueType::BLOB, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_new_type_codes() {
        assert_eq!(DmValueType::INTERVAL_YM.type_code(), 20);
        assert_eq!(DmValueType::INTERVAL_DT.type_code(), 21);
        assert_eq!(DmValueType::TIME_TZ.type_code(), 22);
        assert_eq!(DmValueType::DATETIME_TZ.type_code(), 23);
        assert_eq!(DmValueType::DATETIME2.type_code(), 26);
        assert_eq!(DmValueType::DATETIME2_TZ.type_code(), 27);
        assert_eq!(DmValueType::NUMERIC.type_code(), 9);
        assert_eq!(DmValueType::BOOLEAN.type_code(), 13);
        assert_eq!(DmValueType::RAW.type_code(), 18);
    }

    #[test]
    fn test_new_from_type_code() {
        assert_eq!(DmValueType::from_type_code(20), Some(DmValueType::INTERVAL_YM));
        assert_eq!(DmValueType::from_type_code(21), Some(DmValueType::INTERVAL_DT));
        assert_eq!(DmValueType::from_type_code(22), Some(DmValueType::TIME_TZ));
        assert_eq!(DmValueType::from_type_code(23), Some(DmValueType::DATETIME_TZ));
        assert_eq!(DmValueType::from_type_code(24), Some(DmValueType::INT));
        assert_eq!(DmValueType::from_type_code(25), Some(DmValueType::BIGINT));
        assert_eq!(DmValueType::from_type_code(26), Some(DmValueType::DATETIME2));
        assert_eq!(DmValueType::from_type_code(27), Some(DmValueType::DATETIME2_TZ));
        assert_eq!(DmValueType::from_type_code(13), Some(DmValueType::BOOLEAN));
        assert_eq!(DmValueType::from_type_code(18), Some(DmValueType::VARBINARY));
    }

    #[test]
    fn test_new_type_names() {
        assert_eq!(DmValueType::NUMERIC.type_name(), "NUMERIC");
        assert_eq!(DmValueType::BOOLEAN.type_name(), "BOOLEAN");
        assert_eq!(DmValueType::DATETIME.type_name(), "DATETIME");
        assert_eq!(DmValueType::VARCHAR2.type_name(), "VARCHAR2");
        assert_eq!(DmValueType::DATETIME2.type_name(), "DATETIME2");
        assert_eq!(DmValueType::TIME_TZ.type_name(), "TIME_TZ");
        assert_eq!(DmValueType::DATETIME_TZ.type_name(), "DATETIME_TZ");
        assert_eq!(DmValueType::INTERVAL_YM.type_name(), "INTERVAL_YM");
        assert_eq!(DmValueType::INTERVAL_DT.type_name(), "INTERVAL_DT");
        assert_eq!(DmValueType::RAW.type_name(), "RAW");
        assert_eq!(DmValueType::DATETIME2_TZ.type_name(), "DATETIME2_TZ");
        assert_eq!(DmValueType::REAL.type_name(), "REAL");
    }

    #[test]
    fn test_encode_decode_boolean() {
        let val = DmValue::Boolean(false);
        let encoded = encode_value(DmValueType::BOOLEAN, &val);
        assert_eq!(encoded, vec![0]);
        let decoded = decode_value(DmValueType::BOOLEAN, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_raw() {
        let val = DmValue::Bytea(vec![0xAA, 0xBB]);
        let encoded = encode_value(DmValueType::RAW, &val);
        assert_eq!(encoded, vec![0xAA, 0xBB]);
        let decoded = decode_value(DmValueType::RAW, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_real() {
        let val = DmValue::Float(3.14f32);
        let encoded = encode_value(DmValueType::REAL, &val);
        assert_eq!(encoded, 3.14f32.to_le_bytes().to_vec());
        let decoded = decode_value(DmValueType::REAL, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_numeric() {
        use rust_decimal::Decimal;
        let val = DmValue::Decimal(Decimal::from(42));
        let encoded = encode_value(DmValueType::NUMERIC, &val);
        assert_eq!(encoded, b"42");
        let decoded = decode_value(DmValueType::NUMERIC, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_varchar2() {
        let val = DmValue::Text("test".to_string());
        let encoded = encode_value(DmValueType::VARCHAR2, &val);
        assert_eq!(encoded, b"test");
        let decoded = decode_value(DmValueType::VARCHAR2, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }

    #[test]
    fn test_encode_decode_datetime() {
        let val = DmValue::Text("2024-01-01 12:00:00".to_string());
        let encoded = encode_value(DmValueType::DATETIME, &val);
        assert_eq!(encoded, b"2024-01-01 12:00:00");
        let decoded = decode_value(DmValueType::DATETIME, &encoded, None).unwrap();
        assert_eq!(decoded, val);
    }
}
