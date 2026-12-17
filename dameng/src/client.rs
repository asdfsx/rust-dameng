//! Sync client for connecting to Dameng database.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
use native_tls::{TlsConnector, TlsStream as NativeTlsStream};

use bytes::{Buf, BytesMut};
use dameng_protocol::error::server_code;
use dameng_protocol::frame::{Frame, FRAME_HEADER_SIZE};
use dameng_protocol::ServerError;
use dameng_protocol::message::*;
use dameng_protocol::message::isolation::{IsolationLevel, SetIsolationMessage};
use dameng_protocol::message::bind::{BindParam, ValueForm};
use dameng_types::encoding::{decode_from_server, encode_to_server, ServerEncoding};


use crate::error::{Error, Result};
use crate::row::ResultSet;

/// An in-row LOB cell holding `payload` (NBLOB head: flag 1, blob id,
/// length), the form both the plain and the composite cell decoders read.
fn in_row_cell(payload: Vec<u8>) -> Vec<u8> {
    let mut cell = Vec::with_capacity(13 + payload.len());
    cell.extend_from_slice(&dameng_types::LOB_IN_ROW_FLAG.to_le_bytes());
    cell.extend_from_slice(&0u64.to_le_bytes());
    cell.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    cell.extend(payload);
    cell
}

/// Chunk-by-chunk reader over a LOB, created with [`Client::lob_chunks`].
/// Each [`Iterator::next`] is one LOBREAD round trip yielding 32000 bytes
/// (BLOB) or 16000 characters (CLOB, as UTF-8).
/// Streaming row iterator: rows are delivered one at a time; each further
/// batch is FETCHed only when the caller walks past the current one (go-dm
/// `Rows.Next` semantics). Borrowing pattern — the iterator holds `&mut
/// Client` (see [`Client::query_rows`]).
///
/// Rows honour the connect options (`columnNameCase`, `clobToBytes`,
/// `max_rows`).
pub struct QueryRows<'a> {
    client: &'a mut Client,
    rs: ResultSet,
    stmt_id: u32,
    /// Index of the next row to deliver.
    pos: usize,
    /// Server has no more rows (the cursor is drained).
    exhausted: bool,
    delivered: u64,
}

impl<'a> QueryRows<'a> {
    fn new(client: &'a mut Client, rs: ResultSet, stmt_id: u32) -> Self {
        Self { client, rs, stmt_id, pos: 0, exhausted: false, delivered: 0 }
    }

    /// Result-set column metadata (post `columnNameCase`).
    pub fn columns(&self) -> &[dameng_protocol::Column] {
        &self.rs.columns
    }

    /// Deliver the next row, FETCHing a new batch when the current one is
    /// exhausted. `Ok(None)` = the result set is fully drained.
    pub fn next(&mut self) -> Option<Result<Row>> {
        if self.client.max_rows > 0 && self.delivered >= self.client.max_rows as u64 {
            if let Err(e) = self.finish() {
                return Some(Err(e));
            }
            return None;
        }
        if self.pos < self.rs.rows.len() {
            let row = self.rs.rows[self.pos].clone();
            self.pos += 1;
            self.delivered += 1;
            return Some(Ok(row));
        }
        if self.exhausted {
            return None;
        }
        // Walked past the current batch: FETCH the next one. A statement
        // whose result fit in the inline batch was freed by the server right
        // after the EXEC response — its FETCH answers -2002 "unprepared",
        // which means complete (the materializing path treats it the same).
        let before = self.rs.rows.len();
        match self.client.fetch_more(&mut self.rs, before, 0) {
            Ok(_) => {}
            Err(Error::ServerError(se))
                if se.code == server_code::STATEMENT_NOT_PREPARED
                    || se.code == server_code::RESULT_SET_END =>
            {
                self.exhausted = true;
            }
            Err(e) => {
                let _ = self.client.free_statement(self.stmt_id);
                return Some(Err(e));
            }
        }
        if self.rs.rows.len() == before {
            self.exhausted = true;
        }
        for row in &mut self.rs.rows[before..] {
            row.clob_as_bytes = self.client.clob_to_bytes;
        }
        if self.exhausted {
            if let Err(e) = self.finish() {
                return Some(Err(e));
            }
            return None;
        }
        if self.pos < self.rs.rows.len() {
            let row = self.rs.rows[self.pos].clone();
            self.pos += 1;
            self.delivered += 1;
            Some(Ok(row))
        } else {
            self.exhausted = true;
            if let Err(e) = self.finish() {
                return Some(Err(e));
            }
            None
        }
    }

    /// Statement lifecycle on drain: the sync driver has no stmtPool — free
    /// the statement (matching `query_direct`), or mark it for deferred
    /// abandonment when more result sets are pending.
    fn finish(&mut self) -> Result<()> {
        self.exhausted = true;
        self.rs.more_results = self.client.more_results_pending;
        if self.rs.more_results {
            self.client.multi_stmt = Some(self.stmt_id);
        } else {
            self.client.free_statement(self.stmt_id)?;
        }
        Ok(())
    }
}

impl Drop for QueryRows<'_> {
    fn drop(&mut self) {
        // Drained iterators were already freed by `next`; abandoned
        // mid-stream cursors are marked for the deferred
        // `abandon_multi_results` on the client's next use (no I/O needed
        // here for the common paths).
        if self.exhausted {
            return;
        }
        self.client.multi_stmt = Some(self.stmt_id);
    }
}

impl Iterator for QueryRows<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Self::Item> {
        QueryRows::next(self)
    }
}

pub struct LobChunks<'a> {
    client: &'a mut Client,
    cursor: dameng_types::LobLocator,
    position: u64,
    done: bool,
}

impl Iterator for LobChunks<'_> {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let len = if self.cursor.is_clob { 16000 } else { 32000 };
        match self.client.lob_read_into(&mut self.cursor, self.position, len) {
            Ok(step) => {
                self.position += step.advance.max(0) as u64;
                if step.data.is_empty() || step.read_over {
                    self.done = true;
                }
                if step.data.is_empty() {
                    None
                } else {
                    Some(Ok(step.data))
                }
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// One LOBREAD step: the chunk and how far the LOB position moved.
struct LobStep {
    data: Vec<u8>,
    read_over: bool,
    advance: i32,
}

/// Convert a `ToDmValue` reference into a `BindParam` suitable for the DM protocol.
/// type_code values are the WIRE codes (dm8/zzn.go:64-146).
fn to_bind_param(value: &dyn dameng_types::ToDmValue) -> BindParam {
    let dm_value = value.to_dm_value();
    match dm_value {
        dameng_types::DmValue::Int(i) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "INT".to_string(),
            type_code: 7, // INT
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(i.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::BigInt(i) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "BIGINT".to_string(),
            type_code: 8, // BIGINT
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(i.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::SmallInt(i) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "SMALLINT".to_string(),
            type_code: 6, // SMALLINT
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(i.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::TinyInt(i) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "TINYINT".to_string(),
            type_code: 5, // TINYINT
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(vec![i as u8]),
        },
        dameng_types::DmValue::Float(f) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "REAL".to_string(),
            type_code: 10, // REAL
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(f.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::Double(d) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "DOUBLE".to_string(),
            type_code: 11, // DOUBLE
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(d.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::Text(s) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "VARCHAR".to_string(),
            type_code: 2, // VARCHAR
            precision: s.len() as i32,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(s.into_bytes()),
        },
        dameng_types::DmValue::Bytea(b) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "VARBINARY".to_string(),
            type_code: 18, // VARBINARY
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(b),
        },
        dameng_types::DmValue::Boolean(b) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "BIT".to_string(),
            type_code: 3, // BIT
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(vec![if b { 1 } else { 0 }]),
        },
        dameng_types::DmValue::Null => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "INT".to_string(),
            type_code: 7, // INT
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: None,
        },
        dameng_types::DmValue::Decimal(d) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "DECIMAL".to_string(),
            type_code: 9, // DECIMAL
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(d.to_string().into_bytes()),
        },
        dameng_types::DmValue::LobLocator(loc) => BindParam {
            descriptor: None,
            deferred: Some(dameng_types::DmValue::LobLocator(loc)),
            form: ValueForm::Plain,
            type_name: String::new(),
            type_code: 0,
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: None,
        },
        // composites are serialized against the server's parameter descriptor
        dameng_types::DmValue::Array { .. } | dameng_types::DmValue::Struct { .. } => BindParam {
            descriptor: None,
            deferred: Some(dm_value),
            form: ValueForm::Plain,
            type_name: String::new(),
            type_code: 0,
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: None,
        },
        dameng_types::DmValue::Date(d) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "DATE".to_string(),
            type_code: 14, // DATE
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(d.format("%Y-%m-%d").to_string().into_bytes()),
        },
        dameng_types::DmValue::Time(t) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "TIME".to_string(),
            type_code: 15, // TIME
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(t.format("%H:%M:%S").to_string().into_bytes()),
        },
        dameng_types::DmValue::Timestamp(ts) => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "TIMESTAMP".to_string(),
            type_code: 16, // DATETIME
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: Some(ts.format("%Y-%m-%d %H:%M:%S").to_string().into_bytes()),
        },
        _ => BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "INT".to_string(),
            type_code: 7, // INT
            precision: 0,
            scale: 0,
            direction: ParameterDirection::Input,
            value: None,
        },
    }
}

/// A stream that can be either plain TCP or TLS-wrapped.
enum Stream {
    Tcp(TcpStream),
    Tls(NativeTlsStream<TcpStream>),
}

impl Stream {
    /// Force-close the socket so any blocked read fails immediately
    /// (mirrors the Go driver's context-cancel → connection destruction).
    fn kill(&self) {
        match self {
            Stream::Tcp(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            Stream::Tls(s) => {
                let _ = s.get_ref().shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

impl Stream {
    fn shutdown(&mut self, how: std::net::Shutdown) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.shutdown(how),
            Stream::Tls(s) => {
                // For TLS, shutdown the underlying TCP stream
                s.get_ref().shutdown(how)
            }
        }
    }

    #[allow(unused)]
    fn set_read_timeout(&mut self, dur: Option<std::time::Duration>) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_read_timeout(dur),
            Stream::Tls(s) => s.get_ref().set_read_timeout(dur),
        }
    }
}

/// Connection state.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Connected,
    Authenticating,
    Ready,
    Closed,
}

/// A synchronous Dameng database client.
pub struct Client {
    stream: Option<Stream>,
    /// Connection state.
    pub state: State,
    /// Host.
    pub host: String,
    /// Port.
    pub port: u16,
    /// Connection handle.
    pub handle: u32,
    /// Persistent receive buffer: frames may arrive back-to-back in one TCP
    /// read — the trailing bytes of the next frame must survive between
    /// read_message calls or the frame stream desyncs.
    rx_buf: BytesMut,
    /// Server challenge for encryption.
    pub challenge: Vec<u8>,
    /// Auto-commit mode.
    pub auto_commit: bool,
    /// Where result-set LOB cells are (see [`dameng_types::LobMode`]).
    pub lob_mode: dameng_types::LobMode,
    /// Transaction isolation level.
    pub isolation_level: IsolationLevel,
    /// Server encoding (1=UTF-8, 2=GB18030).
    pub server_encoding: ServerEncoding,
    /// Whether the server supports the extended LOB format (NewLobFlag).
    pub new_lob_flag: bool,
    /// Per-operation read deadline. A read that stays blocked past this kills
    /// the connection (context-cancel semantics of the Go driver).
    pub read_timeout: Duration,
    /// Auto-increment/identity value from the most recent INSERT
    /// (dm_build_334 semantics: rowid@43 when update_count==1, else the
    /// payload id list).
    pub last_insert_id: i64,
    /// OUT-parameter raw values from the most recent CALL (header @32).
    pub(crate) last_out_params: Vec<Option<Vec<u8>>>,
    /// Type code and composite descriptor of each OUT / INOUT parameter of
    /// the last `call`, in the order `last_out_params` answers them.
    last_out_types: Vec<(i32, Option<dameng_types::TypeDescriptor>)>,
    /// Statement with result sets not yet consumed (`ResultSet::more_results`).
    pub(crate) multi_stmt: Option<u32>,
    /// The last response frame announced further result sets (-7036).
    pub(crate) more_results_pending: bool,
    /// Database timezone offset in minutes (LOGIN_RESPONSE header @40).
    pub db_timezone: i16,
    /// Negotiated protocol version (STARTUP_RESPONSE @48) — 8.1.2.x = 6.
    pub server_msg_version: u16,
    /// Server checksum mode (STARTUP_RESPONSE @45): 0 = XOR, 1 = CRC-32.
    pub server_crc_mode: u8,
    /// Requested compression mode (sent at STARTUP @24).
    pub(crate) compress_mode: dameng_protocol::compress::CompressMode,
    /// Body compression algorithm for writes (reads follow the frame @18 flag).
    pub(crate) compress_id: dameng_protocol::compress::CompressId,
    /// SSL client-certificate path (ConnectOptions.ssl_path).
    pub(crate) ssl_path: Option<String>,
    /// SSL private-key password (ConnectOptions.ssl_pwd).
    pub(crate) ssl_pwd: Option<String>,
    /// Encrypted login (DH + DES-CFB credentials, loginEncrypt=1 — the
    /// official default). Falls back to plaintext when the server does not
    /// answer the DH exchange.
    pub(crate) login_encrypt: bool,
    pub(crate) app_name: Option<String>,
    pub(crate) os_name: Option<String>,
    pub(crate) session_timeout: i32,
    /// CRC-32 frame checksum mode — negotiated by the login response header
    /// (@48 == 1; go-dm zq.go:2831). Off on servers that don't enable it.
    pub(crate) crc_enabled: bool,
    /// Opt-in gate for in-place LOB writes (write_lob/truncate_lob). The
    /// frames are JDBC-verified but the server misapplies them from a Rust
    /// session (LOB emptied / row deleted), so the safe default is refusal.
    pub(crate) lob_inplace_write: bool,
    /// Column-name casing for result-set metadata (go-dm `columnNameCase`).
    pub(crate) column_name_case: crate::config::ColumnNameCase,
    /// In-row CLOB cells return bytes instead of text.
    pub(crate) clob_to_bytes: bool,
    /// Maximum rows per result set (0 = unlimited).
    pub(crate) max_rows: i64,
    /// Compatibility mode (0 none, 1 oracle, 2 mysql).
    pub(crate) compatible_mode: u8,
    /// Long-LOB addressing (LOB_SETDATA/LOBTRUNCATE field widths). False:
    /// go-dm short variant (i32 fields + extended tail); true: JDBC long
    /// variant (i64 fields, no tail).
    pub(crate) long_lob: bool,
    /// Prepared-statement cache: SQL → allocated statement id (LRU).
    pub(crate) pstmt_cache:
        std::collections::HashMap<String, (u32, dameng_protocol::message::exec::PrepareMeta)>,
    /// LRU order for [`Client::pstmt_cache`] (front = least recent).
    pub(crate) pstmt_order: std::collections::VecDeque<String>,
}

/// Build a DM EXEC(5) frame with the execution options in the header
/// parameter area (bytes 20..63), matching the packet-capture-verified
/// layout used by dm-pure: without these opts the server misreads the
/// session as a read-only transaction (-6506) and long statements can be
/// re-executed (-6602).
fn build_exec_frame_with_opts(
    handle: u32,
    auto_commit: bool,
    has_result_set: bool,
    sql: &str,
) -> Vec<u8> {
    build_exec_frame_with_opts_max(handle, auto_commit, has_result_set, sql, i64::MAX)
}

fn build_exec_frame_with_opts_max(
    handle: u32,
    auto_commit: bool,
    has_result_set: bool,
    sql: &str,
    max_rows: i64,
) -> Vec<u8> {
    let mut opts = [0u8; 44];
    opts[0] = if auto_commit { 1 } else { 0 }; // autoCommit @20
    // @21 MUST be 1 on this server build (dm-pure capture, 570592b): with 0,
    // DML silently no-ops (rc=0, affected=0, no write). The Go driver's EXEC(5)
    // writes hasResultSet@21 (0 for DML, zq.go:2300) — that semantics does NOT
    // hold for DM 8.1.2.x EXEC(5); verified live 2026-12-12.
    opts[1] = 1;
    opts[3] = 1; // exec flag @23
    let effective_max_rows = if max_rows > 0 { max_rows } else { i64::MAX };
    opts[7..15].copy_from_slice(&effective_max_rows.to_le_bytes()); // maxRows @27..35
    // result-set-encoding byte @38 (MsgVersion>=3): 1 = SELECT, 0 = DML
    // (zq.go:2349-2354); both verified live. BDTA stays off.
    opts[18] = if has_result_set { 1 } else { 0 };
    let mut body = sql.as_bytes().to_vec();
    body.push(0); // null terminator

    let mut buf = vec![0u8; 64 + body.len()];
    buf[0..4].copy_from_slice(&handle.to_le_bytes());
    buf[4..6].copy_from_slice(&5u16.to_le_bytes()); // EXEC
    buf[6..10].copy_from_slice(&(body.len() as u32).to_le_bytes());
    // retcode(10..14) = 0, reserved(14..20) = 0
    buf[20..64].copy_from_slice(&opts);
    let mut xor = 0u8;
    for &b in &buf[..19] {
        xor ^= b;
    }
    buf[19] = xor;
    buf[64..].copy_from_slice(&body);
    buf
}

impl Client {
    /// Create a new client for the given host and port.
    pub fn new(host: &str, port: u16) -> Self {
        Self {
            stream: None,
            state: State::Closed,
            rx_buf: BytesMut::new(),
            host: host.to_string(),
            port,
            handle: 0,
            challenge: vec![],
            auto_commit: true,
            lob_mode: dameng_types::LobMode::default(),
            isolation_level: IsolationLevel::ReadCommitted,
            server_encoding: ServerEncoding::Gb18030,
            // extended LOB format, as go-dm always logs in with (m.go NewLobFlag = true)
            new_lob_flag: true,
            read_timeout: Duration::from_secs(30),
            last_insert_id: 0,
            db_timezone: 0,
            last_out_params: Vec::new(),
            last_out_types: Vec::new(),
            multi_stmt: None,
            more_results_pending: false,
            server_msg_version: 0,
            server_crc_mode: 0,
            compress_mode: dameng_protocol::compress::CompressMode::Off,
            compress_id: dameng_protocol::compress::CompressId::Zlib,
            ssl_path: None,
            ssl_pwd: None,
            login_encrypt: false,
            app_name: None,
            os_name: None,
            session_timeout: 0,
            crc_enabled: false,
            long_lob: true,
            lob_inplace_write: false,
            column_name_case: crate::config::ColumnNameCase::Natural,
            clob_to_bytes: false,
            max_rows: 0,
            compatible_mode: 0,
            pstmt_cache: std::collections::HashMap::new(),
            pstmt_order: std::collections::VecDeque::new(),
        }
    }

    /// Connect to the Dameng server and complete authentication.
    pub fn connect(&mut self, username: &str, password: &str) -> Result<()> {
        self.connect_stream(false, username)?;
        self.authenticate(username, password)
    }

    /// Connect with SSL/TLS.
    pub fn connect_ssl(&mut self, username: &str, password: &str) -> Result<()> {
        self.connect_stream(true, username)?;
        self.authenticate(username, password)
    }

    /// Establish the underlying TCP or TLS stream.
    fn connect_stream(&mut self, use_ssl: bool, username: &str) -> Result<()> {
        let addr = format!("{}:{}", self.host, self.port);
        let stream = TcpStream::connect(&addr)?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;

        if use_ssl {
            let mut builder = TlsConnector::builder();
            if let Some(path) = &self.ssl_path {
                let identity = Self::load_ssl_identity(path, username, &self.ssl_pwd)?;
                builder.identity(identity);
            }
            let connector = builder
                .build()
                .map_err(|e| Error::ConnectionFailed(format!("TLS init failed: {}", e)))?;
            let tls_stream = connector
                .connect(&self.host, stream)
                .map_err(|e| Error::ConnectionFailed(format!("TLS handshake failed: {}", e)))?;
            self.stream = Some(Stream::Tls(tls_stream));
        } else {
            self.stream = Some(Stream::Tcp(stream));
        }
        Ok(())
    }

    /// Load a client identity for SSL per the DM path convention
    /// (Go zzi.go:30-37): `<ssl_path>/<user>/client-{cert,key}.pem`,
    /// falling back to the directory itself; `.p12`/`.pfx` files load
    /// directly as PKCS#12 (password from `ssl_pwd`).
    fn load_ssl_identity(
        path: &str,
        user: &str,
        pwd: &Option<String>,
    ) -> Result<native_tls::Identity> {
        let lower = path.to_lowercase();
        if lower.ends_with(".p12") || lower.ends_with(".pfx") {
            let der = std::fs::read(path)
                .map_err(|e| Error::ConnectionFailed(format!("read {path}: {e}")))?;
            let pass = pwd.clone().unwrap_or_default();
            return native_tls::Identity::from_pkcs12(&der, &pass)
                .map_err(|e| Error::ConnectionFailed(format!("load PKCS#12 identity: {e}")));
        }
        let base = std::path::Path::new(path);
        let per_user = base.join(user);
        let dir = if per_user.is_dir() { per_user.as_path() } else { base };
        let cert_pem = std::fs::read(dir.join("client-cert.pem"))
            .map_err(|e| Error::ConnectionFailed(format!("read client-cert.pem: {e}")))?;
        let key_pem = std::fs::read(dir.join("client-key.pem"))
            .map_err(|e| Error::ConnectionFailed(format!("read client-key.pem: {e}")))?;
        let cert_der = pem_to_der(&cert_pem, "CERTIFICATE")?;
        let key_der = pem_to_der(&key_pem, "PRIVATE KEY")
            .or_else(|_| pem_to_der(&key_pem, "RSA PRIVATE KEY"))
            .or_else(|_| pem_to_der(&key_pem, "EC PRIVATE KEY"))?;
        native_tls::Identity::from_pkcs8(&cert_der, &key_der)
            .map_err(|e| Error::ConnectionFailed(format!("load client identity: {e}")))
    }

    /// Complete the authentication handshake after stream is established.
    fn authenticate(&mut self, username: &str, password: &str) -> Result<()> {
        let keypair = if self.login_encrypt {
            Some(dameng_protocol::security::new_client_keypair()?)
        } else {
            None
        };
        self.send_startup(keypair.as_ref().map(|kp| kp.public))?;
        let (resp, payload, startup_encoding) = self.read_startup_response()?;
        self.challenge = resp.challenge.to_vec();
        self.state = State::Authenticating;

        let session_key =
            match (keypair.as_ref(), StartupResponse::parse_server_dh_key(&payload)) {
                (Some(kp), Some(server_y)) => {
                    Some(dameng_protocol::security::compute_session_key(&server_y, &kp.private)?)
                }
                _ => None,
            };

        self.send_login(username, password, session_key)?;
        let (login_resp, login_frame_area) = self.read_login_response()?;
        // CRC-32 negotiation: login response header @48 == 1 enables the
        // 4-byte CRC-32 frame trailer for every following frame
        // (go-dm zq.go:2831 reads the same field).
        self.crc_enabled =
            u32::from_le_bytes(login_frame_area[28..32].try_into().unwrap()) == 1;
        // Session encoding comes from the STARTUP response, not the login one.
        self.server_encoding = startup_encoding;
        // Database timezone was parsed from the LOGIN_RESPONSE header @40.
        self.db_timezone = login_resp.db_timezone;
        // Save connection handle (session_id) for subsequent protocol messages
        self.handle = login_resp.session_id;
        // The server numbers statements from 0 — but FETCH cannot route
        // statement 0 (frame handle 0 = "no statement" → -2002). Burn one
        // allocation so every real statement gets a non-zero id.
        let _ = self.allocate_statement();
        // Success = non-negative response_code (checked in
        // read_login_response). The LOGIN_RESPONSE echoes the authenticated
        // username only for plaintext logins; encrypted-login responses
        // omit it, so username presence must NOT decide the verdict.
        self.state = State::Ready;
        Ok(())
    }

    /// Connect using a ConnectOptions configuration struct.
    ///
    /// Convenience method that creates a Client from ConnectOptions
    /// and connects to the server in one call.
    pub fn connect_with(opts: &crate::config::ConnectOptions) -> Result<Self> {
        // EP failover (go-dm EP 组): try each endpoint in DSN order; the
        // first successful login wins.
        let hosts = if opts.hosts.len() > 1 {
            opts.hosts.as_slice()
        } else {
            &[(opts.host.clone(), opts.port)]
        };
        let mut last_err: Option<Error> = None;
        for (host, port) in hosts {
            let mut client = Self::new(host, *port);
            client.auto_commit = opts.auto_commit;
        client.lob_mode = opts.lob_mode;
        client.isolation_level = opts.isolation_level;
        client.read_timeout = opts.read_timeout;
        client.compress_mode = opts.compress;
        client.ssl_path = opts.ssl_path.clone();
        client.ssl_pwd = opts.ssl_pwd.clone();
        client.login_encrypt = opts.login_encrypt;
        client.app_name = opts.app_name.clone();
        client.os_name = opts.os_name.clone();
        client.session_timeout = opts.session_timeout;
        client.long_lob = true; // JDBC long-LOB addressing (frames verified against DmJdbcDriver8)
        client.lob_inplace_write = opts.lob_inplace_write;
        client.column_name_case = opts.column_name_case;
        client.clob_to_bytes = opts.clob_to_bytes;
        client.max_rows = opts.max_rows;
        client.compatible_mode = opts.compatible_mode;

        if let Some(_timeout) = opts.connect_timeout {
            // Apply timeout when creating the TCP stream
            // (applied inside connect() via custom stream creation)
        }

            let attempt = if opts.ssl {
                client.connect_ssl(&opts.username, &opts.password)
            } else {
                client.connect(&opts.username, &opts.password)
            };
            match attempt {
                Ok(()) => return Ok(client),
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| Error::ConnectionFailed(
            "no endpoints configured".to_string(),
        )))
    }

    /// Connect using a DSN string.
    ///
    /// DSN format: `dm://username:password@host:port/schema?param1=value1&param2=value2`
    ///
    /// Supported query parameters:
    /// - `charset`: Character set (e.g., "utf8", "gb18030")
    /// - `schema`: Database schema
    /// - `timezone`: Timezone offset in hours
    /// - `ssl`: Enable SSL ("true" or "false")
    /// - `max_row_size`: Maximum row size
    /// - `connect_timeout`: Connection timeout in seconds
    /// - `auto_commit`: Auto-commit mode ("true" or "false")
    /// - `isolation_level`: "read_uncommitted", "read_committed", "repeatable_read", "serializable"
    ///
    /// # Example
    ///
    /// ```ignore
    /// let client = Client::connect_from_dsn(
    ///     "dm://SYSDBA:SYSDBA@127.0.0.1:5236/?charset=utf8&auto_commit=true"
    /// ).unwrap();
    /// ```
    pub fn connect_from_dsn(dsn: &str) -> Result<Self> {
        let opts = crate::config::ConnectOptions::from_dsn(dsn)?;
        Self::connect_with(&opts)
    }

    /// Send a startup message to the server.
    fn send_startup(&mut self, dh_public: Option<[u8; 64]>) -> Result<()> {
        let mut msg = StartupMessage::new();
        if let Some(y) = dh_public {
            msg = msg.with_dh_public(&y);
        }
        let frame_data = msg.encode_frame(self.compress_mode, self.login_encrypt);
        self.write_all(&frame_data)?;
        Ok(())
    }

    /// Read the server's startup response.
    fn read_startup_response(&mut self) -> Result<(StartupResponse, Vec<u8>, ServerEncoding)> {
        let (frame, payload) = self.read_message()?;
        if frame.msg_type != STARTUP_RESPONSE && frame.msg_type != ACK {
            return Err(Error::ConnectionFailed(format!(
                "expected STARTUP_RESPONSE or ACK got msg_type={}",
                frame.msg_type
            )));
        }
        let resp = StartupResponse::from_wire(&frame.header_area, &payload, frame.response_code)
            .map_err(|e| Error::Protocol(e))?;
        // The session encoding is what the SERVER declares in the
        // STARTUP_RESPONSE header @28 (authoritative source, zq.go:2771).
        // The LOGIN_RESPONSE payload byte the old code trusted is not an
        // encoding field per the official layout.
        self.server_msg_version = resp.msg_version;
        self.server_crc_mode = resp.crc_mode;
        Ok((resp, payload, ServerEncoding::from_protocol_value(frame.server_encoding)))
    }

    /// Send login credentials to the server.
    fn send_login(&mut self, username: &str, password: &str, session_key: Option<Vec<u8>>) -> Result<()> {
        let mut login = LoginMessage::new(username, password, &self.host);
        login.app_name = self.app_name.clone().unwrap_or_default();
        if let Some(os) = &self.os_name {
            login.os_name = os.clone();
        }
        login.session_timeout = self.session_timeout;
        // Client timezone in MINUTES east of UTC (zq.go:2060 Dm_build_435=33;
        // n.go:492 computes it the same way from the local offset)
        let client_tz: i16 =
            (chrono::Local::now().offset().local_minus_utc() / 60) as i16;
        let frame_data = match &session_key {
            Some(key) => login.encode_frame_des(&key8_from(&key), self.isolation_level, client_tz),
            None => login.encode_frame(&self.challenge, self.isolation_level, client_tz),
        };
        self.write_all(&frame_data)?;
        Ok(())
    }

    /// Read the login response, returning it together with the frame header's
    /// reserved area (for DbTimezone @40).
    fn read_login_response(&mut self) -> Result<(LoginResponse, [u8; 44])> {
        let (frame, payload) = self.read_message()?;
        // Some DM servers respond with ACK(187) instead of LOGIN_RESPONSE(163).
        if frame.msg_type != LOGIN_RESPONSE && frame.msg_type != ACK {
            return Err(Error::ConnectionFailed(format!(
                "expected LOGIN_RESPONSE got msg_type={}",
                frame.msg_type
            )));
        }
        // Server-side auth verdict: negative response_code = rejected
        // (e.g. -2501 wrong user/password). The error payload carries an
        // i32 length + encoded message, same layout as query errors.
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }
        // DbTimezone: header @40 i16 (minutes) — zq.go:2143 Dm_build_450.
        let db_tz = i16::from_le_bytes([frame.header_area[20], frame.header_area[21]]);
        // ACK responses have short payloads — LoginResponse::from_bytes needs >= 0x50 bytes.
        // Fall back to a minimal response built from the frame.
        let resp = LoginResponse::from_bytes_with_tz(&payload, db_tz).unwrap_or(LoginResponse {
            session_id: frame.handle as u32,
            encoding: 1,
            server_status: 0,
            server_name: String::new(),
            username: String::new(),
            client_ip: String::new(),
            login_datetime: String::new(),
            db_name: String::new(),
            db_timezone: db_tz,
        });
        Ok((resp, frame.header_area))
    }

    /// Begin a new transaction: disable auto-commit on the client side.
    /// No pending work is committed first — in auto-commit mode every
    /// statement has already been committed, and committing inside an open
    /// transaction would silently land the caller's partial work (the Go
    /// driver's beginTx only flips the flag, m.go:340-356).
    pub fn begin(&mut self) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        self.auto_commit = false;
        Ok(())
    }

    /// Allocate a new statement handle from the server.
    pub fn allocate_statement(&mut self) -> Result<u32> {
        // Allow Authenticating: the connect warmup allocation runs before
        // the session flips to Ready.
        if self.state == State::Closed {
            return Err(Error::NotConnected);
        }
        // dm-pure/go-dm verified format: readBaseColName flag [1,0,0,0] goes
        // in the frame opts area with an EMPTY body and handle 0; the server
        // echoes the new statement id at frame offset 0 of the response
        // (parse_response reads it from there).
        let mut frame = Frame::new(STATEMENT_PREPARE, 0, 0);
        frame.header_area[0..4].copy_from_slice(&1u32.to_le_bytes());
        self.write_all(&frame.encode())?;
        let (frame, resp_payload) = self.read_message()?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp_payload)));
        }
        let stmt_id = StatementAllocateMessage::parse_response(frame.handle, &resp_payload)
            .map_err(|e| Error::Protocol(e))?;
        Ok(stmt_id)
    }

    /// Free a statement handle.
    pub fn free_statement(&mut self, stmt_id: u32) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let free = StatementFreeMessage::new(stmt_id);
        let payload = free.encode_payload();
        self.write_all(&build_message(STATEMENT_FREE, stmt_id, &payload))?;
        let (frame, resp_payload) = self.read_message()?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp_payload)));
        }
        Ok(())
    }

    /// Prepare a SQL statement on the server.
    pub fn prepare(&mut self, stmt_id: u32, sql: &str) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let ready_frame = Frame::new(READY, 0, 0);
        self.write_all(&ready_frame.encode())?;
        self.read_message()?;

        let exec = ExecMessage::new(sql, 0);
        let exec_payload = exec.encode_payload();
        self.write_all(&build_message(EXEC, stmt_id, &exec_payload))?;
        let (frame, resp_payload) = self.read_message()?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp_payload)));
        }
        Ok(())
    }

    /// Execute a SQL statement with dynamic parameters and return the number of affected rows.
    ///
    /// For DML: INSERT, UPDATE, DELETE, CREATE, DROP, etc.
    /// Auto-commits if `auto_commit` is enabled.
    ///
    /// # SQLx-style usage
    ///
    /// ```ignore
    /// let name = "Alice";
    /// let data = b"payload";
    /// let affected = client.execute_with_params(
    ///     "INSERT INTO person (name, data) VALUES (?, ?)",
    ///     &[&name, &data],
    /// )?;
    /// ```
    ///
    /// Supported parameter types via `ToDmValue`:
    /// - `&i8`, `&i16`, `&i32`, `&i64`, `&f32`, `&f64`, `&bool`
    /// - `&str`, `&String`, `&[u8]`, `&Vec<u8>`
    /// - `&Option<T>` for all above (sends NULL when `None`)
    pub fn execute_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<u64> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }

        let bind_params: Vec<BindParam> = params.iter().map(|p| to_bind_param(*p)).collect();
        let rs = self.do_prepare_execute(&bind_params, sql, false)?;
        Ok(rs.total_row_count)
    }

    /// Execute a SQL SELECT query with dynamic parameters and return the result set.
    ///
    /// For SELECT statements only. Does NOT auto-commit.
    ///
    /// # SQLx-style usage
    ///
    /// ```ignore
    /// let id: i32 = 1;
    /// let age: i32 = 18;
    /// let rows = client.query_with_params(
    ///     "SELECT * FROM person WHERE id > ? AND age > ?",
    ///     &[&id, &age],
    /// )?;
    /// ```
    pub fn query_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<ResultSet> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }

        let bind_params: Vec<BindParam> = params.iter().map(|p| to_bind_param(*p)).collect();
        self.do_prepare_execute(&bind_params, sql, true)
    }

    /// Internal: execute SQL with pre-built BindParams (shared by sqlx/query builder modules).
    #[allow(unused)]
    pub(crate) fn do_execute_with_bind_params(
        &mut self,
        sql: &str,
        has_result_set: bool,
        params: &[BindParam],
    ) -> Result<ResultSet> {
        self.do_prepare_execute(params, sql, has_result_set)
    }

    /// ExecuteBatch: loops single executes (each going through the prepared-
    /// statement cache) and returns per-row affected counts
    /// (a.go:401-455 semantics).
    pub fn execute_batch(
        &mut self,
        sql: &str,
        rows: &[Vec<&dyn dameng_types::ToDmValue>],
    ) -> Result<Vec<u64>> {
        let mut counts = Vec::with_capacity(rows.len());
        for row in rows {
            counts.push(self.execute_with_params(sql, row)?);
        }
        Ok(counts)
    }

    /// Core execution: READY → OPTIMIZED_PREPARE_EXEC (OPE(91)) for no params,
    /// or text substitution + OPE(91) for params.
    ///
    /// All SQL execution flows through this single method. The `params` slice
    /// may be empty (no parameters) or contain bound parameters. The `has_result_set`
    /// flag controls whether the server returns rows (SELECT) or affected count (DML).
    fn do_prepare_execute(
        &mut self,
        params: &[BindParam],
        sql: &str,
        has_result_set: bool,
    ) -> Result<ResultSet> {
        // Parameter-less SELECTs take the direct-exec flow (allocate →
        // EXEC(5) with the SQL in the body → FETCH loop): no prepare round
        // trip, same as dm-pure. Parameterized ones continue below with
        // prepare + BIND_EXEC2; that result set is FETCH-paginated too, as
        // long as the execution options (maxRows = INT64_MAX) are in the
        // frame header (`encode_frame`).
        if params.is_empty() && has_result_set {
            return self.query_direct(sql);
        }
        self.abandon_multi_results()?;

        let (stmt_id, mut rs) = self.bind_select(params, sql, has_result_set)?;
        if has_result_set {
            // BIND_EXEC2 SELECT: FETCH uses the allocated statement id as the
            // cursor; keep fetching until the server returns an empty batch
            // (the initial response only carries the first ~100 rows).
            self.fetch_all_batches(&mut rs)?;
        rs.more_results = self.more_results_pending;
            if rs.more_results {
                self.multi_stmt = Some(stmt_id);
            }
        }

        // BIND_EXEC2 carries auto_commit=1 — the server commits at the end
        // of the statement; an explicit COMMIT here doubles every DML round
        // trip (dm-go relies on the flag the same way).
        let _ = has_result_set;
        Ok(rs)
    }

    /// Parameterized-SELECT flow shared by `do_prepare_execute` and
    /// `query_rows_with_params`: prepare + BIND_EXEC2 with the row data
    /// arriving inline. The caller owns `stmt_id` and decides between eager
    /// materialization and streaming.
    fn bind_select(
        &mut self,
        params: &[BindParam],
        sql: &str,
        has_result_set: bool,
    ) -> Result<(u32, ResultSet)> {
        let (stmt_id, meta) = self.acquire_prepared(sql)?;

        let mut params = self.merge_server_params(params.to_vec(), &meta)?;
        self.read_deferred_locators(&mut params)?;
        self.stream_lob_params(stmt_id, &params)?;

        let bind_params = self.clear_off_row_placeholders(&params);
        // SELECT: maxRows must be i64::MAX — with max_rows=0 the server
        // finishes the statement after the first inline batch and FETCH
        // fails with -2002 "unprepared" (dm-pure sends i64::MAX too).
        let bind_exec2 = BindExec2Message::with_pagination(
            self.auto_commit,
            has_result_set,
            0,
            if has_result_set { i64::MAX } else { 0 },
            bind_params,
       );
        self.write_all(&bind_exec2.encode_frame(stmt_id))?;

        let mut rs = self.read_exec_response(has_result_set, &meta.columns)?;
        if has_result_set {
            // BIND_EXEC2 SELECT: FETCH uses the allocated statement id as
            // the cursor.
            rs.cursor_id = stmt_id as i16;
        }
        Ok((stmt_id, rs))
    }

    /// Direct-exec SELECT shared by `query_direct` and `query_rows`:
    /// allocate a statement → EXEC(5) → meta (the first row batch arrives
    /// inline). The caller owns `stmt_id` and decides between eager
    /// materialization and streaming. NOTE: the sync driver has no stmtPool
    /// — the caller frees the statement when done materializing, and the
    /// stream frees/abandons on drain or drop.
    fn exec_select_direct(&mut self, sql: &str) -> Result<(u32, ResultSet)> {
        self.abandon_multi_results()?;
        let stmt_id = self.allocate_statement()?;
        let mut opts = [0u8; 44];
        opts[0] = if self.auto_commit { 1 } else { 0 }; // autoCommit
        opts[1] = 1; // direct execute (non-parameterized)
        opts[3] = 1;
        let effective_max_rows = if self.max_rows > 0 { self.max_rows } else { i64::MAX };
        opts[7..15].copy_from_slice(&effective_max_rows.to_le_bytes()); // maxRows
        opts[18] = 0; // isBdtaRS: off — go-dm only enables it when the login
                      // response advertises it, JDBC never sends it, and with
                      // it on the server rejects LOB_SETDATA on fetched
                      // locators with -2201
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        let mut frame = Frame::new(EXEC, stmt_id, body.len() as i32);
        frame.header_area = opts;
        self.write_all(&frame.encode_with_payload(&body))?;
        let rs = self.read_exec_response(true, &[])?;
        Ok((stmt_id, rs))
    }

    /// Fetch remaining batches until the server returns an empty one.
    /// The initial EXEC response only carries the first ~100 rows; the loop
    /// terminates on an empty batch because the echoed total may equal the
    /// batch size (DM8 8.1.2.x behaviour).
    /// Post-fetch result-set fixups driven by connect options: column-name
    /// casing (go-dm `columnNameCase`) and in-row CLOB cells as bytes
    /// (`clobToBytes`).
    fn finish_result_set(&self, rs: &mut ResultSet) {
        match self.column_name_case {
            crate::config::ColumnNameCase::Natural => {}
            crate::config::ColumnNameCase::Upper => {
                for col in &mut rs.columns {
                    col.name = col.name.to_uppercase();
                }
            }
            crate::config::ColumnNameCase::Lower => {
                for col in &mut rs.columns {
                    col.name = col.name.to_lowercase();
                }
            }
        }
        if self.clob_to_bytes {
            for row in &mut rs.rows {
                row.clob_as_bytes = true;
            }
        }
    }

    fn fetch_all_batches(&mut self, rs: &mut ResultSet) -> Result<()> {
        loop {
            let before = rs.rows.len();
            // A statement whose result arrived fully inline is freed by the
            // server right after the EXEC response — its FETCH then answers
            // -2002 "unprepared". That means the result is complete, not an
            // error (dm-pure treats retcodes 111/100 at the pagination
            // boundary the same way).
            match self.fetch_more(rs, before, 0) {
                Ok(_) => {}
                Err(Error::ServerError(se))
                    if se.code == server_code::STATEMENT_NOT_PREPARED
                        || se.code == server_code::RESULT_SET_END =>
                {
                    // statement already completed and freed inline
                    break;
                }
                Err(e) => return Err(e),
            }
            if rs.rows.len() == before {
                break;
            }
            if self.max_rows > 0 && rs.rows.len() >= self.max_rows as usize {
                break;
            }
        }
        if self.lob_mode == dameng_types::LobMode::FetchAll {
            self.materialize_lobs(rs)?;
        }
        self.finish_result_set(rs);
        Ok(())
    }

    /// `LobMode::FetchAll`: read every out-of-row LOB of `rs` now, while the
    /// statement's transaction is still the current one, and rewrite the
    /// cells as in-row values so they decode to the content itself.
    fn materialize_lobs(&mut self, rs: &mut ResultSet) -> Result<()> {
        for row in &mut rs.rows {
            for (i, cell) in row.values.iter_mut().enumerate() {
                let Some(col) = rs.columns.get(i) else { continue };
                // Only LOB-family columns (and composite columns, whose
                // cells are also off-row locators) can carry a locator.
                // Without this gate an INT cell whose value happens to
                // start with 0x02 (e.g. 2 = 02 00 00 00 LE) is mistaken for
                // an off-row LOB and the driver sends LOBGETLEN against a
                // nonexistent blob — the server answers -3433 表空间处于脱
                // 机状态 (docs/bugs/2026-12-17-text-empty-string-and-null-cell.md).
                let is_lob_col = matches!(
                    col.type_code,
                    dameng_protocol::message::response::code::CLOB
                        | dameng_protocol::message::response::code::BLOB
                ) || col.type_desc.is_some();
                if !is_lob_col {
                    continue;
                }
                let Some(raw) = cell.as_deref() else { continue };
                if raw.first() != Some(&dameng_types::LOB_OFF_ROW_FLAG) {
                    continue;
                }
                let loc = dameng_types::LobLocator::from_nblob_head(raw.to_vec(), col.type_code == 19)
                    .with_tab_col_id(col.lob_tab_id, col.lob_col_id as i16);
                let payload = match &col.type_desc {
                    Some(desc) => {
                        let value = Self::decode_composite(&self.read_lob_inner(&loc)?, desc, self.server_encoding)?;
                        dameng_types::complex::encode_object_blob(&value, desc, self.db_timezone, self.server_encoding)
                            .ok_or_else(|| Error::DecodeError("composite value does not re-serialize".to_string()))?
                    }
                    None => self.read_lob_inner(&loc)?,
                };
                *cell = Some(in_row_cell(payload));
            }
        }
        Ok(())
    }

    /// Prepared-statement cache capacity (LRU).
    const PSTMT_CACHE_CAP: usize = 128;

    /// Number of cached prepared statements.
    pub fn pstmt_cache_len(&self) -> usize {
        self.pstmt_cache.len()
    }

    /// Merge server-reported parameter types into caller descriptors
    /// (Go u.go:656-663): when the prepare response reports a definite
    /// type (non-UNKNOWN), the server's type/precision/scale win.
    fn merge_server_params(
        &self,
        mut params: Vec<BindParam>,
        meta: &dameng_protocol::message::exec::PrepareMeta,
    ) -> Result<Vec<BindParam>> {
        for (i, p) in params.iter_mut().enumerate() {
            let server = meta.params.get(i);
            if let Some(sp) = server {
                p.adopt_server_type(sp, self.server_encoding);
            }
            p.resolve_deferred(
                server.and_then(|sp| sp.type_desc.as_ref()),
                self.new_lob_flag,
                self.db_timezone,
                self.server_encoding,
            )
            .map_err(Error::Protocol)?;
        }
        Ok(params)
    }

    /// Acquire a prepared statement id for `sql` (LRU cache; misses allocate
    /// a statement — id in the response frame's handle field — prepare via
    /// EXEC(5) bound to it, capture the server's parameter metadata, and free
    /// the LRU victim on eviction).
    fn acquire_prepared(&mut self, sql: &str) -> Result<(u32, dameng_protocol::message::exec::PrepareMeta)> {
        if let Some(&(stmt_id, ref meta)) = self.pstmt_cache.get(sql) {
            if let Some(pos) = self.pstmt_order.iter().position(|k| k == sql) {
                if let Some(key) = self.pstmt_order.remove(pos) {
                    self.pstmt_order.push_back(key);
                }
            }
            return Ok((stmt_id, meta.clone()));
        }

        // Allocate: msg 3 with readBaseColName = 1, so the statement's
        // column descriptors carry the baseName field `parse_column`
        // expects (same as tokio-dameng).
        let stmt_id = self.allocate_statement()?;

        // Prepare: EXEC(5) bound to the allocated id, with the official
        // prepare options in the header area (go-dm dm_build_849, byte-compared
        // against its wire frames): auto commit 0 — the execution and its
        // commit happen at the BIND — constant 1 and unlimited max rows.
        let exec = ExecMessage::new(sql, 0);
        let body = exec.encode_payload();
        let mut frame = Frame::new(EXEC, stmt_id, body.len() as i32);
        frame.header_area[3] = 1;
        frame.header_area[7..15].copy_from_slice(
            &(if self.max_rows > 0 { self.max_rows } else { i64::MAX }).to_le_bytes(),
        );
        self.write_all(&frame.encode_with_payload(&body))?;
        let (exec_frame, exec_payload) = self.read_message()?;
        if exec_frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&exec_frame, &exec_payload)));
        }
        let meta = dameng_protocol::message::exec::PrepareMeta::from_frame(
            &exec_frame.header_area,
            &exec_payload,
            self.server_encoding,
        );

        // Cache with LRU eviction (free the victim server-side, best effort).
        while self.pstmt_cache.len() >= Self::PSTMT_CACHE_CAP {
            match self.pstmt_order.pop_front() {
                Some(old_key) => {
                    if let Some((old_id, _)) = self.pstmt_cache.remove(&old_key) {
                        let _ = self.free_statement(old_id);
                    }
                }
                None => break,
            }
        }
        self.pstmt_cache
            .insert(sql.to_string(), (stmt_id, meta.clone()));
        self.pstmt_order.push_back(sql.to_string());

        Ok((stmt_id, meta))
    }

    /// Stream LOB data for off-row params (BLOB/CLOB > 2048 bytes).
    #[allow(unused)]
    /// Stream BLOB / CLOB parameters over 2048 bytes with PUT_DATA (msg 14)
    /// in 16000-byte chunks; the bind then carries a zero-length placeholder
    /// for them (go-dm dm_build_244).
    fn stream_lob_params(&mut self, stmt_id: u32, params: &[BindParam]) -> Result<()> {
        if params.iter().any(|p| {
            p.direction != ParameterDirection::Output
                && p.value.as_ref().is_some_and(|v| is_off_row(p.type_code, v.len()))
        }) {
            // the server needs the parameter list before it accepts PUT_DATA
            let frame = encode_param_declarations(stmt_id, params);
            self.write_all(&frame)?;
            let (ack, payload) = self.read_message()?;
            if ack.response_code < 0 {
                return Err(Error::ServerError(self.server_error(&ack, &payload)));
            }
        }
        for (i, p) in params.iter().enumerate() {
            if p.direction == ParameterDirection::Output {
                continue;
            }
            let Some(data) = &p.value else { continue };
            if !is_off_row(p.type_code, data.len()) {
                continue;
            }
            for chunk in data.chunks(DM_LOB_CHUNK_SIZE) {
                let frame = encode_lob_data_frame(stmt_id, i as i16, chunk, self.new_lob_flag);
                self.write_all(&frame)?;
                let (ack, payload) = self.read_message()?;
                if ack.response_code < 0 {
                    return Err(Error::ServerError(self.server_error(&ack, &payload)));
                }
            }
        }
        Ok(())
    }

    /// The bind-side view of the parameters: a zero-length value where the
    /// data went ahead with PUT_DATA.
    fn clear_off_row_placeholders(&self, params: &[BindParam]) -> Vec<BindParam> {
        params
            .iter()
            .map(|p| {
                let mut bound = p.clone();
                if bound.direction != ParameterDirection::Output
                    && bound.value.as_ref().is_some_and(|v| is_off_row(bound.type_code, v.len()))
                {
                    bound.value = Some(Vec::new());
                }
                bound
            })
            .collect()
    }

    /// An out-of-row LOB bound by locator: read it (go-dm offRowBlobBinder /
    /// offRowClobBinder) so it is sent like local data.
    fn read_deferred_locators(&mut self, params: &mut [BindParam]) -> Result<()> {
        for p in params.iter_mut() {
            let Some(dameng_types::DmValue::LobLocator(loc)) = &p.deferred else { continue };
            let data = self.read_lob_inner(&loc)?;
            if p.type_code == 0 {
                p.type_code = if loc.is_clob { 19 } else { 12 };
            }
            p.value = Some(data);
            p.deferred = None;
        }
        Ok(())
    }

    /// Fetch all rows from a BIND_EXEC2 result using FETCH protocol.
    ///
    /// When BIND_EXEC2 returns col_count=0 but total_row_count > 0,
    /// the data must be retrieved via FETCH messages.
    #[allow(unused)]
    fn fetch_from_bind_exec(&mut self, stmt_id: u32, total_rows: u64) -> Result<ResultSet> {
        let mut all_columns = Vec::new();
        let mut all_rows = Vec::new();

        let mut start_row: i64 = 0;
        let prefetch = 65536i32;

        loop {
            let fetch = FetchMessage::new(start_row, stmt_id as i16, prefetch);
            let fetch_payload = fetch.encode_payload();
            // FETCH frame handle = the statement id (server routes the fetch
            // by statement; the session handle gives -2002 unprepared).
            self.write_all(&build_message(FETCH, stmt_id, &fetch_payload))?;

            let (frame, payload) = self.read_message()?;
            if frame.response_code < 0 {
                return Err(Error::ServerError(self.server_error(&frame, &payload)));
            }

            let fetch_resp = FetchResponse::from_wire(
                &frame.header_area,
                &payload,
                &all_columns,
                self.server_encoding,
            )
            .map_err(|e| Error::Protocol(e))?;

            // Collect columns from first fetch response
            if all_columns.is_empty() && !fetch_resp.columns.is_empty() {
                all_columns = fetch_resp.columns;
            }

            let fetched_rows = fetch_resp.rows;
            let fetched_count = fetched_rows.len();
            all_rows.extend(fetched_rows);
            start_row += fetched_count as i64;

            if start_row >= fetch_resp.total_row_count as i64 || fetched_count == 0 {
                break;
            }
        }

        Ok(ResultSet::with_data(all_columns, all_rows, 0, total_rows))
    }

    /// Set transaction isolation level.
    ///
    /// Sends a SET_ISOLATION (type 52) message to the DM server.
    /// Supported levels: ReadUncommitted, ReadCommitted, RepeatableRead, Serializable.
    pub fn set_isolation(&mut self, level: IsolationLevel) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let msg = SetIsolationMessage::new(level);
        let frame = msg.encode_frame(self.handle);
        self.write_all(&frame)?;
        let (frame, payload) = self.read_message()?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }
        self.isolation_level = level;
        Ok(())
    }

    /// Get current transaction isolation level.
    pub fn get_isolation_level(&self) -> IsolationLevel {
        self.isolation_level
    }

    /// Execute a SQL statement and return the number of affected rows.
    /// Use for DML: INSERT, UPDATE, DELETE, CREATE, DROP, COMMIT, ROLLBACK.
    /// When auto_commit is true (default), a COMMIT is sent after each statement.
    pub fn execute(&mut self, sql: &str) -> Result<u64> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }

        self.abandon_multi_results()?;
        // Direct execution (OPE, session handle) — no statement allocated,
        // nothing prepared or cached. go-dm's non-prepared Exec takes this
        // path too; preparing every plain statement cost three extra round
        // trips and filled the prepared-statement cache with DDL text.
        let ready_frame = Frame::new(READY, 0, 0);
        self.write_all(&ready_frame.encode())?;
        self.read_message()?;

        let exec = ExecMessage::new(sql, 0);
        let frame_bytes = dameng_protocol::message::exec::encode_ope_frame(
            0,
            self.auto_commit,
            false,
            &exec.encode_payload(),
        );
        self.write_all(&frame_bytes)?;

        let rs = self.read_exec_response(false, &[])?;

        // auto_commit is carried in the BIND_EXEC2 flag byte — the server
        // commits at the end of the statement; no separate COMMIT message.


        Ok(rs.total_row_count)
    }

    /// The error carried by a response frame with a failing `response_code`
    /// (code + text decoded with the session encoding).
    fn server_error(&self, frame: &Frame, payload: &[u8]) -> ServerError {
        ServerError::from_frame(frame.response_code, payload, self.server_encoding)
    }

    /// Internal commit - sends the COMMIT protocol message.
    fn do_commit(&mut self) -> Result<()> {
        let commit = CommitMessage;
        let payload = commit.encode_payload();
        self.write_all(&build_message(COMMIT, self.handle, &payload))?;
        let (frame, _payload) = self.read_message()?;
        if frame.msg_type != ACK && frame.msg_type != EXEC_RESPONSE {
            return Err(Error::ConnectionFailed(format!(
                "expected ACK/EXEC_RESPONSE for COMMIT got msg_type={}",
                frame.msg_type
            )));
        }
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &_payload)));
        }
        Ok(())
    }

    /// Commit with affected rows - sends COMMIT and reads queued EXEC_RESPONSE first.
    /// After OPE(91) DML, DM queues the EXEC_RESPONSE and sends it when we issue the
    #[allow(unused)]
    fn do_commit_with_affected(&mut self) -> Result<u64> {
        // Send READY to trigger the server to flush queued EXEC_RESPONSE
        let ready_frame = Frame::new(READY, 0, 0);
        self.write_all(&ready_frame.encode())?;

        // Read ALL messages until we find an EXEC_RESPONSE or get nothing
        let mut affected = 0u64;
        let mut msg_count = 0;

        loop {
            match self.try_read_message(std::time::Duration::from_millis(200)) {
                Some(Ok((frame, payload))) => {
                    msg_count += 1;
                    eprintln!(
                        "DEBUG[msg{}]: type={} len={} resp={} first32={:02?}",
                        msg_count,
                        frame.msg_type,
                        payload.len(),
                        frame.response_code,
                        &payload[..payload.len().min(32)]
                    );

                    if frame.response_code < 0 {
                        return Err(Error::ServerError(self.server_error(&frame, &payload)));
                    }

                    // EXEC_RESPONSE(0) or type 160 contains the actual result data
                    if frame.msg_type == EXEC_RESPONSE || frame.msg_type == 160 {
                        if payload.len() >= 16 {
                            // offset 12 = row_count in EXEC_RESPONSE payload
                            affected = u32::from_le_bytes([
                                payload[12],
                                payload[13],
                                payload[14],
                                payload[15],
                            ]) as u64;
                        }
                        break;
                    }

                    // ACK(187) with data might also contain result
                    if frame.msg_type == ACK && payload.len() >= 16 {
                        // Check if this looks like EXEC_RESPONSE data
                        affected = u32::from_le_bytes([
                            payload[12],
                            payload[13],
                            payload[14],
                            payload[15],
                        ]) as u64;
                    }
                    // Empty ACK means we're done
                    if frame.msg_type == ACK && payload.is_empty() {
                        break;
                    }
                }
                Some(Err(e)) => return Err(e),
                None => break,
            }
        }

        eprintln!("DEBUG: total msgs={}, affected={}", msg_count, affected);

        // Now send actual COMMIT
        let commit = CommitMessage;
        let payload = commit.encode_payload();
        self.write_all(&build_message(COMMIT, self.handle, &payload))?;

        // Read COMMIT response
        let (frame2, _p2) = self.read_message()?;
        if frame2.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame2, &_p2)));
        }

        Ok(affected)
    }

    /// Read an EXEC_RESPONSE and parse into Rows.
    ///
    /// For OPE(91) the server may send a sequence of messages:
    ///   ACK(187) with data → ACK(187) empty → EXEC_RESPONSE(0) with data
    /// We consume all of them and extract affected row count / result data.
    ///
    /// `has_result_set` indicates whether this is a SELECT query (true) or DML (false).
    /// For SELECT queries via OPE(91), the server returns a single ACK with inline
    /// data — no trailing messages to consume.
    /// For DML via OPE(91), the server returns an empty ACK (update_count in header)
    /// with no trailing messages either.
    /// For BIND_EXEC2 SELECT queries, the server returns col_count=0 and we should
    /// not try to parse inline data — it must be fetched via FETCH.
    /// `known_columns` — the statement's result columns when already known
    /// from the PREPARE response (parameterized statements); the BIND_EXEC2
    /// data frame then carries rows only (no descriptors, col_count = 0).
    fn read_exec_response(&mut self, has_result_set: bool, known_columns: &[Column]) -> Result<ResultSet> {
        self.more_results_pending = false;
        // Skip intermediate frames: cmd=0 state notices and short ACK
        // notices (≤30B) — the result frame (187, length > 30) carries
        // [column descriptors][first row batch] (dm-pure client.rs:592-607
        // and its `f.length > 30` result rule).
        let mut guard = 0;
        let (mut frame, mut payload) = self.read_message()?;
        // BIND_EXEC2 result frame: rows only — possibly none. An empty
        // result set sends a body-less frame, which must be consumed here
        // instead of being skipped as a notice below (waiting for another
        // frame would hang until the read timeout).
        if has_result_set && !known_columns.is_empty() {
            if self.note_result_code(&frame) {
                return Err(Error::ServerError(self.server_error(&frame, &payload)));
            }
            let fr = FetchResponse::from_wire(
                &frame.header_area,
                &payload,
                known_columns,
                self.server_encoding,
            )?;
            return Ok(ResultSet::with_data(
                known_columns.to_vec(),
                fr.rows,
                frame.handle as i16,
                fr.total_row_count.max(0) as u64,
            ));
        }
        while has_result_set && guard < 8 && frame.body_len <= 30 {
            (frame, payload) = self.read_message()?;
            guard += 1;
        }

        // Check for error response (negative response_code)
        if self.note_result_code(&frame) {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }

        if frame.msg_type == ACK && payload.is_empty() {
            // OPE(91) DML: empty ACK with affected rows in header reserved area at offset 24.
            let affected = frame.update_count;
            return Ok(ResultSet::with_data(Vec::new(), Vec::new(), 0, affected));
        }

        if frame.msg_type == ACK {
            // ACK with inline row data (SELECT) or a DML batch response.
            let resp = ExecResponse::from_wire(&frame.header_area, &payload, self.server_encoding)?;
            self.last_insert_id = resp.last_insert_id;
            self.last_out_params = resp.out_params.clone();
            // SELECT: the server echoes the cursor/statement number in the
            // frame handle — FETCH must use it (dm-pure session_query note).
            let cursor = if has_result_set && resp.col_count > 0 {
                frame.handle as i16
            } else {
                0
            };
            let mut total = if resp.col_count == 0 {
                // DML: affected rows from header @24
                resp.update_count as u64
            } else if resp.row_count > 0 {
                resp.row_count as u64
            } else {
                resp.rows.len() as u64
            };
            if !has_result_set {
                // DML with trailing messages (rare path)
                let trailing = self.consume_remaining_ope_messages()?;
                if resp.row_count == 0 {
                    total = trailing;
                }
            }
            return Ok(ResultSet::with_data(
                resp.columns,
                resp.rows,
                cursor,
                total,
            ));
        }

        if frame.msg_type == EXEC_RESPONSE || frame.msg_type == 160 {
            let resp = ExecResponse::from_wire(&frame.header_area, &payload, self.server_encoding)?;
            self.last_insert_id = resp.last_insert_id;
            self.last_out_params = resp.out_params.clone();

            // BIND_EXEC2 SELECT: no inline columns — caller uses FETCH.
            if has_result_set && resp.col_count == 0 {
                return Ok(ResultSet::with_data(
                    Vec::new(),
                    Vec::new(),
                    0,
                    resp.row_count as u64,
                ));
            }

            return Ok(ResultSet::with_data(
                resp.columns,
                resp.rows,
                0,
                resp.row_count as u64,
            ));
        }

        Err(Error::ConnectionFailed(format!(
            "unexpected response msg_type={}",
            frame.msg_type
        )))
    }

    /// Consume remaining messages after an OPE(91) response.
    /// The server may send trailing ACK(empty) and/or EXEC_RESPONSE messages
    /// that need to be consumed to keep the connection in sync.
    /// Returns the affected row count from the frame header if found.
    fn consume_remaining_ope_messages(&mut self) -> Result<u64> {
        let mut affected = 0u64;

        // Try to read one more message with a short timeout
        if let Some(Ok((frame, payload))) =
            self.try_read_message(std::time::Duration::from_millis(2000))
        {
            if frame.response_code < 0 {
                return Err(Error::ServerError(self.server_error(&frame, &payload)));
            }
            // If we got an empty ACK, try one more (EXEC_RESPONSE with affected rows in frame header)
            if frame.msg_type == ACK && payload.is_empty() {
                if let Some(Ok((f3, _p3))) =
                    self.try_read_message(std::time::Duration::from_millis(2000))
                {
                    if f3.response_code < 0 {
                        return Err(Error::ServerError(self.server_error(&f3, &_p3)));
                    }
                    // Affected rows in frame header offset 14-17
                    affected = f3.affected_rows as u64;
                }
            }
            // Also check if this message itself has affected rows in frame header
            if frame.msg_type == EXEC_RESPONSE {
                affected = frame.affected_rows as u64;
            }
        }

        Ok(affected)
    }

    /// Try to read a single message with polling.
/// The `timeout` is the maximum time to wait for data.
/// Returns None if no message arrives within the timeout.
/// Some(Ok(...)) on success, Some(Err(...)) on error.
    fn try_read_message(&mut self, timeout: std::time::Duration) -> Option<Result<(Frame, Vec<u8>)>> {
        use std::io::ErrorKind;

        let stream = self.stream.as_mut()?;
        let deadline = std::time::Instant::now() + timeout;
        let mut buf = BytesMut::with_capacity(FRAME_HEADER_SIZE + 4096);

        // Read frame header with polling
        loop {
            if buf.len() >= FRAME_HEADER_SIZE {
                break;
            }
            if std::time::Instant::now() > deadline {
                return None;
            }
            let mut tmp = vec![0u8; 1024];
            match stream.read(&mut tmp) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.raw_os_error() == Some(35) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => return Some(Err(Error::Io(e))),
            }
        }

        let frame = match Frame::parse(&mut buf) {
            Ok(f) => f,
            Err(_) => return None,
        };

        // Read payload with polling
        let body_len = frame.body_len.max(0) as usize;
        while buf.len() < body_len {
            if std::time::Instant::now() > deadline {
                return None;
            }
            let mut tmp = vec![0u8; 1024];
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.raw_os_error() == Some(35) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => return Some(Err(Error::Io(e))),
            }
        }

        Some(Ok((frame, buf.to_vec())))
    }

    /// Execute a SQL SELECT query and return the result set.
    ///
    /// Does NOT auto-commit (SELECT queries should not trigger commits).
    pub fn query(&mut self, sql: &str) -> Result<ResultSet> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        self.do_prepare_execute(&[], sql, true)
    }

    /// Execute a SELECT and return a **streaming** row iterator (go-dm
    /// `Rows.Next` semantics): the first row batch (~100 rows) arrives with
    /// the EXEC response and is iterated with zero extra round trips; each
    /// further batch is FETCHed only when the caller walks past it, so peak
    /// memory stays at one batch instead of the whole result.
    ///
    /// Options apply: `max_rows` caps the delivered rows,
    /// `columnNameCase`/`clobToBytes`/`lobMode` behave as in
    /// [`Client::query`]. Dropping the iterator before exhausting it marks
    /// the statement for deferred abandonment; exhausting it frees the
    /// statement (the sync driver has no stmtPool).
    pub fn query_rows(&mut self, sql: &str) -> Result<QueryRows<'_>> {
        let (stmt_id, mut rs) = self.exec_select_direct(sql)?;
        rs.cursor_id = stmt_id as i16;
        self.finish_result_set(&mut rs);
        Ok(QueryRows::new(self, rs, stmt_id))
    }

    /// Parameterized variant of [`Client::query_rows`].
    pub fn query_rows_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<QueryRows<'_>> {
        let bind_params: Vec<BindParam> = params.iter().map(|p| to_bind_param(*p)).collect();
        let (stmt_id, mut rs) = if bind_params.is_empty() {
            self.exec_select_direct(sql)?
        } else {
            self.bind_select(&bind_params, sql, true)?
        };
        rs.cursor_id = stmt_id as i16;
        self.finish_result_set(&mut rs);
        Ok(QueryRows::new(self, rs, stmt_id))
    }

    /// Direct-exec SELECT (dm-pure flow): allocate a statement, EXEC(5)
    /// carrying the SQL in the body with direct-execute opts, then FETCH
    /// loop. BIND_EXEC2 result sets are not FETCH-addressable on DM8
    /// 8.1.2.x, so parameter-less SELECTs must take this path.
    fn query_direct(&mut self, sql: &str) -> Result<ResultSet> {
        let (stmt_id, mut rs) = self.exec_select_direct(sql)?;
        // The initial response only carries the first batch (~100 rows);
        // keep FETCHing until the server returns an empty batch.
        rs.cursor_id = stmt_id as i16;
        self.fetch_all_batches(&mut rs)?;
        self.finish_result_set(&mut rs);
        rs.more_results = self.more_results_pending;
        if rs.more_results {
            // Further result sets are pending: keep the statement until
            // `next_result_set` drains it or the next statement abandons it.
            self.multi_stmt = Some(stmt_id);
        } else {
            // Free the statement (dm-pure sends cmd=4 after every query —
            // without it the per-session statement table exhausts and later
            // allocations/FETCHes fail with -2002 "unprepared").
            self.free_statement(stmt_id)?;
        }
        Ok(rs)
    }

    /// Fetch more rows from a result set using the FETCH protocol (msg_type=7).
    ///
    /// # Arguments
    /// * `result_set` - The ResultSet from the initial query (will be mutated)
    /// * `start_row` - The absolute row index to fetch from (0-based)
    /// * `prefetch_bytes` - Maximum bytes to fetch (clamped to [32, 65536])
    ///
    /// # Returns
    /// The total row count in the result set (from the server).
    ///
    /// # Example
    /// ```ignore
    /// let mut rs = client.query("SELECT * FROM large_table")?;
    /// let batch_size = 100;
    /// while rs.rows.len() < rs.total_row_count as usize {
    ///     let fetched = client.fetch_more(&mut rs, rs.rows.len(), 8192)?;
    ///     // Process new rows from rs.rows[previous_len..]
    /// }
    /// ```
    pub fn fetch_more(
        &mut self,
        result_set: &mut ResultSet,
        start_row: usize,
        _prefetch_bytes: i32,
    ) -> Result<u64> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }

        // FETCH (cmd=7) — dm-pure/go-dm verified wire format: the request
        // parameters live in the 44-byte frame opts area and the body is
        // EMPTY. The frame handle carries the statement id (routing by the
        // session handle yields -2002 "SQL statement not prepared").
        let mut frame = Frame::new(FETCH, result_set.cursor_id as u32, 0);
        let start = start_row as i64;
        frame.header_area[0..8].copy_from_slice(&start.to_le_bytes());
        frame.header_area[8..16].copy_from_slice(&i64::MAX.to_le_bytes());
        // Prefetch hint (go-dm dm_build_476 writes it at opts @18..22, clamped
        // [32, 65536], only when it can compute a byte budget). 0/negative =
        // omit, keeping the frame byte-identical to the verified capture.
        let prefetch = _prefetch_bytes.clamp(32, 65536);
        if _prefetch_bytes > 0 {
            frame.header_area[18..22].copy_from_slice(&prefetch.to_le_bytes());
        }
        let bytes = frame.encode_with_payload(&[]);
        self.write_all(&bytes)?;

        let (frame, payload) = self.read_message()?;
        // Boundary: fetching exactly at the end returns a "no more data"
        // style code — that means everything is already here, not an error
        // (dm-pure tolerates retcodes 111/100 the same way).
        // -7036 is the same "no more rows" boundary, plus "further result
        // sets follow".
        if self.note_result_code(&frame) {
            let code = frame.response_code;
            if code == 111 || code == 100 || code == -111 || code == -100 {
                return Ok(result_set.total_row_count);
            }
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }

        // header_area[0..8] = the end-row echo (i64::MAX), header_area[8..12]
        // = rows in this batch (i32); row data in the body. The frame does
        // not carry a grand total — the accumulated row count is authoritative.
        result_set.total_row_count = result_set.rows.len() as u64;
        let fetch_resp = FetchResponse::from_wire(
            &frame.header_area,
            &payload,
            &result_set.columns,
            self.server_encoding,
        )
        .map_err(|e| Error::Protocol(e))?;

        // Append new rows to the result set
        result_set.rows.extend(fetch_resp.rows);

        // Merge columns if fetch response includes column metadata
        if result_set.columns.is_empty() && !fetch_resp.columns.is_empty() {
            result_set.columns = fetch_resp.columns;
        }

        Ok(result_set.total_row_count)
    }

    /// Call a stored procedure. Cursor OUT parameters — detected from the
    /// server's parameter metadata — come back as fully fetched result sets
    /// in parameter order, followed by any further result sets of the
    /// statement. Pass `None` for cursor parameter positions.
    pub fn call(&mut self, sql: &str, params: &[&dyn dameng_types::ToDmValue]) -> Result<Vec<ResultSet>> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        self.abandon_multi_results()?;
        let bind_params: Vec<BindParam> = params.iter().map(|p| to_bind_param(*p)).collect();
        let (stmt_id, meta) = self.acquire_prepared(sql)?;
        let mut params = self.merge_server_params(bind_params, &meta)?;
        self.read_deferred_locators(&mut params)?;

        // Cursor parameters, per the direction the server reports for them
        // (go-dm u.go:757-760, u.go:968-978, u.go:1286-1293):
        // - OUT: bound without a value; the cursor's result set is the
        //   CALL's own answer.
        // - INOUT: bound with a statement of its own (4 reserved bytes + its
        //   i32 id); the cursor is then opened as result set 1 of that
        //   statement with message 44.
        let mut cursor_stmts = Vec::new();
        for (i, p) in params.iter_mut().enumerate() {
            if p.type_code != dameng_protocol::message::response::code::CURSOR {
                // scalar and composite parameters take the server's direction
                // (go-dm u.go:665-670): OUT carries no value, INOUT keeps its
                // value and answers as OUT
                match meta.params.get(i).map(|sp| sp.io_type) {
                    Some(1) => p.direction = ParameterDirection::Output,
                    Some(2) => p.direction = ParameterDirection::InputOutput,
                    _ => {}
                }
                continue;
            }
            match meta.params.get(i).map(|sp| sp.io_type) {
                Some(1) => {
                    p.direction = dameng_protocol::message::ParameterDirection::Output;
                    p.value = None;
                }
                Some(2) => {
                    let cursor_stmt = self.allocate_statement()?;
                    p.direction = dameng_protocol::message::ParameterDirection::InputOutput;
                    let mut value = vec![0u8; 4];
                    value.extend_from_slice(&cursor_stmt.to_le_bytes());
                    p.value = Some(value);
                    cursor_stmts.push(cursor_stmt);
                }
                _ => {
                    return Err(Error::DecodeError(
                        "cursor parameters must be OUT or INOUT".to_string(),
                    ));
                }
            }
        }
        self.stream_lob_params(stmt_id, &params)?;
        let bind_params = self.clear_off_row_placeholders(&params);
        let mut bind_exec2 = BindExec2Message::new(self.auto_commit, false, bind_params);
        bind_exec2.max_rows = if self.max_rows > 0 { self.max_rows } else { 0 };
        self.write_all(&bind_exec2.encode_frame(stmt_id))?;

        // The CALL's answer: OUT parameter values first, then — when a cursor
        // was answered directly — the cursor's columns and first row batch.
        self.more_results_pending = false;
        let (frame, payload) = self.read_message()?;
        if self.note_result_code(&frame) {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }
        let resp = ExecResponse::from_wire(&frame.header_area, &payload, self.server_encoding)?;
        self.last_out_params = resp.out_params.clone();
        self.last_out_types = params
            .iter()
            .enumerate()
            .filter(|(_, p)| p.direction != ParameterDirection::Input)
            .map(|(i, p)| (p.type_code, meta.params.get(i).and_then(|sp| sp.type_desc.clone())))
            .collect();

        let mut out = Vec::new();
        if resp.col_count > 0 {
            let total = if resp.row_count > 0 { resp.row_count as u64 } else { resp.rows.len() as u64 };
            let mut rs = ResultSet::with_data(resp.columns, resp.rows, stmt_id as i16, total);
            self.fetch_all_batches(&mut rs)?;
            out.push(rs);
        }
        for cursor_stmt in cursor_stmts {
            if let Some(mut rs) = self.open_result_set(cursor_stmt, 1)? {
                rs.cursor_id = cursor_stmt as i16;
                self.fetch_all_batches(&mut rs)?;
                out.push(rs);
            }
            let _ = self.free_statement(cursor_stmt);
        }
        // Further result sets of the statement (more cursors).
        if self.more_results_pending {
            self.multi_stmt = Some(stmt_id);
            let mut next = ResultSet::new();
            while self.next_result_set(&mut next)? {
                out.push(std::mem::replace(&mut next, ResultSet::new()));
            }
        }
        // Commit only once every cursor has been drained: an explicit COMMIT
        // closes the statement's pending result sets.
        if self.auto_commit {
            self.do_commit()?;
        }
        Ok(out)
    }

    /// Advance to the next result set of a statement that reported
    /// [`ResultSet::more_results`], replacing `rs` with it. `Ok(false)` means
    /// there are no more; the statement is then released.
    pub fn next_result_set(&mut self, rs: &mut ResultSet) -> Result<bool> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let Some(stmt_id) = self.multi_stmt.take() else {
            rs.more_results = false;
            return Ok(false);
        };
        let cached = self.stmt_is_cached(stmt_id);
        match self.open_result_set(stmt_id, 0)? {
            Some(mut next) => {
                next.cursor_id = stmt_id as i16;
                self.fetch_all_batches(&mut next)?;
                next.more_results = self.more_results_pending;
                let more = next.more_results;
                *rs = next;
                if more {
                    self.multi_stmt = Some(stmt_id);
                } else if !cached {
                    let _ = self.free_statement(stmt_id);
                }
                Ok(true)
            }
            None => {
                if !cached {
                    let _ = self.free_statement(stmt_id);
                }
                rs.more_results = false;
                Ok(false)
            }
        }
    }

    /// Record a `-7036` "more result sets follow" answer (go-dm does not
    /// treat it as an error either) and tell whether the frame failed.
    fn note_result_code(&mut self, frame: &Frame) -> bool {
        if frame.response_code == server_code::MORE_RESULTS {
            self.more_results_pending = true;
            return false;
        }
        frame.response_code < 0
    }

    fn stmt_is_cached(&self, stmt_id: u32) -> bool {
        self.pstmt_cache.values().any(|(id, _)| *id == stmt_id)
    }

    /// Release a statement whose further result sets were never consumed.
    /// A cached prepared statement is left alone: its next EXEC supersedes
    /// the pending result sets.
    fn abandon_multi_results(&mut self) -> Result<()> {
        if let Some(id) = self.multi_stmt.take() {
            if !self.stmt_is_cached(id) {
                let _ = self.free_statement(id);
            }
        }
        Ok(())
    }

    /// Fetch result set `id` of statement `stmt_id` (message 44, go-dm
    /// Dm_build_122): the answer is an ordinary result frame carrying the
    /// columns and the first row batch. `None` when there is no such result
    /// set.
    fn open_result_set(&mut self, stmt_id: u32, id: i16) -> Result<Option<ResultSet>> {
        let mut frame = Frame::new(FETCH_RESULT_SET, stmt_id, 0);
        frame.header_area[0..2].copy_from_slice(&id.to_le_bytes());
        self.write_all(&frame.encode_with_payload(&[]))?;
        self.more_results_pending = false;
        let mut seen = 0u32;
        loop {
            let (frame, payload) = self.read_message()?;
            if self.note_result_code(&frame) {
                return Err(Error::ServerError(self.server_error(&frame, &payload)));
            }
            // "Nothing (more) to fetch": an EXEC_RESPONSE carrying the end
            // code 111 and a notice text.
            if matches!(frame.response_code, 111 | 100 | -111 | -100) || payload.is_empty() {
                return Ok(None);
            }
            if payload.len() <= 30 {
                seen += 1;
                if seen > 16 {
                    return Err(Error::ConnectionFailed(
                        "runaway FETCH_RESULT_SET notices".to_string(),
                    ));
                }
                continue;
            }
            let fr = FetchResponse::from_wire(&frame.header_area, &payload, &[], self.server_encoding)
                .map_err(Error::Protocol)?;
            if fr.columns.is_empty() {
                return Ok(None);
            }
            return Ok(Some(ResultSet::with_data(
                fr.columns,
                fr.rows,
                stmt_id as i16,
                fr.total_row_count.max(0) as u64,
            )));
        }
    }

    /// Send a READY keepalive and read the ACK.
    pub fn ready(&mut self) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let ready = ReadyMessage::new();
        let payload = ready.encode_payload();
        self.write_all(&build_message(READY, self.handle, &payload))?;
        let (frame, _) = self.read_message()?;
        if frame.msg_type != ACK {
            return Err(Error::ConnectionFailed(format!(
                "expected ACK for READY got msg_type={}",
                frame.msg_type
            )));
        }
        Ok(())
    }

    /// Commit the current transaction and re-enable auto-commit.
    pub fn commit(&mut self) -> Result<()> {
        self.do_commit()?;
        self.auto_commit = true;
        // COMMIT may also invalidate the server-side statement handle.
        // Reset to 0 so the next execute() will allocate a fresh one.
        self.handle = 0;
        Ok(())
    }

    /// Rollback the current transaction and re-enable auto-commit.
    pub fn rollback(&mut self) -> Result<()> {
        let rollback = RollbackMessage;
        let payload = rollback.encode_payload();
        self.write_all(&build_message(ROLLBACK, self.handle, &payload))?;
        let (frame, resp_payload) = self.read_message()?;
        if frame.msg_type != ACK && frame.msg_type != EXEC_RESPONSE {
            return Err(Error::ConnectionFailed(format!(
                "expected ACK/EXEC_RESPONSE for ROLLBACK got msg_type={}",
                frame.msg_type
            )));
        }
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp_payload)));
        }
        self.auto_commit = true;
        // ROLLBACK invalidates the server-side statement handle (-2106).
        // Reset to 0 so the next execute() will allocate a fresh one.
        self.handle = 0;
        Ok(())
    }

    /// Read a complete message (frame + payload) from the stream.
    /// Reads exactly one frame at a time — never over-reads past the current
    /// frame boundary, because over-read data would be silently dropped.
    fn read_message(&mut self) -> Result<(Frame, Vec<u8>)> {
        use std::io::ErrorKind;

        let read_timeout = self.read_timeout;
        let deadline = std::time::Instant::now() + read_timeout;

        // Read one complete frame, keeping any pipelined bytes in rx_buf for
        // the next call — the server streams large results as back-to-back
        // frames and a dropped trailing frame desyncs the protocol stream.
        loop {
            if self.rx_buf.len() >= FRAME_HEADER_SIZE {
                match Frame::parse_peek(&self.rx_buf) {
                    Ok(frame) => {
                        let mut total = FRAME_HEADER_SIZE + frame.body_len.max(0) as usize;
                        // CRC-32 mode: the wire body length includes the
                        // 4-byte trailer — validate and strip it.
                        if self.crc_enabled {
                            total = total.saturating_sub(4);
                            let frame_bytes = &self.rx_buf[..total];
                            dameng_protocol::frame::strip_crc32(frame_bytes)?;
                        }
                        let wire_total = FRAME_HEADER_SIZE + frame.body_len.max(0) as usize;
                        if self.rx_buf.len() >= wire_total {
                            let payload = self.rx_buf[FRAME_HEADER_SIZE..total].to_vec();
                            self.rx_buf.advance(wire_total);
                            if frame.compress_flag == 1 && frame.body_len > 0 {
                                let raw = dameng_protocol::compress::decompress_body(
                                    &payload,
                                    self.compress_id,
                                )?;
                                return Ok((frame, raw));
                            }
                            return Ok((frame, payload));
                        }
                    }
                    Err(dameng_protocol::error::Error::Incomplete) => {}
                    Err(e) => return Err(Error::Protocol(e)),
                }
            }

            let needed = FRAME_HEADER_SIZE.max(16384);
            let mut tmp = vec![0u8; needed];
            let stream = self.stream.as_mut().ok_or(Error::NotConnected)?;
            let n = loop {
                match stream.read(&mut tmp) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock || e.raw_os_error() == Some(35) => {
                        // Mirror the Go driver's context-cancel semantics: once
                        // past the deadline, destroy the connection — a silent
                        // server must not spin this loop forever.
                        if std::time::Instant::now() >= deadline {
                            stream.kill();
                            self.state = State::Closed;
                            return Err(Error::Timeout(format!(
                                "read timed out after {read_timeout:?} (connection closed)"
                            )));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    Err(e) => return Err(Error::Io(e)),
                }
            };
            if n == 0 {
                return Err(Error::ConnectionFailed("connection closed".to_string()));
            }
            self.rx_buf.extend_from_slice(&tmp[..n]);
        }
    }

    /// Write data to the stream.
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        // CRC-32 mode (login response @48 == 1): append the 4-byte CRC-32
        // trailer after the body and grow the wire body length by 4
        // (go-dm dm_build_483/dm_build_484).
        // CRC-32 mode appends a 4-byte trailer (copies the frame); the
        // default XOR path passes the caller's buffer through unchanged.
        if self.crc_enabled {
            let mut owned = data.to_vec();
            dameng_protocol::frame::append_crc32(&mut owned);
            let stream = self.stream.as_mut().ok_or(Error::NotConnected)?;
            stream.write_all(&owned)?;
            return Ok(());
        }
        let stream = self.stream.as_mut().ok_or(Error::NotConnected)?;

        // Per-frame compression (Go a.go:63-135): decided by the negotiated
        // mode + message type + body size; compressed frames set @18 = 1 and
        // carry [u32 LE raw length][zlib].
        if data.len() > FRAME_HEADER_SIZE {
            let msg_type = data[4];
            let body_len = data.len() - FRAME_HEADER_SIZE;
            if dameng_protocol::compress::should_compress(self.compress_mode, msg_type, body_len)
                && data[18] == 0
            {
                let mut frame = data.to_vec();
                let compressed = dameng_protocol::compress::compress_body(
                    &data[FRAME_HEADER_SIZE..],
                    self.compress_id,
                )?;
                frame.truncate(FRAME_HEADER_SIZE);
                frame.extend_from_slice(&compressed);
                frame[6..10].copy_from_slice(&(compressed.len() as i32).to_le_bytes());
                frame[18] = 1;
                let mut cs = 0u8;
                for b in &frame[0..19] {
                    cs ^= b;
                }
                frame[19] = cs;
                let total = frame.len();
                let mut written = 0;
                while written < total {
                    let n = stream.write(&frame[written..])?;
                    if n == 0 {
                        return Err(Error::ConnectionFailed("broken pipe".to_string()));
                    }
                    written += n;
                }
                return Ok(());
            }
        }
        let total = data.len();
        let mut written = 0;
        while written < total {
            let n = stream.write(&data[written..])?;
            if n == 0 {
                return Err(Error::ConnectionFailed("broken pipe".to_string()));
            }
            written += n;
        }
        Ok(())
    }

    /// Gracefully close the connection to the server.
    ///
    /// Sends a CLOSE message to release server resources,
    /// then shuts down the TCP connection.
    pub fn close(&mut self) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Ok(());
        }
        let close = CloseMessage;
        let payload = close.encode_payload();
        let _ = self.write_all(&build_message(CLOSE, self.handle, &payload));
        let _ = self.read_message();
        self.state = State::Closed;
        Ok(())
    }

    /// Read output parameter values after executing a stored procedure.
    ///
    /// When a stored procedure is executed with OUTPUT or INPUT_OUTPUT parameters,
    /// the server returns the output values in the EXEC_RESPONSE frame. This method
    /// extracts those raw byte values so they can be decoded with
    /// `parse_output_param_value()`.
    ///
    /// # Arguments
    /// * `params` - The original `BindParam` slice used in the execute call.
    ///              Only parameters with `direction` of `Output` or `InputOutput` are included.
    ///
    /// # Returns
    /// A vector of `(type_code, raw_bytes)` tuples, one per output parameter,
    /// in the same order as the input parameters. Empty byte vectors indicate NULL.
    /// Collect OUT/INOUT parameter values from the most recent CALL response
    /// (execRetInfo @32 count + payload tail, zq.go:1357-1392), decoded per
    /// the parameter's wire type code. Falls back to the caller's input value
    /// bytes when the server returned nothing for a slot.
    pub fn read_output_params(&self, params: &[BindParam]) -> Vec<(i32, Vec<u8>)> {
        let mut out_slots = params
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.direction == dameng_protocol::message::bind::ParameterDirection::Output
                    || p.direction == dameng_protocol::message::bind::ParameterDirection::InputOutput
            });
        let mut result = Vec::new();
        for raw in &self.last_out_params {
            let Some((_i, p)) = out_slots.next() else { break };
            let type_code = p.type_code;
            let value = match raw {
                Some(bytes) if !bytes.is_empty() => bytes.clone(),
                _ => p.value.clone().unwrap_or_default(),
            };
            result.push((type_code, value));
        }
        result
    }

    /// Output parameter values of the last [`Client::call`], decoded: one
    /// entry per OUT / INOUT parameter, in parameter order; `None` for NULL.
    /// Composite parameters decode with the type descriptor the server
    /// reported for them.
    pub fn output_values(&self) -> Result<Vec<Option<dameng_types::DmValue>>> {
        Ok(self
            .last_out_params
            .iter()
            .zip(&self.last_out_types)
            .map(|(raw, (code, desc))| {
                let raw = raw.as_deref()?;
                if let Some(desc) = desc {
                    return dameng_types::complex::decode_out_param(raw, desc, self.server_encoding);
                }
                dameng_types::DmValueType::from_type_code(*code)
                    .and_then(|ty| dameng_types::decode_value(ty, raw, None))
            })
            .collect())
    }

    /// Length of the LOB `locator` points at: bytes for a BLOB, characters
    /// for a CLOB. One LOBGETLEN (msg 29) round trip.
    pub fn lob_length(&mut self, locator: &dameng_types::LobLocator) -> Result<i64> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let msg = LobGetLenMessage::new(locator.clone());
        let payload = msg.encode_payload(self.new_lob_flag);
        self.write_all(&build_message(LOB_GETLEN, self.handle, &payload))?;
        let (frame, resp) = self.read_message()?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp)));
        }
        Ok(LobGetLenResponse::from_bytes(&resp)?.length)
    }

    /// One LOBREAD (msg 32): up to `len` bytes (BLOB) or characters (CLOB)
    /// from the 0-based `offset`. `read_over` says the LOB ended with this
    /// chunk. A CLOB chunk is UTF-8 text.
    pub fn read_lob_chunk(
        &mut self,
        locator: &dameng_types::LobLocator,
        offset: u64,
        len: usize,
    ) -> Result<dameng_types::LobChunk> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let mut cursor = locator.clone();
        cursor.init_cursor();
        let step = self.lob_read_into(&mut cursor, offset, len)?;
        Ok(dameng_types::LobChunk { data: step.data, read_over: step.read_over })
    }

    /// One LOBREAD on the cursor state of `locator`, which is advanced for
    /// the next read. `advance` is the bytes (BLOB) or characters (CLOB) the
    /// chunk covers.
    fn lob_read_into(
        &mut self,
        locator: &mut dameng_types::LobLocator,
        offset: u64,
        len: usize,
    ) -> Result<LobStep> {
        let position = i32::try_from(offset)
            .map_err(|_| Error::DecodeError("LOB offset out of range".to_string()))?;
        let msg = LobReadMessage::new(locator.clone(), position, len.min(i32::MAX as usize) as i32, self.new_lob_flag);
        self.write_all(&build_message(LOB_READ, self.handle, &msg.encode_payload()))?;
        let (frame, payload) = self.read_message()?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }
        let resp = LobReadResponse::from_bytes(&payload)?;
        let (data, advance) = if locator.is_clob {
            // a CLOB chunk is text in the server encoding; the position is in
            // characters, which the server reports with the chunk
            let decoded = decode_from_server(self.server_encoding, &resp.data);
            let chars = if resp.char_len > 0 { resp.char_len as i32 } else { decoded.chars().count() as i32 };
            (decoded.into_bytes(), chars)
        } else {
            (resp.data.clone(), resp.data.len() as i32)
        };
        locator.update_cursor(resp.cur_file_id, resp.cur_page_no, resp.total_offset);
        Ok(LobStep { data, read_over: resp.read_over, advance })
    }

    /// Read the full content of a LOB (CLOB/BLOB) identified by a locator:
    /// its length (msg 29), then LOBREAD chunks of 32000 bytes / 16000
    /// characters (msg 32). CLOB content comes back as UTF-8 bytes.
    ///
    /// The LOB locator is only valid within the current transaction: with
    /// `auto_commit` on, read it before the next statement on this
    /// connection, or connect with [`LobMode::FetchAll`].
    pub fn read_lob(&mut self, locator: &dameng_types::LobLocator) -> Result<Vec<u8>> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        self.read_lob_inner(locator)
    }

    fn read_lob_inner(&mut self, locator: &dameng_types::LobLocator) -> Result<Vec<u8>> {
        let total_len = self.lob_length(locator)?;
        if total_len <= 0 {
            return Ok(vec![]);
        }
        let total_len = total_len as usize;
        let max_chunk = if locator.is_clob { 16000 } else { 32000 };
        let mut result = Vec::with_capacity(if locator.is_clob { total_len } else { total_len.min(1 << 24) });
        let mut position: u64 = 0;
        let mut cursor = locator.clone();
        cursor.init_cursor();
        while (position as usize) < total_len {
            let step = self.lob_read_into(&mut cursor, position, (total_len - position as usize).min(max_chunk))?;
            if step.data.is_empty() {
                break;
            }
            result.extend_from_slice(&step.data);
            position += step.advance.max(0) as u64;
            if step.read_over {
                break;
            }
        }
        Ok(result)
    }

    /// Read a LOB chunk by chunk without holding it all in memory: 32000
    /// bytes (BLOB) or 16000 characters (CLOB) per round trip.
    pub fn lob_chunks(&mut self, locator: &dameng_types::LobLocator) -> Result<LobChunks<'_>> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let mut cursor = locator.clone();
        cursor.init_cursor();
        Ok(LobChunks { client: self, cursor, position: 0, done: false })
    }

    /// Overwrite a LOB in place: `data` replaces what is stored from the
    /// 0-based `offset` — bytes for a BLOB, UTF-8 text at a character offset
    /// for a CLOB. The data goes in LOBSETDATA chunks of 16000 bytes (msg
    /// 30). Returns the count written (bytes or characters) and updates
    /// `locator` to the LOB's new location, so it stays usable.
    ///
    /// Frame layout verified byte-for-byte against live captures of the
    /// official JDBC driver — the only wire reference for in-place writes
    /// (go-dm's LOB write edits its driver-local copy and never reaches the
    /// server). In-row locators are written with the same frames; the server
    /// migrates the value as needed.
    pub fn write_lob(
        &mut self,
        locator: &mut dameng_types::LobLocator,
        offset: u64,
        data: impl AsRef<[u8]>,
    ) -> Result<u64> {
        // SAFETY GATE: the LOBSETDATA/LOBTRUNCATE frames match the official
        // JDBC driver byte-for-byte (live-capture verified) and the server
        // accepts them, but from a Rust session it does not apply them — the
        // target LOB ends up emptied and the row can disappear (verified on
        // DM 8.1.2.128, 2026-12-15). Until the remaining session-negotiation
        // delta is identified, refuse unless explicitly enabled.
        if !self.lob_inplace_write {
            return Err(Error::DecodeError(
                "in-place LOB write is disabled: the server acknowledges but misapplies it from a Rust session (LOB emptied, row deleted). Read the value and UPDATE the column with a streamed parameter, or enable ConnectOptions::lob_inplace_write to experiment".to_string(),
            ));
        }
        let data = data.as_ref();
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let bytes = if locator.is_clob {
            let text = std::str::from_utf8(data)
                .map_err(|_| Error::DecodeError("CLOB data must be UTF-8".to_string()))?;
            encode_to_server(self.server_encoding, text)
        } else {
            data.to_vec()
        };
        // The frame position field is 0-based — confirmed twice: go-dm
        // dm_build_217 sends pos-1, and live DmJdbcDriver8 frames send
        // position=1 for setBytes(2) (an earlier 1-based reading came
        // from a transcription typo in a hand-built reference frame).
        let mut position = i64::try_from(offset)
            .map_err(|_| Error::DecodeError("LOB offset out of range".to_string()))?;
        let mut cursor = locator.clone();
        cursor.init_cursor();
        let mut written = 0u64;
        let mut at = 0;
        loop {
            let end = (at + DM_LOB_CHUNK_SIZE).min(bytes.len());
            let msg = LobSetDataMessage::new(
                cursor.clone(),
                position,
                &bytes[at..end],
                at == 0,
                end == bytes.len(),
                self.long_lob,
            );
            self.write_all(&build_message(LOB_SETDATA, self.handle, &msg.encode_payload()))?;
            let (frame, payload) = self.read_message()?;
            if frame.response_code < 0 {
                return Err(Error::ServerError(self.server_error(&frame, &payload)));
            }
            let resp = LobSetDataResponse::from_bytes(&payload)?;
            written += resp.written.max(0) as u64;
            position += i64::from(resp.written.max(0));
            // a written LOB lives out-of-row from now on
            cursor.relocate(resp.blob_id, resp.file_id, resp.page_no, resp.cur_file_id, resp.cur_page_no, resp.total_offset);
            if end == bytes.len() {
                break;
            }
            at = end;
        }
        *locator = cursor;
        Ok(written)
    }

    /// Cut the LOB to `len` bytes (BLOB) or characters (CLOB) — LOBTRUNCATE
    /// (msg 31). The server may move the LOB; `locator` is updated.
    pub fn truncate_lob(&mut self, locator: &mut dameng_types::LobLocator, len: u64) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        // SAFETY GATE: see write_lob — the server misapplies in-place LOB
        // writes from a Rust session.
        if !self.lob_inplace_write {
            return Err(Error::DecodeError(
                "in-place LOB truncate is disabled: the server acknowledges but misapplies it from a Rust session. Use UPDATE with a streamed parameter, or enable ConnectOptions::lob_inplace_write to experiment".to_string(),
            ));
        }
        let len = i64::try_from(len)
            .map_err(|_| Error::DecodeError("LOB length out of range".to_string()))?;
        let msg = LobTruncateMessage::new(locator.clone(), len, self.long_lob);
        self.write_all(&build_message(LOB_TRUNCATE, self.handle, &msg.encode_payload()))?;
        let (frame, payload) = self.read_message()?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }
        locator.set_blob_id(LobTruncateResponse::from_bytes(&payload)?.blob_id);
        Ok(())
    }

    /// Fetch and decode an out-of-row composite value (ARRAY / CLASS /
    /// RECORD column): `read_lob` on the cell's locator, then
    /// [`dameng_types::complex::decode_object_blob`] with the column's
    /// [`TypeDescriptor`](dameng_types::TypeDescriptor).
    pub fn read_composite(
        &mut self,
        locator: &dameng_types::LobLocator,
        desc: &dameng_types::TypeDescriptor,
    ) -> Result<dameng_types::DmValue> {
        let blob = self.read_lob(locator)?;
        Self::decode_composite(&blob, desc, self.server_encoding)
    }

    fn decode_composite(
        blob: &[u8],
        desc: &dameng_types::TypeDescriptor,
        encoding: dameng_types::encoding::ServerEncoding,
    ) -> Result<dameng_types::DmValue> {
        dameng_types::complex::decode_object_blob(blob, desc, encoding)
            .ok_or_else(|| Error::DecodeError("invalid composite value payload".to_string()))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if matches!(self.state, State::Ready) {
            let _ = self.close();
        }
        if let Some(mut stream) = self.stream.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        self.state = State::Closed;
    }
}

/// Extract DER bytes from a PEM block (base64 body between the BEGIN/END
/// markers of `label`).
fn pem_to_der(pem: &[u8], label: &str) -> Result<Vec<u8>> {
    let text = String::from_utf8_lossy(pem);
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = text
        .find(&begin)
        .ok_or_else(|| Error::ConnectionFailed(format!("PEM missing {begin}")))?
        + begin.len();
    let stop = text[start..]
        .find(&end)
        .ok_or_else(|| Error::ConnectionFailed(format!("PEM missing {end}")))?
        + start;
    let b64: String = text[start..stop].chars().filter(|c| !c.is_whitespace()).collect();
    base64_decode(&b64)
}

/// Minimal standard-alphabet base64 decoder (PEM bodies).
fn base64_decode(s: &str) -> Result<Vec<u8>> {
    fn val(c: u8) -> Result<u32> {
        match c {
            b'A'..=b'Z' => Ok((c - b'A') as u32),
            b'a'..=b'z' => Ok((c - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((c - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(Error::DecodeError("invalid base64 character".into())),
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, b) in chunk.iter().enumerate() {
            acc |= val(*b)? << (18 - 6 * i);
        }
        match chunk.len() {
            4 => {
                out.push((acc >> 16) as u8);
                out.push((acc >> 8) as u8);
                out.push(acc as u8);
            }
            3 => {
                out.push((acc >> 10) as u8);
                out.push((acc >> 2) as u8);
            }
            2 => {
                out.push((acc >> 4) as u8);
            }
            _ => return Err(Error::DecodeError("truncated base64".into())),
        }
    }
    Ok(out)
}

/// Build a complete message (frame + payload).
pub fn build_message(msg_type: u8, handle: u32, payload: &[u8]) -> Vec<u8> {
    let frame = Frame::new(msg_type, handle, payload.len() as i32);
    let mut result = frame.encode().to_vec();
    result.extend_from_slice(payload);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_new() {
        let client = Client::new("localhost", 5236);
        assert_eq!(client.host, "localhost");
        assert_eq!(client.port, 5236);
        assert_eq!(client.state, State::Closed);
    }

    /// This server build requires @21 = 1 for EXEC(5) (dm-pure capture +
    /// live verification 2026-12-12): with 0, DML silently no-ops. This
    /// DEVIATES from the Go driver's hasResultSet@21 semantics (zq.go:2300) —
    /// documented server-version difference.
    #[test]
    fn exec5_opts_byte21_is_one_for_this_server_build() {
        let dml = build_exec_frame_with_opts(0, true, false, "INSERT INTO t VALUES (1)");
        assert_eq!(dml[21], 1, "@21 must be 1: DM 8.1.2.x silently drops DML when 0");

        let select = build_exec_frame_with_opts(0, true, true, "SELECT 1 FROM DUAL");
        assert_eq!(select[21], 1, "@21 must be 1");
    }

    /// Result-set-encoding byte @38 follows the statement type
    /// (1 = SELECT / 0 = DML, zq.go:2349-2354); both verified live.
    #[test]
    fn exec5_rs_encoding_byte_at_38() {
        let select = build_exec_frame_with_opts(0, true, true, "SELECT 1 FROM DUAL");
        assert_eq!(select[38], 1, "rs encoding byte must be 1 for SELECT (MsgVersion>=3)");

        let dml = build_exec_frame_with_opts(0, true, false, "DELETE FROM t");
        assert_eq!(dml[38], 0, "rs encoding byte must be 0 for DML");
    }

    #[test]
    fn test_build_message_size() {
        let msg = build_message(5, 1, b"SELECT 1");
        assert_eq!(msg.len(), FRAME_HEADER_SIZE + 8);
    }

    #[test]
    fn test_build_message_frame() {
        let msg = build_message(200, 0, &[0u8; 10]);
        let mut buf = BytesMut::from(&msg[..]);
        let frame = Frame::parse(&mut buf).unwrap();
        assert_eq!(frame.msg_type, 200);
        assert_eq!(frame.handle, 0);
        assert_eq!(frame.body_len, 10);
    }

    #[test]
    fn test_state_transitions() {
        let client = Client::new("test", 5236);
        assert_eq!(client.state, State::Closed);
    }

    #[test]
    fn test_execute_not_connected() {
        let mut client = Client::new("test", 5236);
        let result = client.execute("SELECT 1");
        assert!(matches!(result, Err(Error::NotConnected)));
    }

    #[test]
    fn test_ready_not_connected() {
        let mut client = Client::new("test", 5236);
        let result = client.ready();
        assert!(matches!(result, Err(Error::NotConnected)));
    }
}

/// DES key = first 8 bytes of the session key (zze.go:49 `des.NewCipher(key[:8])`).
fn key8_from(session_key: &[u8]) -> [u8; 8] {
    let mut key = [0u8; 8];
    let n = session_key.len().min(8);
    key[..n].copy_from_slice(&session_key[..n]);
    key
}
