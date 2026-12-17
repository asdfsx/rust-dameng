//! Async client for connecting to Dameng database using tokio.

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::BytesMut;
use bytes::Buf;
use dameng_protocol::error::server_code;
use dameng_protocol::frame::{Frame, FRAME_HEADER_SIZE};
use dameng_protocol::ServerError;
use dameng_protocol::message::*;
use dameng_types::encoding::{decode_from_server, encode_to_server, ServerEncoding};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_native_tls::{TlsConnector, TlsStream as TokioTlsStream};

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

/// Chunk-by-chunk reader over a LOB, created with [`Client::lob_reader`].
/// Holding it borrows the connection; drop it to use the connection again.
/// Streaming result set: rows are delivered one at a time; each further
/// batch is FETCHed only when the caller walks past the current one (go-dm
/// `Rows.Next` semantics). Borrowing pattern — the stream holds `&mut
/// Client` (see [`Client::query_stream`]).
///
/// Rows honour the connect options (`columnNameCase`, `clobToBytes`,
/// `max_rows`).
pub struct QueryStream<'a> {
    client: &'a mut Client,
    rs: ResultSet,
    stmt_id: u32,
    /// Index of the next row to deliver.
    pos: usize,
    /// Server has no more rows (the cursor is drained).
    exhausted: bool,
    delivered: u64,
}

impl<'a> QueryStream<'a> {
    fn new(client: &'a mut Client, rs: ResultSet, stmt_id: u32) -> Self {
        Self { client, rs, stmt_id, pos: 0, exhausted: false, delivered: 0 }
    }

    /// Result-set column metadata (post `columnNameCase`).
    pub fn columns(&self) -> &[dameng_protocol::Column] {
        &self.rs.columns
    }

    /// Deliver the next row, FETCHing a new batch when the current one is
    /// exhausted. `Ok(None)` = the result set is fully drained.
    pub async fn next(&mut self) -> Result<Option<Row>> {
        if self.client.max_rows > 0 && self.delivered >= self.client.max_rows as u64 {
            self.finish().await?;
            return Ok(None);
        }
        if self.pos < self.rs.rows.len() {
            let row = self.rs.rows[self.pos].clone();
            self.pos += 1;
            self.delivered += 1;
            return Ok(Some(row));
        }
        if self.exhausted {
            return Ok(None);
        }
        // Walked past the current batch: FETCH the next one. A statement
        // whose result fit in the inline batch was freed by the server right
        // after the EXEC response — its FETCH answers -2002 "unprepared",
        // which means complete (the materializing path treats it the same).
        let before = self.rs.rows.len();
        match self
            .client
            .fetch_more_inner(&mut self.rs, before, 0)
            .await
        {
            Ok(_) => {}
            Err(Error::ServerError(se))
                if se.code == server_code::STATEMENT_NOT_PREPARED
                    || se.code == server_code::RESULT_SET_END =>
            {
                self.exhausted = true;
            }
            Err(e) => {
                let _ = self.client.free_statement_inner(self.stmt_id).await;
                return Err(e);
            }
        }
        if self.rs.rows.len() == before {
            self.exhausted = true;
        }
        for row in &mut self.rs.rows[before..] {
            row.clob_as_bytes = self.client.clob_to_bytes;
        }
        if self.exhausted {
            self.finish().await?;
            return Ok(None);
        }
        if self.pos < self.rs.rows.len() {
            let row = self.rs.rows[self.pos].clone();
            self.pos += 1;
            self.delivered += 1;
            Ok(Some(row))
        } else {
            self.exhausted = true;
            self.finish().await?;
            Ok(None)
        }
    }

    /// Statement lifecycle on drain: pool (or mark for multi-result sets),
    /// mirroring the materializing path.
    async fn finish(&mut self) -> Result<()> {
        self.exhausted = true;
        self.rs.more_results = self.client.more_results_pending;
        if self.rs.more_results {
            self.client.multi_stmt = Some(self.stmt_id);
        } else {
            self.client.pooled_stmt = Some(self.stmt_id);
        }
        Ok(())
    }
}

impl Drop for QueryStream<'_> {
    fn drop(&mut self) {
        // No I/O in drop (async): exhausted streams were already pooled by
        // `next`; abandoned mid-stream cursors are marked for the deferred
        // `abandon_multi_results` on the client's next use.
        if self.exhausted {
            self.client.pooled_stmt = Some(self.stmt_id);
        } else {
            self.client.multi_stmt = Some(self.stmt_id);
        }
    }
}

pub struct LobReader<'a> {
    client: &'a mut Client,
    cursor: dameng_types::LobLocator,
    position: u64,
    done: bool,
}

impl LobReader<'_> {
    /// Read the next chunk: 32000 bytes for a BLOB, 16000 characters (as
    /// UTF-8) for a CLOB. `None` once the LOB is exhausted.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        let len = if self.cursor.is_clob { 16000 } else { 32000 };
        let step = self.client.lob_read_into(&mut self.cursor, self.position, len).await?;
        self.position += step.advance.max(0) as u64;
        if step.data.is_empty() || step.read_over {
            self.done = true;
        }
        Ok(if step.data.is_empty() { None } else { Some(step.data) })
    }
}

/// One LOBREAD step: the chunk and how far the LOB position moved.
struct LobStep {
    data: Vec<u8>,
    read_over: bool,
    advance: i32,
}

/// Convert a `ToDmValue` reference into a `BindParam` suitable for the DM protocol.
fn to_bind_param(value: &dyn dameng_types::ToDmValue) -> dameng_protocol::message::BindParam {
    let dm_value = value.to_dm_value();
    match dm_value {
        dameng_types::DmValue::Int(i) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "INT".to_string(),
            type_code: 7,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(i.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::BigInt(i) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "BIGINT".to_string(),
            type_code: 8,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(i.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::SmallInt(i) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "SMALLINT".to_string(),
            type_code: 6,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(i.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::TinyInt(i) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "TINYINT".to_string(),
            type_code: 5,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(i.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::Float(f) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "REAL".to_string(),
            type_code: 10,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(f.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::Double(d) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "DOUBLE".to_string(),
            type_code: 11,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(d.to_le_bytes().to_vec()),
        },
        dameng_types::DmValue::Text(s) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "VARCHAR".to_string(),
            type_code: 2,
            precision: s.len() as i32,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(s.into_bytes()),
        },
        dameng_types::DmValue::Bytea(b) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "VARBINARY".to_string(),
            type_code: 18,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(b),
        },
        dameng_types::DmValue::Boolean(b) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "BIT".to_string(),
            type_code: 3,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(vec![if b { 1 } else { 0 }]),
        },
        dameng_types::DmValue::Null => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "INT".to_string(),
            type_code: 7,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: None,
        },
        dameng_types::DmValue::Decimal(d) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "DECIMAL".to_string(),
            type_code: 9,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(d.to_string().into_bytes()),
        },
        dameng_types::DmValue::LobLocator(loc) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: Some(dameng_types::DmValue::LobLocator(loc)),
            form: ValueForm::Plain,
            type_name: String::new(),
            type_code: 0,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: None,
        },
        // composites are serialized against the server's parameter descriptor
        dameng_types::DmValue::Array { .. } | dameng_types::DmValue::Struct { .. } => {
            dameng_protocol::message::BindParam {
                descriptor: None,
                deferred: Some(dm_value),
                form: ValueForm::Plain,
                type_name: String::new(),
                type_code: 0,
                precision: 0,
                scale: 0,
                direction: dameng_protocol::message::ParameterDirection::Input,
                value: None,
            }
        }
        dameng_types::DmValue::Date(d) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "DATE".to_string(),
            type_code: 14,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(d.format("%Y-%m-%d").to_string().into_bytes()),
        },
        dameng_types::DmValue::Time(t) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "TIME".to_string(),
            type_code: 15,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(t.format("%H:%M:%S").to_string().into_bytes()),
        },
        dameng_types::DmValue::Timestamp(ts) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "TIMESTAMP".to_string(),
            type_code: 16,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(ts.format("%Y-%m-%d %H:%M:%S").to_string().into_bytes()),
        },
        dameng_types::DmValue::Decimal(dec) => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "DECIMAL".to_string(),
            type_code: 9,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: Some(dec.to_string().into_bytes()),
        },
        _ => dameng_protocol::message::BindParam {
            descriptor: None,
            deferred: None,
            form: ValueForm::Plain,
            type_name: "INT".to_string(),
            type_code: 7,
            precision: 0,
            scale: 0,
            direction: dameng_protocol::message::ParameterDirection::Input,
            value: None,
        },
    }
}
use dameng_protocol::Row;

/// Guard for every wire-touching operation on `Client`.
///
/// A tokio future dropped before it completes (`timeout!`, `select!`, task
/// abort) leaves the frame stream mid-response and `in_flight` set. The next
/// public operation then fails fast and destroys the connection instead of
/// reading leftover frames, and the pool never hands the connection out
/// again. Internal code must call the unguarded `*_inner` functions — the
/// flag is only meaningful at the public boundary, where a set flag can
/// only mean "a previous operation was dropped".
macro_rules! wire_op {
    ($self:ident, $body:expr) => {{
        if let Err(e) = $self.check_abandoned().await {
            return Err(e);
        }
        $self.in_flight = true;
        let r = $body;
        $self.in_flight = false;
        r
    }};
}

/// A stream that can be either plain TCP or TLS-wrapped.
enum Stream {
    Tcp(TcpStream),
    Tls(TokioTlsStream<TcpStream>),
}

impl Stream {
    /// Force-close the socket so any blocked read fails immediately
    /// (mirrors the Go driver's context-cancel → connection destruction).
    async fn kill(&mut self) {
        match self {
            Stream::Tcp(s) => {
                use tokio::io::AsyncWriteExt;
                let _ = s.shutdown().await;
            }
            Stream::Tls(s) => {
                use tokio::io::AsyncWriteExt;
                let _ = s.shutdown().await;
            }
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Connected,
    Authenticating,
    Ready,
    Closed,
}

pub struct Client {
    stream: Option<Stream>,
    state: State,
    host: String,
    port: u16,
    handle: u32,
    /// Persistent receive buffer: frames may arrive back-to-back in one TCP
    /// read — the trailing bytes of the next frame must survive between
    /// read_message calls or the frame stream desyncs.
    rx_buf: BytesMut,
    challenge: Vec<u8>,
    pub(crate) auto_commit: bool,
    /// Where result-set LOB cells are (see [`dameng_types::LobMode`]).
    pub lob_mode: dameng_types::LobMode,
    /// Server encoding (1=UTF-8, 2=GB18030).
    pub server_encoding: ServerEncoding,
    /// Whether the server supports the extended LOB format (NewLobFlag).
    new_lob_flag: bool,
    /// Transaction isolation level.
    pub isolation_level: dameng_protocol::message::isolation::IsolationLevel,
    /// True while a user transaction is open (after begin(), before
    /// commit/rollback) — pool release uses it to reset the session.
    pub(crate) in_trx: bool,
    /// Per-operation read deadline (Go context-cancel semantics: expiry kills
    /// the connection).
    pub read_timeout: std::time::Duration,
    /// Auto-increment/identity value from the most recent INSERT.
    pub last_insert_id: i64,
    /// Database timezone offset in minutes (LOGIN_RESPONSE header @40).
    pub db_timezone: i16,
    /// Negotiated protocol version (STARTUP_RESPONSE @48) — 8.1.2.x = 6.
    pub server_msg_version: u16,
    /// Server checksum mode (STARTUP_RESPONSE @45): 0 = XOR, 1 = CRC-32.
    pub server_crc_mode: u8,
    /// OUT-parameter raw values from the most recent CALL (header @32).
    pub(crate) last_out_params: Vec<Option<Vec<u8>>>,
    /// Type code and composite descriptor of each OUT / INOUT parameter of
    /// the last `call`, in the order `last_out_params` answers them.
    last_out_types: Vec<(i32, Option<dameng_types::TypeDescriptor>)>,
    /// Reusable direct-execute statement handle (go-dm stmtPool): allocated
    /// once, then reused by every direct query — saves the allocate/free
    /// round trips per query (2 of 4 frames/query with per-query allocation).
    pub(crate) pooled_stmt: Option<u32>,
    /// Statement with result sets not yet consumed (`ResultSet::more_results`):
    /// kept busy until `next_result_set` drains it or the next statement
    /// abandons it.
    pub(crate) multi_stmt: Option<u32>,
    /// The last response frame announced further result sets (-7036).
    pub(crate) more_results_pending: bool,
    /// True between the start and the end of a public wire operation (see
    /// `wire_op!`). Observed set at the start of an operation, it means a
    /// previous future was dropped mid-flight and the connection must be
    /// discarded.
    pub(crate) in_flight: bool,
    /// Per-row affected counts from the most recent batch execution.
    pub last_update_counts: Vec<i64>,
    /// Set by pool release when the connection was returned with an open
    /// transaction; Pool::get() rolls back + restores auto-commit on checkout.
    pub(crate) needs_reset: bool,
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
    pub(crate) app_name: Option<String>,
    pub(crate) os_name: Option<String>,
    pub(crate) session_timeout: i32,
    /// CRC-32 frame checksum mode — negotiated by the login response header
    /// (@48 == 1; go-dm zq.go:2831). Off on servers that don't enable it.
    pub(crate) crc_enabled: bool,
    /// Long-LOB addressing (LOB_SETDATA/LOBTRUNCATE field widths). Selected
    /// by the login negotiation; the JDBC driver always declares it (see
    /// `longLobFlag`), go-dm's default sessions use the short variant.
    pub(crate) long_lob: bool,
    /// Prepared-statement cache: SQL → allocated statement id
    /// (official-driver pstmtPool model, go-dm m.go:105-112, u.go:538-616).
    pub(crate) pstmt_cache:
        std::collections::HashMap<String, (u32, dameng_protocol::message::exec::PrepareMeta)>,
    /// LRU order for [`Client::pstmt_cache`] (front = least recent).
    pub(crate) pstmt_order: std::collections::VecDeque<String>,
}

impl Client {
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
            server_encoding: ServerEncoding::Gb18030,
            // extended LOB format, as go-dm always logs in with (m.go NewLobFlag = true)
            new_lob_flag: true,
            isolation_level: dameng_protocol::message::isolation::IsolationLevel::ReadCommitted,
            last_insert_id: 0,
            db_timezone: 0,
            last_out_params: Vec::new(),
            last_out_types: Vec::new(),
            pooled_stmt: None,
            multi_stmt: None,
            more_results_pending: false,
            in_flight: false,
            server_msg_version: 0,
            server_crc_mode: 0,
            last_update_counts: Vec::new(),
            in_trx: false,
            needs_reset: false,
            read_timeout: std::time::Duration::from_secs(30),
            compress_mode: dameng_protocol::compress::CompressMode::Off,
            compress_id: dameng_protocol::compress::CompressId::Zlib,
            ssl_path: None,
            ssl_pwd: None,
            login_encrypt: false,
            long_lob: true,
            lob_inplace_write: false,
            column_name_case: crate::config::ColumnNameCase::Natural,
            clob_to_bytes: false,
            max_rows: 0,
            compatible_mode: 0,
            app_name: None,
            os_name: None,
            session_timeout: 0,
            crc_enabled: false,
            pstmt_cache: std::collections::HashMap::new(),
            pstmt_order: std::collections::VecDeque::new(),
        }
    }

    /// Fail fast and destroy the connection when a previous operation was
    /// dropped mid-flight: the frame stream is in an undefined state and
    /// cannot be resynchronized (same policy as the Go driver's context
    /// cancel — the connection is closed, never reused).
    /// The error carried by a response frame with a failing `response_code`
    /// (code + text decoded with the session encoding).
    fn server_error(&self, frame: &Frame, payload: &[u8]) -> ServerError {
        ServerError::from_frame(frame.response_code, payload, self.server_encoding)
    }

    /// Whether the connection is gone (never established, closed, timed out
    /// or failed on the network) and must not be used again.
    pub(crate) fn is_closed(&self) -> bool {
        matches!(self.state, State::Closed)
    }

    async fn check_abandoned(&mut self) -> Result<()> {
        if !self.in_flight {
            return Ok(());
        }
        if let Some(s) = self.stream.as_mut() {
            s.kill().await;
        }
        self.state = State::Closed;
        self.in_flight = false;
        Err(Error::ConnectionFailed(
            "previous operation was cancelled mid-flight; connection discarded".to_string(),
        ))
    }

    pub async fn connect(&mut self, username: &str, password: &str) -> Result<()> {
        self.connect_stream(false, username).await?;
        self.authenticate(username, password).await
    }

    /// Connect with SSL/TLS.
    pub async fn connect_ssl(&mut self, username: &str, password: &str) -> Result<()> {
        self.connect_stream(true, username).await?;
        self.authenticate(username, password).await
    }

    /// Establish the underlying TCP or TLS stream.
    async fn connect_stream(&mut self, use_ssl: bool, username: &str) -> Result<()> {
        let addr = format!("{}:{}", self.host, self.port);
        let stream = TcpStream::connect(&addr).await?;
        stream.set_nodelay(true)?;

        if use_ssl {
            let mut builder = native_tls::TlsConnector::builder();
            if let Some(path) = &self.ssl_path {
                let identity = Self::load_ssl_identity(path, username, &self.ssl_pwd)?;
                builder.identity(identity);
            }
            let native_connector = builder
                .build()
                .map_err(|e| Error::ConnectionFailed(format!("TLS init failed: {}", e)))?;
            let connector = TlsConnector::from(native_connector);
            let tls_stream = connector
                .connect(&self.host, stream)
                .await
                .map_err(|e| Error::ConnectionFailed(format!("TLS handshake failed: {}", e)))?;
            self.stream = Some(Stream::Tls(tls_stream));
        } else {
            self.stream = Some(Stream::Tcp(stream));
        }
        Ok(())
    }

    /// Load a client identity for SSL per the DM path convention
    /// (Go zzi.go:30-37): `<ssl_path>/<user>/client-cert.pem` +
    /// `client-key.pem`, falling back to `<ssl_path>/client-cert.pem` +
    /// `client-key.pem` when the per-user directory is absent. A `.p12` /
    /// `.pfx` file path is loaded directly as a PKCS#12 identity (password
    /// from `ssl_pwd`).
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
    async fn authenticate(&mut self, username: &str, password: &str) -> Result<()> {
        let keypair = if self.login_encrypt {
            Some(dameng_protocol::security::new_client_keypair()?)
        } else {
            None
        };
        self.send_startup(keypair.as_ref().map(|kp| kp.public)).await?;
        let (resp, payload, startup_encoding) = self.read_startup_response().await?;
        self.challenge = resp.challenge.to_vec();
        self.state = State::Authenticating;

        let session_key =
            match (keypair.as_ref(), StartupResponse::parse_server_dh_key(&payload)) {
                (Some(kp), Some(server_y)) => {
                    Some(dameng_protocol::security::compute_session_key(&server_y, &kp.private)?)
                }
                _ => None,
            };

        self.send_login(username, password, session_key.clone()).await?;
        let (login_resp, area) = self.read_login_response().await?;
        // CRC-32 negotiation: login response header @48 == 1 enables the
        // 4-byte CRC-32 frame trailer for every following frame
        // (go-dm zq.go:2831 reads the same field).
        self.crc_enabled = u32::from_le_bytes(area[28..32].try_into().unwrap()) == 1;
        // Session encoding comes from the STARTUP response, not the login one.
        self.server_encoding = startup_encoding;
        self.db_timezone = login_resp.db_timezone;
        // Session handle for every subsequent frame (EXEC/BIND/FETCH route by
        // it; leaving it 0 makes FETCH fail with -2002 "unprepared").
        self.handle = login_resp.session_id;
        // The server numbers statements from 0 — but FETCH cannot route
        // statement 0 (frame handle 0 = "no statement" → -2002). Burn one
        // allocation so every real statement gets a non-zero id.
        match self.allocate_statement_inner().await {
            Ok(id) => log::info!("warmup statement allocated: {}", id),
            Err(e) => log::warn!("warmup allocation failed: {}", e),
        }
        // Success = non-negative response_code (checked in
        // read_login_response). The LOGIN_RESPONSE echoes the authenticated
        // username only for plaintext logins; encrypted-login responses
        // omit it, so username presence must NOT decide the verdict.
        self.state = State::Ready;
        log::info!("Connected to Dameng as {} on {}", username, login_resp.server_name);
        Ok(())
    }

    /// Connect using a ConnectOptions configuration struct (async).
    pub async fn connect_with(opts: &crate::config::ConnectOptions) -> Result<Self> {
        // EP failover (go-dm EP 组): try each endpoint in DSN order; the
        // first successful login wins.
        let hosts = if opts.hosts.len() > 1 {
            opts.hosts.as_slice()
        } else {
            &[(opts.host.clone(), opts.port)]
        };
        let mut last_err: Option<crate::error::Error> = None;
        for (host, port) in hosts {
            let mut client = match Self::new(host, *port) {
                c => c,
            };
            client.auto_commit = opts.auto_commit;
        client.lob_mode = opts.lob_mode;
        client.isolation_level = opts.isolation_level;
        client.compress_mode = opts.compress;
        client.ssl_path = opts.ssl_path.clone();
        client.ssl_pwd = opts.ssl_pwd.clone();
        client.login_encrypt = opts.login_encrypt;
        client.long_lob = true; // JDBC long-LOB addressing (frames verified against DmJdbcDriver8)
        client.lob_inplace_write = opts.lob_inplace_write;
        client.column_name_case = opts.column_name_case;
        client.clob_to_bytes = opts.clob_to_bytes;
        client.max_rows = opts.max_rows;
        client.compatible_mode = opts.compatible_mode;
        client.app_name = opts.app_name.clone();
        client.os_name = opts.os_name.clone();
        client.session_timeout = opts.session_timeout;
        client.read_timeout = opts.read_timeout;

            let last_host = host.clone();
            let _ = last_host;
            let attempt = if opts.ssl {
                client.connect_ssl(&opts.username, &opts.password).await
            } else {
                client.connect(&opts.username, &opts.password).await
            };
            match attempt {
                Ok(()) => {
                    // Session default schema (`schema` connect option). DM has
                    // no login-body field for it; the official JDBC driver
                    // implements setSchema by executing SET SCHEMA, so run it
                    // once per session after a successful login. Unqualified
                    // SQL then resolves against this schema for the whole
                    // connection lifetime (verified against DM 8.1.2.128:
                    // two same-named tables in distinct schemas resolve
                    // correctly through the pool's connect_with paths).
                    if let Some(schema) = opts.schema.as_deref() {
                        if !schema.is_empty() {
                            if !schema
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '#')
                            {
                                return Err(crate::error::Error::ConfigError(format!(
                                    "invalid schema name {schema:?}: only ASCII letters, digits, '_', '$', '#' are allowed"
                                )));
                            }
                            client.execute(&format!("SET SCHEMA {schema}")).await?;
                        }
                    }
                    return Ok(client);
                }
                Err(e) => {
                    last_err = Some(e);
                    // next endpoint
                }
            }
        }
        Err(last_err.unwrap_or_else(|| crate::error::Error::ConnectionFailed(
            "no endpoints configured".to_string(),
        )))
    }

    /// Connect using a DSN string (async).
    ///
    /// DSN format: `dm://username:password@host:port/schema?param1=value1&param2=value2`
    pub async fn connect_from_dsn(dsn: &str) -> Result<Self> {
        let opts = crate::config::ConnectOptions::from_dsn(dsn)?;
        Self::connect_with(&opts).await
    }

    async fn send_startup(&mut self, dh_public: Option<[u8; 64]>) -> Result<()> {
        let mut msg = StartupMessage::new();
        if let Some(y) = dh_public {
            msg = msg.with_dh_public(&y);
        }
        let frame_data = msg.encode_frame(self.compress_mode, self.login_encrypt);
        self.write_all(&frame_data).await?;
        Ok(())
    }

    async fn read_startup_response(&mut self) -> Result<(StartupResponse, Vec<u8>, ServerEncoding)> {
        let (frame, payload) = self.read_message().await?;
        if frame.msg_type != STARTUP_RESPONSE && frame.msg_type != ACK {
            return Err(Error::ConnectionFailed(format!(
                "expected STARTUP_RESPONSE or ACK got msg_type={}",
                frame.msg_type
            )));
        }
        let resp = StartupResponse::from_wire(&frame.header_area, &payload, frame.response_code)
            .map_err(|e| Error::Protocol(e))?;
        // Session encoding: server-declared value in the STARTUP_RESPONSE
        // header @28 (authoritative, zq.go:2771) — not a login payload byte.
        self.server_msg_version = resp.msg_version;
        self.server_crc_mode = resp.crc_mode;
        Ok((resp, payload, ServerEncoding::from_protocol_value(frame.server_encoding)))
    }

    async fn send_login(&mut self, username: &str, password: &str, session_key: Option<Vec<u8>>) -> Result<()> {
        let mut login = LoginMessage::new(username, password, &self.host);
        login.app_name = self.app_name.clone().unwrap_or_default();
        if let Some(os) = &self.os_name {
            login.os_name = os.clone();
        }
        login.session_timeout = self.session_timeout;
        let client_tz: i16 = (chrono::Local::now().offset().local_minus_utc() / 60) as i16;
        let frame_data = match &session_key {
            Some(key) => login.encode_frame_des(&key8_from(&key), self.isolation_level, client_tz),
            None => login.encode_frame(&self.challenge, self.isolation_level, client_tz),
        };
        self.write_all(&frame_data).await?;
        Ok(())
    }

    async fn read_login_response(&mut self) -> Result<(LoginResponse, [u8; 44])> {
        let (frame, payload) = self.read_message().await?;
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
        let resp = LoginResponse::from_bytes_with_tz(&payload, db_tz)
            .map_err(|e| Error::Protocol(e))?;
        Ok((resp, frame.header_area))
    }

    /// Begin a new transaction by first committing any pending changes,
    /// then disabling auto-commit on the client side.
    pub async fn begin(&mut self) -> Result<()> {
        wire_op!(self, self.begin_inner().await)
    }

    async fn begin_inner(&mut self) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        self.auto_commit = false;
        self.in_trx = true;
        Ok(())
    }

    /// Allocate a new statement handle from the server.
    pub async fn allocate_statement(&mut self) -> Result<u32> {
        wire_op!(self, self.allocate_statement_inner().await)
    }

    async fn allocate_statement_inner(&mut self) -> Result<u32> {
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
        self.write_all(&frame.encode()).await?;
        let (frame, resp_payload) = self.read_message().await?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp_payload)));
        }
        StatementAllocateMessage::parse_response(frame.handle, &resp_payload)
            .map_err(|e| Error::Protocol(e))
    }

    /// Prepared-statement cache capacity (LRU).
    const PSTMT_CACHE_CAP: usize = 128;

    /// Number of cached prepared statements.
    pub fn pstmt_cache_len(&self) -> usize {
        self.pstmt_cache.len()
    }

    /// Merge server-reported parameter types into caller descriptors
    /// (Go u.go:656-663): when the prepare response reports a definite
    /// type (non-UNKNOWN), the server's type/precision/scale win. This is
    /// what makes e.g. a `Vec<u8>` bind against a BLOB column carry the
    /// server's BLOB(12) descriptor instead of VARBINARY(18).
    fn merge_server_params(
        &self,
        mut params: Vec<dameng_protocol::message::BindParam>,
        meta: &dameng_protocol::message::exec::PrepareMeta,
    ) -> Result<Vec<dameng_protocol::message::BindParam>> {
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

    /// Acquire a prepared statement id for `sql`.
    ///
    /// Official-driver pstmtPool model (go-dm m.go:105-112, u.go:538-616):
    /// a cache hit returns the cached id with zero round trips; a miss
    /// allocates a statement (msg 3 → id in the response frame's handle
    /// field), prepares it (EXEC 5 bound to that id — the response carries
    /// the server's parameter metadata), caches it, and frees the LRU
    /// victim server-side on eviction. Cross-bind verified: ids stay
    /// addressable after newer statements are allocated.
    async fn acquire_prepared(&mut self, sql: &str) -> Result<(u32, dameng_protocol::message::exec::PrepareMeta)> {
        if let Some(&(stmt_id, ref meta)) = self.pstmt_cache.get(sql) {
            // LRU touch
            if let Some(pos) = self.pstmt_order.iter().position(|k| k == sql) {
                if let Some(key) = self.pstmt_order.remove(pos) {
                    self.pstmt_order.push_back(key);
                }
            }
            return Ok((stmt_id, meta.clone()));
        }

        // Allocate: msg 3 (readBaseColName flag in the frame opts, empty
        // body) — the server echoes the new statement id at frame offset 0
        // of the response (dm-pure session_query model).
        let stmt_id = self.allocate_statement_inner().await?;

        // Prepare: EXEC(5) bound to the allocated id, with the official
        // prepare options in the header area (go-dm dm_build_849, byte-compared
        // against its wire frames): auto commit 0 — the execution and its
        // commit happen at the BIND — constant 1 and unlimited max rows.
        let exec = ExecMessage::new(sql, 0);
        let body = exec.encode_payload();
        let mut frame = Frame::new(EXEC, stmt_id, body.len() as i32);
        frame.header_area[3] = 1;
        frame.header_area[7..15].copy_from_slice(&i64::MAX.to_le_bytes());
        self.write_all(&frame.encode_with_payload(&body)).await?;
        let (exec_frame, exec_payload) = self.read_message().await?;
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
                        let _ = self.free_statement_inner(old_id).await;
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

    /// Free a statement handle.
    pub async fn free_statement(&mut self, stmt_id: u32) -> Result<()> {
        wire_op!(self, self.free_statement_inner(stmt_id).await)
    }

    async fn free_statement_inner(&mut self, stmt_id: u32) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let free = StatementFreeMessage::new(stmt_id);
        let payload = free.encode_payload();
        self.write_all(&build_message(STATEMENT_FREE, stmt_id, &payload)).await?;
        let (frame, resp_payload) = self.read_message().await?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp_payload)));
        }
        Ok(())
    }

    /// Prepare a SQL statement on the server.
    pub async fn prepare(&mut self, stmt_id: u32, sql: &str) -> Result<()> {
        wire_op!(self, self.prepare_inner(stmt_id, sql).await)
    }

    async fn prepare_inner(&mut self, stmt_id: u32, sql: &str) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let ready_frame = Frame::new(READY, 0, 0);
        self.write_all(&ready_frame.encode()).await?;
        self.read_message().await?;

        let exec = ExecMessage::new(sql, 0);
        let exec_payload = exec.encode_payload();
        self.write_all(&build_message(EXEC, stmt_id, &exec_payload)).await?;
        let (frame, resp_payload) = self.read_message().await?;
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
    /// ).await?;
    /// ```
    pub async fn execute_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<u64> {
        wire_op!(self, self.execute_with_params_inner(sql, params).await)
    }

    async fn execute_with_params_inner(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<u64> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }

        let bind_params: Vec<dameng_protocol::message::BindParam> = params
            .iter()
            .map(|p| to_bind_param(*p))
            .collect();

        self.do_execute_dml_with_params(&bind_params, sql).await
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
    /// ).await?;
    /// ```
    pub async fn query_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<ResultSet> {
        wire_op!(self, self.query_with_params_inner(sql, params).await)
    }

    async fn query_with_params_inner(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<ResultSet> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }

        let bind_params: Vec<dameng_protocol::message::BindParam> = params
            .iter()
            .map(|p| to_bind_param(*p))
            .collect();

        self.do_query_with_params(&bind_params, sql).await
    }

    /// Execute DML (non-SELECT) with bound params — always commits if auto_commit.
    async fn do_execute_dml_with_params(
        &mut self,
        params: &[dameng_protocol::message::BindParam],
        sql: &str,
    ) -> Result<u64> {
        if params.is_empty() {
            return self.execute_inner(sql).await;
        }
        self.abandon_multi_results().await?;

        let (stmt_id, meta) = self.acquire_prepared(sql).await?;

        let mut params = self.merge_server_params(params.to_vec(), &meta)?;
        self.read_deferred_locators(&mut params).await?;
        self.stream_lob_params(stmt_id, &params).await?;

        let bind_params = self.clear_off_row_placeholders(&params);
        let mut bind_exec2 = BindExec2Message::new(self.auto_commit, false, bind_params);
        bind_exec2.max_rows = if self.max_rows > 0 { self.max_rows } else { 0 };
        self.write_all(&bind_exec2.encode_frame(stmt_id)).await?;

        let rs = self.read_exec_response(false, &[]).await?;

        // The BIND_EXEC2 carries auto_commit=1 — the server commits at the
        // end of the statement; a separate COMMIT here would double every
        // DML round trip (dm-go relies on the flag the same way).
        Ok(rs.total_row_count)
    }

    /// ExecuteBatch (a.go:401-455): one prepare + one BIND_EXEC2 carrying
    /// `rows.len()` value blocks; returns per-row affected counts from the
    /// response payload (flags bit0, zq.go:1318-1335). Off-row values are not
    /// supported in batch mode — use single executes for those (Go splits the
    /// batch the same way, a.go:414-440).
    pub async fn execute_batch(
        &mut self,
        sql: &str,
        rows: Vec<Vec<dameng_protocol::message::BindParam>>,
    ) -> Result<Vec<i64>> {
        wire_op!(self, self.execute_batch_inner(sql, rows).await)
    }

    async fn execute_batch_inner(
        &mut self,
        sql: &str,
        rows: Vec<Vec<dameng_protocol::message::BindParam>>,
    ) -> Result<Vec<i64>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }

        let (stmt_id, meta) = self.acquire_prepared(sql).await?;

        // One BIND_EXEC2 with batchCount = rows.len(); descriptors from row 0.
        let mut rows: Vec<Vec<dameng_protocol::message::BindParam>> = rows
            .into_iter()
            .map(|row| self.merge_server_params(row, &meta))
            .collect::<Result<_>>()?;
        for row in &mut rows {
            self.read_deferred_locators(row).await?;
        }
        let mut msg = BindExec2Message::new(self.auto_commit, false, Vec::new());
        msg.max_rows = if self.max_rows > 0 { self.max_rows } else { 0 };
        msg.batch_rows = rows;
        self.write_all(&msg.encode_frame(stmt_id)).await?;

        let rs = self.read_exec_response(false, &[]).await?;

        // auto_commit is carried in the BIND_EXEC2 flag byte — the server
        // commits; no separate COMMIT message (see do_execute_dml_with_params).
        if rs.last_insert_id != 0 {
            self.last_insert_id = rs.last_insert_id;
        }
        // per-row counts were captured by read_exec_response

        Ok(self.last_update_counts.clone())
    }

    /// Execute SELECT with bound params — does NOT commit.
    async fn do_query_with_params(
        &mut self,
        params: &[dameng_protocol::message::BindParam],
        sql: &str,
    ) -> Result<ResultSet> {
        // Parameter-less SELECTs take the direct-exec flow (allocate →
        // EXEC(5) with the SQL in the body → FETCH loop): no prepare round
        // trip, same as dm-pure. Parameterized ones continue below with
        // prepare + BIND_EXEC2; that result set is FETCH-paginated too —
        // provided the execution options (maxRows = INT64_MAX) are in the
        // frame header, which `encode_frame` guarantees.

        if params.is_empty() {
            return self.query_inner(sql).await;
        }

        let (stmt_id, mut rs) = self.bind_select(params, sql).await?;
        // BIND_EXEC2 SELECT: FETCH uses the allocated statement id as the
        // cursor; keep fetching until the server returns an empty batch.
        self.fetch_all_batches(&mut rs).await?;
        self.finish_result_set(&mut rs);
        rs.more_results = self.more_results_pending;
        if rs.more_results {
            self.multi_stmt = Some(stmt_id);
        }
        Ok(rs)
    }

    /// Parameterized-SELECT flow shared by `do_query_with_params` and
    /// `query_stream_with_params`: prepare + BIND_EXEC2 with the row data
    /// arriving inline. The caller owns `stmt_id` and decides between eager
    /// materialization and streaming.
    async fn bind_select(
        &mut self,
        params: &[dameng_protocol::message::BindParam],
        sql: &str,
    ) -> Result<(u32, ResultSet)> {
        let (stmt_id, meta) = self.acquire_prepared(sql).await?;

        let mut params = self.merge_server_params(params.to_vec(), &meta)?;
        self.read_deferred_locators(&mut params).await?;
        self.stream_lob_params(stmt_id, &params).await?;

        let bind_params = self.clear_off_row_placeholders(&params);
        // The execution options (maxRows = INT64_MAX) live in the frame
        // header opts area. `encode_payload` + `build_message` sends an
        // all-zero opts area (maxRows = 0 on the wire): the server then
        // finishes the statement after the inline batch and FETCH fails
        // with -2002 — the parameterized SELECT returned a single row.
        let bind_exec2 = dameng_protocol::message::bind::BindExec2Message::with_pagination(
            self.auto_commit,
            true,
            0,
            i64::MAX,
            bind_params,
       );
        self.write_all(&bind_exec2.encode_frame(stmt_id)).await?;

        let rs = self.read_exec_response(true, &meta.columns).await?;
        // BIND_EXEC2 SELECT: FETCH uses the allocated statement id as the
        // cursor; keep fetching until the server returns an empty batch.
        let mut rs = rs;
        rs.cursor_id = stmt_id as i16;
        Ok((stmt_id, rs))
    }

    /// Execute a SELECT and return a **streaming** result set (go-dm
    /// `Rows.Next` semantics): the first row batch (~100 rows) arrives with
    /// the EXEC response and is iterated with zero extra round trips; each
    /// further batch is FETCHed only when the caller walks past it, so peak
    /// memory stays at one batch instead of the whole result.
    ///
    /// The stream borrows the client. Options apply: `max_rows` caps the
    /// delivered rows, `columnNameCase`/`clobToBytes`/`lobMode` behave as in
    /// [`Client::query`]. Dropping the stream before exhausting it marks the
    /// statement for deferred abandonment (no I/O in `drop`); exhausting it
    /// returns the statement to the pool.
    pub async fn query_stream(&mut self, sql: &str) -> Result<QueryStream<'_>> {
        let (stmt_id, mut rs) = self.exec_select_direct(sql).await?;
        rs.cursor_id = stmt_id as i16;
        self.finish_result_set(&mut rs);
        Ok(QueryStream::new(self, rs, stmt_id))
    }

    /// Parameterized variant of [`Client::query_stream`].
    pub async fn query_stream_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<QueryStream<'_>> {
        let bind_params: Vec<dameng_protocol::message::BindParam> =
            params.iter().map(|p| to_bind_param(*p)).collect();
        let (stmt_id, mut rs) = if bind_params.is_empty() {
            self.exec_select_direct(sql).await?
        } else {
            self.bind_select(&bind_params, sql).await?
        };
        rs.cursor_id = stmt_id as i16;
        self.finish_result_set(&mut rs);
        Ok(QueryStream::new(self, rs, stmt_id))
    }

    /// Stream LOB data for off-row params (BLOB/CLOB > 2048 bytes).
    /// Stream BLOB / CLOB parameters over 2048 bytes with PUT_DATA (msg 14)
    /// in 16000-byte chunks; the bind then carries a zero-length placeholder
    /// for them (go-dm dm_build_244).
    async fn stream_lob_params(&mut self, stmt_id: u32, params: &[BindParam]) -> Result<()> {
        if params.iter().any(|p| {
            p.direction != dameng_protocol::message::ParameterDirection::Output
                && p.value.as_ref().is_some_and(|v| is_off_row(p.type_code, v.len()))
        }) {
            // the server needs the parameter list before it accepts PUT_DATA
            let frame = encode_param_declarations(stmt_id, params);
            self.write_all(&frame).await?;
            let (ack, payload) = self.read_message().await?;
            if ack.response_code < 0 {
                return Err(Error::ServerError(self.server_error(&ack, &payload)));
            }
        }
        for (i, p) in params.iter().enumerate() {
            if p.direction == dameng_protocol::message::ParameterDirection::Output {
                continue;
            }
            let Some(data) = &p.value else { continue };
            if !is_off_row(p.type_code, data.len()) {
                continue;
            }
            for chunk in data.chunks(DM_LOB_CHUNK_SIZE) {
                let frame = encode_lob_data_frame(stmt_id, i as i16, chunk, self.new_lob_flag);
                self.write_all(&frame).await?;
                let (ack, payload) = self.read_message().await?;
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
                if bound.direction != dameng_protocol::message::ParameterDirection::Output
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
    async fn read_deferred_locators(&mut self, params: &mut [BindParam]) -> Result<()> {
        for p in params.iter_mut() {
            let Some(dameng_types::DmValue::LobLocator(loc)) = &p.deferred else { continue };
            let data = self.read_lob_inner(loc).await?;
            if p.type_code == 0 {
                p.type_code = if loc.is_clob { 19 } else { 12 };
            }
            p.value = Some(data);
            p.deferred = None;
        }
        Ok(())
    }

    /// Internal: execute SQL with pre-built BindParams (shared by sqlx/query builder modules).
    pub(crate) async fn do_execute_with_bind_params(
        &mut self,
        sql: &str,
        has_result_set: bool,
        params: &[dameng_protocol::message::BindParam],
    ) -> Result<ResultSet> {
        if params.is_empty() {
            if has_result_set {
                return self.query_inner(sql).await;
            } else {
                self.execute_inner(sql).await?;
                return Ok(ResultSet::new());
            }
        }
        if has_result_set {
            // Prepared statement + FETCH pagination (the session-handle
            // route below only returns the inline batch).
            return self.do_query_with_params(params, sql).await;
        }

        let stmt_id = self.handle;

        self.write_all(&Frame::new(READY, 0, 0).encode()).await?;
        self.read_message().await?;

        let exec = ExecMessage::new(sql, 0);
        self.write_all(&build_message(EXEC, stmt_id, &exec.encode_payload())).await?;
        let (exec_frame, exec_payload) = self.read_message().await?;
        if exec_frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&exec_frame, &exec_payload)));
        }

        self.stream_lob_params(stmt_id, params).await?;

        let bind_params = self.clear_off_row_placeholders(params);
        let mut bind_exec2 = BindExec2Message::new(self.auto_commit, false, bind_params);
        bind_exec2.max_rows = if self.max_rows > 0 { self.max_rows } else { 0 };
        self.write_all(&bind_exec2.encode_frame(stmt_id)).await?;

        let rs = self.read_exec_response(false, &[]).await?;

        if self.auto_commit {
            self.do_commit().await?;
        }

        Ok(rs)
    }

    /// Execute a SQL statement and return the number of affected rows.
    /// Use for DML: INSERT, UPDATE, DELETE, CREATE, DROP, COMMIT, ROLLBACK.
    /// When auto_commit is true (default), a COMMIT is sent after each statement.
    pub async fn execute(&mut self, sql: &str) -> Result<u64> {
        wire_op!(self, self.execute_inner(sql).await)
    }

    async fn execute_inner(&mut self, sql: &str) -> Result<u64> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        self.abandon_multi_results().await?;

        let ready_frame = Frame::new(READY, 0, 0);
        self.write_all(&ready_frame.encode()).await?;
        self.read_message().await?;

        let exec = ExecMessage::new(sql, 0);
        let frame_bytes =
            dameng_protocol::message::exec::encode_ope_frame(0, self.auto_commit, false, &exec.encode_payload());
        self.write_all(&frame_bytes).await?;

        // Parse the response to get actual affected row count
        let rs = self.read_exec_response(false, &[]).await?;

        // DM server doesn't auto-commit by default. When auto_commit is true,
        // send a COMMIT after each statement to match the expected behavior.
        if self.auto_commit {
            self.do_commit().await?;
        }

        Ok(rs.total_row_count)
    }

    /// Execute a SQL SELECT query and return the result set.
    pub async fn query(&mut self, sql: &str) -> Result<ResultSet> {
        wire_op!(self, self.query_inner(sql).await)
    }

    async fn query_inner(&mut self, sql: &str) -> Result<ResultSet> {
        let (stmt_id, mut rs) = self.exec_select_direct(sql).await?;
        // The initial response only carries the first batch (~100 rows);
        // keep FETCHing until the server returns an empty batch.
        rs.cursor_id = stmt_id as i16;
        if let Err(e) = self.fetch_all_batches(&mut rs).await {
            // The handle may be in an undefined state after a mid-stream
            // failure — release it instead of pooling.
            let _ = self.free_statement_inner(stmt_id).await;
            return Err(e);
        }
        self.finish_result_set(&mut rs);
        rs.more_results = self.more_results_pending;
        if rs.more_results {
            // Further result sets are pending on this statement: keep it
            // busy until `next_result_set` drains it or the next statement
            // abandons it.
            self.multi_stmt = Some(stmt_id);
        } else {
            // Return the handle to the pool (go-dm stmtPool): the result is
            // fully materialized, so the cursor is done; the next EXEC on
            // this handle re-prepares it. No free frame — the server
            // reclaims the statement at session end.
            self.pooled_stmt = Some(stmt_id);
        }
        Ok(rs)
    }

    /// Direct-exec SELECT flow shared by `query_inner` and `query_stream`:
    /// allocate/pool a statement → EXEC(5) with the SQL in the body → meta
    /// (the first row batch arrives inline). The caller owns `stmt_id` and
    /// decides between eager materialization and streaming.
    async fn exec_select_direct(&mut self, sql: &str) -> Result<(u32, ResultSet)> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        self.abandon_multi_results().await?;

        // dm-pure/go-dm verified flow for SELECT: session query (allocate a
        // statement) → EXEC(5) with the direct-execute opts and the SQL in
        // the body → FETCH loop on the statement id. The BIND_EXEC2 route
        // cannot be FETCH-paginated, and OPE(91) results carry no cursor.
        // go-dm stmtPool model: the server-side handle is allocated once and
        // reused by every direct query (EXEC re-prepares it); each query
        // then costs 2 frames (EXEC + FETCH) instead of 4
        // (allocate + EXEC + FETCH + free).
        let stmt_id = match self.pooled_stmt.take() {
            Some(id) => id,
            None => self.allocate_statement_inner().await?,
        };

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
        let bytes = frame.encode_with_payload(&body);
        self.write_all(&bytes).await?;

        let rs = match self.read_exec_response(true, &[]).await {
            Ok(r) => r,
            Err(e) => {
                let _ = self.free_statement_inner(stmt_id).await;
                return Err(e);
            }
        };
        Ok((stmt_id, rs))
    }

    /// Call a stored procedure. Cursor OUT parameters — detected from the
    /// server's parameter metadata — come back as fully fetched result sets
    /// in parameter order, followed by any implicit result sets of the
    /// procedure body (each `SELECT` without `INTO` yields one). Pass
    /// `None` for cursor parameter positions.
    pub async fn call(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<Vec<ResultSet>> {
        wire_op!(self, self.call_inner(sql, params).await)
    }

    /// Advance to the next result set of a statement that reported
    /// [`ResultSet::more_results`], replacing `rs` with it. `Ok(false)` means
    /// there are no more; the statement is then released.
    pub async fn next_result_set(&mut self, rs: &mut ResultSet) -> Result<bool> {
        wire_op!(self, self.next_result_set_inner(rs).await)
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
    async fn abandon_multi_results(&mut self) -> Result<()> {
        if let Some(id) = self.multi_stmt.take() {
            if !self.stmt_is_cached(id) {
                let _ = self.free_statement_inner(id).await;
            }
        }
        Ok(())
    }

    /// Put a finished direct-execute statement back into the pool, or free
    /// it when the pool already holds one.
    async fn park_statement(&mut self, stmt_id: u32) {
        if self.pooled_stmt.is_none() {
            self.pooled_stmt = Some(stmt_id);
        } else {
            let _ = self.free_statement_inner(stmt_id).await;
        }
    }

    /// Fetch result set `id` of statement `stmt_id` (message 44, go-dm
    /// Dm_build_122): the answer is an ordinary result frame carrying the
    /// columns and the first row batch. `None` when there is no such result
    /// set.
    async fn open_result_set(&mut self, stmt_id: u32, id: i16) -> Result<Option<ResultSet>> {
        let mut frame = Frame::new(FETCH_RESULT_SET, stmt_id, 0);
        frame.header_area[0..2].copy_from_slice(&id.to_le_bytes());
        self.write_all(&frame.encode_with_payload(&[])).await?;
        self.more_results_pending = false;
        let mut seen = 0u32;
        loop {
            let (frame, payload) = self.read_message().await?;
            if self.note_result_code(&frame) {
                return Err(Error::ServerError(self.server_error(&frame, &payload)));
            }
            // "Nothing (more) to fetch": an EXEC_RESPONSE carrying the end
            // code 111 and a notice text.
            let code = frame.response_code;
            if matches!(code, 111 | 100 | -111 | -100) {
                return Ok(None);
            }
            // An empty frame answers "no (more) result set"; short frames
            // are notices preceding the data frame.
            if payload.is_empty() {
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
            let fr = FetchResponse::from_wire(
                &frame.header_area,
                &payload,
                &[],
                self.server_encoding,
            )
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

    async fn next_result_set_inner(&mut self, rs: &mut ResultSet) -> Result<bool> {
        let Some(stmt_id) = self.multi_stmt.take() else {
            rs.more_results = false;
            return Ok(false);
        };
        let cached = self.stmt_is_cached(stmt_id);
        match self.open_result_set(stmt_id, 0).await? {
            Some(mut next) => {
                next.cursor_id = stmt_id as i16;
                self.fetch_all_batches(&mut next).await?;
                next.more_results = self.more_results_pending;
                let more = next.more_results;
                *rs = next;
                if more {
                    self.multi_stmt = Some(stmt_id);
                } else if !cached {
                    self.park_statement(stmt_id).await;
                }
                Ok(true)
            }
            None => {
                if !cached {
                    self.park_statement(stmt_id).await;
                }
                rs.more_results = false;
                Ok(false)
            }
        }
    }

    async fn call_inner(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<Vec<ResultSet>> {
        self.abandon_multi_results().await?;
        let bind_params: Vec<dameng_protocol::message::BindParam> =
            params.iter().map(|p| to_bind_param(*p)).collect();
        let (stmt_id, meta) = self.acquire_prepared(sql).await?;
        let mut params = self.merge_server_params(bind_params, &meta)?;
        self.read_deferred_locators(&mut params).await?;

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
                    Some(1) => p.direction = dameng_protocol::message::ParameterDirection::Output,
                    Some(2) => p.direction = dameng_protocol::message::ParameterDirection::InputOutput,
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
                    let cursor_stmt = self.allocate_statement_inner().await?;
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
        self.stream_lob_params(stmt_id, &params).await?;
        let bind_params = self.clear_off_row_placeholders(&params);
        let mut bind_exec2 = BindExec2Message::new(self.auto_commit, false, bind_params);
        bind_exec2.max_rows = if self.max_rows > 0 { self.max_rows } else { 0 };
        self.write_all(&bind_exec2.encode_frame(stmt_id)).await?;

        // The CALL's answer: OUT parameter values first, then — when a cursor
        // was answered directly — the cursor's columns and first row batch.
        self.more_results_pending = false;
        let (frame, payload) = self.read_message().await?;
        if self.note_result_code(&frame) {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }
        let resp = dameng_protocol::message::response::ExecResponse::from_wire(
            &frame.header_area,
            &payload,
            self.server_encoding,
        )?;
        self.last_out_params = resp.out_params.clone();

        self.last_out_types = params
            .iter()
            .enumerate()
            .filter(|(_, p)| p.direction != dameng_protocol::message::ParameterDirection::Input)
            .map(|(i, p)| (p.type_code, meta.params.get(i).and_then(|sp| sp.type_desc.clone())))
            .collect();

        let mut out = Vec::new();
        if resp.col_count > 0 {
            let total = if resp.row_count > 0 { resp.row_count as u64 } else { resp.rows.len() as u64 };
            let mut rs = ResultSet::with_data(resp.columns, resp.rows, stmt_id as i16, total);
            self.fetch_all_batches(&mut rs).await?;
            out.push(rs);
        }
        for cursor_stmt in cursor_stmts {
            if let Some(mut rs) = self.open_result_set(cursor_stmt, 1).await? {
                rs.cursor_id = cursor_stmt as i16;
                self.fetch_all_batches(&mut rs).await?;
                out.push(rs);
            }
            let _ = self.free_statement_inner(cursor_stmt).await;
        }
        // Further result sets of the statement (more cursors, or the
        // procedure body's implicit SELECTs).
        if self.more_results_pending {
            self.multi_stmt = Some(stmt_id);
            let mut next = ResultSet::new();
            while self.next_result_set_inner(&mut next).await? {
                out.push(std::mem::replace(&mut next, ResultSet::new()));
            }
        }
        // Commit only once every cursor has been drained: an explicit COMMIT
        // closes the statement's pending result sets.
        if self.auto_commit {
            self.do_commit().await?;
        }
        Ok(out)
    }

    /// Fetch remaining batches until the server returns an empty one.
    /// The initial EXEC response only carries the first batch; the loop
    /// terminates on an empty batch because the echoed total may equal the
    /// batch size (DM8 8.1.2.x behaviour).
    async fn fetch_all_batches(&mut self, rs: &mut ResultSet) -> Result<()> {
        loop {
            let before = rs.rows.len();
            // A statement whose result arrived fully inline (row_count <=
            // first batch) is freed by the server right after the EXEC
            // response — its FETCH then answers -2002 "unprepared". That
            // means the result is complete, not an error (dm-pure treats
            // retcodes 111/100 at the pagination boundary the same way).
            match self.fetch_more_inner(rs, before, 0).await {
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
            self.materialize_lobs(rs).await?;
        }
        self.finish_result_set(rs);
        Ok(())
    }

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

    /// `LobMode::FetchAll`: read every out-of-row LOB of `rs` now, while the
    /// statement's transaction is still the current one, and rewrite the
    /// cells as in-row values so they decode to the content itself.
    async fn materialize_lobs(&mut self, rs: &mut ResultSet) -> Result<()> {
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
                        let blob = self.read_lob_inner(&loc).await?;
                        let value = Self::decode_composite(&blob, desc, self.server_encoding)?;
                        dameng_types::complex::encode_object_blob(&value, desc, self.db_timezone, self.server_encoding)
                            .ok_or_else(|| Error::DecodeError("composite value does not re-serialize".to_string()))?
                    }
                    None => self.read_lob_inner(&loc).await?,
                };
                *cell = Some(in_row_cell(payload));
            }
        }
        Ok(())
    }

    /// Fetch more rows from a result set using the FETCH protocol (msg_type=7).
    ///
    /// This enables pagination for large result sets. After calling `query()` or
    /// `execute_with_params()`, use this method to retrieve the next batch of rows.
    ///
    /// # Arguments
    /// * `result_set` - The ResultSet from the initial query (will be mutated)
    /// * `start_row` - The absolute row index to fetch from (0-based)
    /// * `prefetch_bytes` - Maximum bytes to fetch (clamped to [32, 65536])
    ///
    /// # Returns
    /// The total row count in the result set (from the server).
    pub async fn fetch_more(
        &mut self,
        result_set: &mut ResultSet,
        start_row: usize,
        _prefetch_bytes: i32,
    ) -> Result<u64> {
        wire_op!(self, self.fetch_more_inner(result_set, start_row, _prefetch_bytes).await)
    }

    async fn fetch_more_inner(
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
        self.write_all(&bytes).await?;

        let (frame, payload) = self.read_message().await?;
        // Boundary: fetching exactly at the end returns a "no more data"
        // style code — that means everything is already here, not an error
        // (dm-pure tolerates retcodes 111/100 the same way). -7036 is the
        // same, plus "further result sets follow".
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
        let fetch_resp = FetchResponse::from_wire(
            &frame.header_area,
            &payload,
            &result_set.columns,
            self.server_encoding,
        )
        .map_err(|e| Error::Protocol(e))?;

        result_set.rows.extend(fetch_resp.rows);
        if result_set.columns.is_empty() && !fetch_resp.columns.is_empty() {
            result_set.columns = fetch_resp.columns;
        }

        Ok(result_set.total_row_count)
    }

    /// Send a READY keepalive and read the ACK.
    pub async fn ready(&mut self) -> Result<()> {
        wire_op!(self, self.ready_inner().await)
    }

    async fn ready_inner(&mut self) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let ready = ReadyMessage::new();
        let payload = ready.encode_payload();
        self.write_all(&build_message(READY, self.handle, &payload)).await?;
        let (frame, _) = self.read_message().await?;
        if frame.msg_type != ACK {
            return Err(Error::ConnectionFailed(format!(
                "expected ACK for READY got msg_type={}",
                frame.msg_type
            )));
        }
        Ok(())
    }

    /// Internal commit - sends the COMMIT protocol message.
    async fn do_commit(&mut self) -> Result<()> {
        let commit = CommitMessage;
        let payload = commit.encode_payload();
        self.write_all(&build_message(COMMIT, self.handle, &payload)).await?;
        let (frame, _payload) = self.read_message().await?;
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

    /// Commit the current transaction and re-enable auto-commit.
    pub async fn commit(&mut self) -> Result<()> {
        wire_op!(self, self.commit_inner().await)
    }

    async fn commit_inner(&mut self) -> Result<()> {
        self.do_commit().await?;
        self.auto_commit = true;
        self.in_trx = false;
        // COMMIT may also invalidate the server-side statement handle.
        // Reset to 0 so the next execute() will allocate a fresh one.
        self.handle = 0;
        Ok(())
    }

    /// Rollback the current transaction and re-enable auto-commit.
    pub async fn rollback(&mut self) -> Result<()> {
        wire_op!(self, self.rollback_inner().await)
    }

    async fn rollback_inner(&mut self) -> Result<()> {
        self.in_trx = false;
        let rollback = RollbackMessage;
        let payload = rollback.encode_payload();
        self.write_all(&build_message(ROLLBACK, self.handle, &payload)).await?;
        let (frame, resp_payload) = self.read_message().await?;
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

    /// Set transaction isolation level.
    ///
    /// Sends a SET_ISOLATION (type 52) message to the DM server.
    /// Supported levels: ReadUncommitted, ReadCommitted, RepeatableRead, Serializable.
    pub async fn set_isolation(&mut self, level: IsolationLevel) -> Result<()> {
        wire_op!(self, self.set_isolation_inner(level).await)
    }

    async fn set_isolation_inner(&mut self, level: IsolationLevel) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::NotConnected);
        }
        let msg = SetIsolationMessage::new(level);
        let frame = msg.encode_frame(self.handle);
        self.write_all(&frame).await?;
        let (frame, payload) = self.read_message().await?;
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

    /// `columns` — the statement's result columns when already known from
    /// the PREPARE response (parameterized statements); the BIND_EXEC2 data
    /// frame then carries rows only.
    async fn read_exec_response(&mut self, has_result_set: bool, columns: &[Column]) -> Result<ResultSet> {
        self.more_results_pending = false;
        if has_result_set {
            // SELECT response sequence (dm-pure-verified): the server answers
            // EXEC with short ACK notice frames (187, body ≤ 30) followed by
            // the inline data frame (column descriptors + the first row
            // batch). Parse that frame — from_wire adaptively skips the
            // descriptors and walks the row chain — then FETCH the remaining
            // rows starting at rs.rows.len(): the server continues its
            // cursor where the inline batch stopped, so no row is lost or
            // duplicated (the fetch loop below keeps one FETCH = one
            // response frame in lockstep).
            let mut seen = 0u32;
            let fr = loop {
                let (frame, payload) = self.read_message().await?;
                if self.note_result_code(&frame) {
                    return Err(Error::ServerError(self.server_error(&frame, &payload)));
                }
                // Short ACK notices precede the data frame. A body-less
                // frame is the answer itself on the bind route: an empty
                // result set sends its rows-only frame with no rows, and
                // waiting for another frame would hang until the read
                // timeout.
                if payload.is_empty() && !columns.is_empty() {
                    break FetchResponse::from_wire(
                        &frame.header_area,
                        &payload,
                        columns,
                        self.server_encoding,
                    )
                    .map_err(Error::Protocol)?;
                }
                // Classify by the header flag byte 20 (wire-verified against
                // DM 8.1.2.128): ACK notices carry 0x01, data frames 0xa0,
                // errors 0x00. A body-length heuristic (<=30) misclassifies
                // tiny data frames — a row whose only TEXT column is NULL
                // answers with a 14-byte data frame, which the old check
                // swallowed as an ACK and then hung waiting for data that
                // never comes (docs/bugs/2026-12-17-text-empty-string-and-null-cell.md).
                if frame.header_area.first() == Some(&0x01) {
                    seen += 1;
                    if seen > 16 {
                        return Err(Error::ConnectionFailed(
                            "runaway EXEC response notices".to_string(),
                        ));
                    }
                    continue;
                }
                break FetchResponse::from_wire(
                    &frame.header_area,
                    &payload,
                    columns, // rows-only frames use the prepared columns
                    self.server_encoding,
                )
                .map_err(Error::Protocol)?;
            };
            if fr.rows.is_empty() && fr.columns.is_empty() && columns.is_empty() {
                return Err(Error::ConnectionFailed(
                    "EXEC data frame yielded no rows or columns".to_string(),
                ));
            }
            let columns = if fr.columns.is_empty() { columns.to_vec() } else { fr.columns };
            return Ok(ResultSet::with_data(
                columns,
                fr.rows,
                0,
                fr.total_row_count.max(0) as u64,
            ));
        }

        // DML: a single response frame (cmd=0 carries affected rows).
        let (frame, payload) = self.read_message().await?;

        // Check for error response first
        if self.note_result_code(&frame) {
            return Err(Error::ServerError(self.server_error(&frame, &payload)));
        }

        if frame.msg_type == ACK && payload.is_empty() {
            // DML: empty ACK — affected rows in header @24, and for
            // update_count == 1 the generated identity value in rowid@43
            // (dm_build_334: flags bit1 clear → lastInsertId = rowid).
            let affected = frame.update_count;
            let info = dameng_protocol::message::response::ExecRetInfo::parse(&frame.header_area)
                .unwrap_or_default();
            let last_id = if info.flags & 0x02 == 0 && info.update_count == 1 {
                info.row_id
            } else {
                0
            };
            self.last_insert_id = last_id;
            let mut rs = ResultSet::with_data(Vec::new(), Vec::new(), 0, affected);
            rs.last_insert_id = last_id;
            return Ok(rs);
        }

        // Helper to convert ExecResponse into ResultSet
        let mut parse_rows = |payload: &[u8], header_area: &[u8; 44], frame_handle: u32| -> Result<ResultSet> {
            let resp = ExecResponse::from_wire(header_area, payload, self.server_encoding)?;
            let rows: Vec<Row> = resp.rows;
            let total = if resp.col_count == 0 {
                resp.update_count as u64
            } else if resp.row_count > 0 {
                resp.row_count as u64
            } else {
                rows.len() as u64
            };
            // SELECT via OPE: the server echoes the cursor/statement number
            // in the frame handle — FETCH must use it (dm-pure session_query
            // note). DML results keep cursor_id 0 (no cursor).
            let cursor = if resp.col_count > 0 { frame_handle as i16 } else { 0 };
            let mut rs = ResultSet::with_data(resp.columns, rows, cursor, total);
            rs.last_insert_id = resp.last_insert_id;
            self.last_insert_id = resp.last_insert_id;
            self.last_out_params = resp.out_params.clone();
            self.last_update_counts = resp.update_counts.clone();
            Ok(rs)
        };

        if frame.msg_type == ACK {
            // OPE (type 91) returns ACK with inline row data in payload
            let handle = frame.handle;
            return parse_rows(&payload, &frame.header_area, handle);
        }
        if frame.msg_type == EXEC_RESPONSE || frame.msg_type == 160 {
            let handle = frame.handle;
            return parse_rows(&payload, &frame.header_area, handle);
        }
        Err(Error::ConnectionFailed(format!(
            "unexpected response msg_type={}",
            frame.msg_type
        )))
    }

    async fn read_message(&mut self) -> Result<(Frame, Vec<u8>)> {
        let read_timeout = self.read_timeout;
        let fut = self.read_message_inner();
        match tokio::time::timeout(read_timeout, fut).await {
            Ok(r) => r,
            Err(_) => {
                // Mirror the Go driver's context-cancel: destroy the
                // connection so later calls fail fast instead of hanging.
                // (timeout() consumed the inner future, so `self` is free.)
                if let Some(s) = self.stream.as_mut() {
                    s.kill().await;
                }
                self.state = State::Closed;
                Err(Error::Timeout(format!(
                    "read timed out after {read_timeout:?} (connection closed)"
                )))
            }
        }
    }

    async fn read_message_inner(&mut self) -> Result<(Frame, Vec<u8>)> {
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
                        if self.rx_buf.len() >= total {
                            let payload = self.rx_buf[FRAME_HEADER_SIZE..total].to_vec();
                            if frame.compress_flag == 1 && frame.body_len > 0 {
                                let raw = dameng_protocol::compress::decompress_body(
                                    &payload,
                                    self.compress_id,
                                )?;
                                let wire_total = FRAME_HEADER_SIZE + frame.body_len.max(0) as usize;
                                self.rx_buf.advance(wire_total);
                                return Ok((frame, raw));
                            }
                            let wire_total = FRAME_HEADER_SIZE + frame.body_len.max(0) as usize;
                            self.rx_buf.advance(wire_total);
                            return Ok((frame, payload));
                        }
                    }
                    Err(dameng_protocol::error::Error::Incomplete) => {}
                    Err(e) => return Err(Error::Protocol(e)),
                }
            }
            let stream = self.stream.as_mut().ok_or(Error::NotConnected)?;
            // Read directly into rx_buf's spare capacity — no per-read 64KB
            // scratch allocation/zeroing, no extend copy (was
            // vec![0u8; 65536] + extend_from_slice: two allocations and two
            // copies per read syscall).
            self.rx_buf.reserve(65536);
            let n = match stream.read_buf(&mut self.rx_buf).await {
                Ok(n) => n,
                Err(e) => {
                    self.state = State::Closed;
                    return Err(e.into());
                }
            };
            if n == 0 {
                self.state = State::Closed;
                return Err(Error::ConnectionFailed("connection closed".to_string()));
            }
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        // CRC-32 mode (login response @48 == 1): append the 4-byte CRC-32
        // trailer after the body and grow the wire body length by 4
        // (go-dm dm_build_483/dm_build_484).
        let stream = self.stream.as_mut().ok_or(Error::NotConnected)?;
        // CRC-32 mode appends a 4-byte trailer (copies the frame); the
        // default XOR path passes the caller's buffer through unchanged.
        if self.crc_enabled {
            let mut owned = data.to_vec();
            dameng_protocol::frame::append_crc32(&mut owned);
            stream.write_all(&owned).await?;
            return Ok(());
        }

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
                if let Err(e) = stream.write_all(&frame).await {
                    self.state = State::Closed;
                    return Err(e.into());
                }
                return Ok(());
            }
        }

        if let Err(e) = stream.write_all(&data).await {
            self.state = State::Closed;
            return Err(e.into());
        }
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
    pub fn read_output_params(&self, params: &[BindParam]) -> Vec<(i32, Vec<u8>)> {
        params.iter()
            .filter(|p| {
                p.direction == dameng_protocol::message::bind::ParameterDirection::Output
                    || p.direction == dameng_protocol::message::bind::ParameterDirection::InputOutput
            })
            .map(|p| {
                let raw = p.value.clone().unwrap_or_default();
                (p.type_code, raw)
            })
            .collect()
    }

    /// Length of the LOB `locator` points at: bytes for a BLOB, characters
    /// for a CLOB. One LOBGETLEN (msg 29) round trip.
    pub async fn lob_length(&mut self, locator: &dameng_types::LobLocator) -> Result<i64> {
        wire_op!(self, self.lob_length_inner(locator).await)
    }

    async fn lob_length_inner(&mut self, locator: &dameng_types::LobLocator) -> Result<i64> {
        let msg = LobGetLenMessage::new(locator.clone());
        let payload = msg.encode_payload(self.new_lob_flag);
        self.write_all(&build_message(LOB_GETLEN, self.handle, &payload)).await?;
        let (frame, resp) = self.read_message().await?;
        if frame.response_code < 0 {
            return Err(Error::ServerError(self.server_error(&frame, &resp)));
        }
        Ok(LobGetLenResponse::from_bytes(&resp)?.length)
    }

    /// One LOBREAD (msg 32): up to `len` bytes (BLOB) or characters (CLOB)
    /// from the 0-based `offset`. A CLOB chunk is UTF-8 text.
    pub async fn read_lob_chunk(
        &mut self,
        locator: &dameng_types::LobLocator,
        offset: u64,
        len: usize,
    ) -> Result<dameng_types::LobChunk> {
        wire_op!(self, async {
            let mut cursor = locator.clone();
            cursor.init_cursor();
            let step = self.lob_read_into(&mut cursor, offset, len).await?;
            Ok(dameng_types::LobChunk { data: step.data, read_over: step.read_over })
        }
        .await)
    }

    /// One LOBREAD on the cursor state of `locator`, which is advanced for
    /// the next read. `advance` is the bytes (BLOB) or characters (CLOB) the
    /// chunk covers.
    async fn lob_read_into(
        &mut self,
        locator: &mut dameng_types::LobLocator,
        offset: u64,
        len: usize,
    ) -> Result<LobStep> {
        let position = i32::try_from(offset)
            .map_err(|_| Error::DecodeError("LOB offset out of range".to_string()))?;
        let msg = LobReadMessage::new(locator.clone(), position, len.min(i32::MAX as usize) as i32, self.new_lob_flag);
        self.write_all(&build_message(LOB_READ, self.handle, &msg.encode_payload())).await?;
        let (frame, payload) = self.read_message().await?;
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
    pub async fn read_lob(&mut self, locator: &dameng_types::LobLocator) -> Result<Vec<u8>> {
        wire_op!(self, self.read_lob_inner(locator).await)
    }

    async fn read_lob_inner(&mut self, locator: &dameng_types::LobLocator) -> Result<Vec<u8>> {
        let total_len = self.lob_length_inner(locator).await?;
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
            let step = self
                .lob_read_into(&mut cursor, position, (total_len - position as usize).min(max_chunk))
                .await?;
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

    /// Read a LOB chunk by chunk without holding it all in memory: each
    /// [`LobReader::next_chunk`] is one round trip yielding 32000 bytes
    /// (BLOB) or 16000 characters (CLOB, as UTF-8).
    pub fn lob_reader(&mut self, locator: &dameng_types::LobLocator) -> LobReader<'_> {
        let mut cursor = locator.clone();
        cursor.init_cursor();
        LobReader { client: self, cursor, position: 0, done: false }
    }

    /// Overwrite a LOB in place: `data` replaces what is stored from the
    /// 0-based `offset` — bytes for a BLOB, UTF-8 text at a character offset
    /// for a CLOB. The data goes in LOBSETDATA chunks of 16000 bytes (msg
    /// 30). Returns the count written (bytes or characters) and updates
    /// `locator` to the LOB's new location, so it stays usable.
    ///
    /// The write belongs to the connection's current transaction: commit
    /// afterwards, and read the locator in that same transaction.
    ///
    /// Frame layout verified byte-for-byte against live captures of the
    /// official JDBC driver — the only wire reference for in-place writes
    /// (go-dm's LOB write edits its driver-local copy and never reaches the
    /// server). In-row locators are written with the same frames; the server
    /// migrates the value as needed.
    pub async fn write_lob(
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
        wire_op!(self, async {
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
                self.write_all(&build_message(LOB_SETDATA, self.handle, &msg.encode_payload())).await?;
                let (frame, payload) = self.read_message().await?;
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
        .await)
    }

    /// Cut the LOB to `len` bytes (BLOB) or characters (CLOB) — LOBTRUNCATE
    /// (msg 31). The server may move the LOB; `locator` is updated.
    pub async fn truncate_lob(
        &mut self,
        locator: &mut dameng_types::LobLocator,
        len: u64,
    ) -> Result<()> {
        // SAFETY GATE: see write_lob — the server misapplies in-place LOB
        // writes from a Rust session.
        if !self.lob_inplace_write {
            return Err(Error::DecodeError(
                "in-place LOB truncate is disabled: the server acknowledges but misapplies it from a Rust session. Use UPDATE with a streamed parameter, or enable ConnectOptions::lob_inplace_write to experiment".to_string(),
            ));
        }
        wire_op!(self, async {
            let len = i64::try_from(len)
                .map_err(|_| Error::DecodeError("LOB length out of range".to_string()))?;
            let msg = LobTruncateMessage::new(locator.clone(), len, self.long_lob);
            self.write_all(&build_message(LOB_TRUNCATE, self.handle, &msg.encode_payload())).await?;
            let (frame, payload) = self.read_message().await?;
            if frame.response_code < 0 {
                return Err(Error::ServerError(self.server_error(&frame, &payload)));
            }
            locator.set_blob_id(LobTruncateResponse::from_bytes(&payload)?.blob_id);
            Ok(())
        }
        .await)
    }

    /// Fetch and decode an out-of-row composite value (ARRAY / CLASS /
    /// RECORD column): `read_lob` on the cell's locator, then
    /// [`dameng_types::complex::decode_object_blob`] with the column's
    /// [`TypeDescriptor`](dameng_types::TypeDescriptor).
    pub async fn read_composite(
        &mut self,
        locator: &dameng_types::LobLocator,
        desc: &dameng_types::TypeDescriptor,
    ) -> Result<dameng_types::DmValue> {
        wire_op!(self, self.read_composite_inner(locator, desc).await)
    }

    async fn read_composite_inner(
        &mut self,
        locator: &dameng_types::LobLocator,
        desc: &dameng_types::TypeDescriptor,
    ) -> Result<dameng_types::DmValue> {
        let blob = self.read_lob_inner(locator).await?;
        Self::decode_composite(&blob, desc, self.server_encoding)
    }

    fn decode_composite(
        blob: &[u8],
        desc: &dameng_types::TypeDescriptor,
        encoding: ServerEncoding,
    ) -> Result<dameng_types::DmValue> {
        dameng_types::complex::decode_object_blob(blob, desc, encoding)
            .ok_or_else(|| Error::DecodeError("invalid composite value payload".to_string()))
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


    /// Gracefully close the connection to the server.
    ///
    /// Sends a CLOSE message to release server resources,
    /// then shuts down the TCP connection.
    pub async fn close(&mut self) -> Result<()> {
        wire_op!(self, self.close_inner().await)
    }

    async fn close_inner(&mut self) -> Result<()> {
        if !matches!(self.state, State::Ready) {
            return Ok(());
        }
        let close = CloseMessage;
        let payload = close.encode_payload();
        let _ = self.write_all(&build_message(CLOSE, self.handle, &payload)).await;
        let _ = self.read_message().await;
        self.state = State::Closed;
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Try to send CLOSE via try_write on TCP streams; skip for TLS.
        if matches!(self.state, State::Ready) {
            let close_msg = CloseMessage;
            let payload = close_msg.encode_payload();
            let frame_data = build_message(CLOSE, self.handle, &payload);
            if let Some(Stream::Tcp(s)) = &mut self.stream {
                use tokio::io::AsyncWriteExt;
                let _ = s.try_write(&frame_data);
            }
        }
        // Shutdown the underlying TCP stream
        if let Some(stream) = self.stream.take() {
            match stream {
                Stream::Tcp(s) => {
                    if let Ok(std_stream) = s.into_std() {
                        let _ = std_stream.shutdown(std::net::Shutdown::Both);
                    }
                }
                Stream::Tls(_s) => {
                    // TLS stream: drop will close the connection
                }
            }
        }
        self.state = State::Closed;
    }
}


pub(crate) fn build_message(msg_type: u8, handle: u32, payload: &[u8]) -> Vec<u8> {
    let frame = Frame::new(msg_type, handle, payload.len() as i32);
    let mut result = frame.encode().to_vec();
    result.extend_from_slice(payload);
    result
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

    #[tokio::test]
    async fn test_execute_not_connected() {
        let mut client = Client::new("test", 5236);
        let result = client.execute("SELECT 1").await;
        assert!(matches!(result, Err(Error::NotConnected)));
    }

    #[tokio::test]
    async fn test_commit_not_connected() {
        let mut client = Client::new("test", 5236);
        let result = client.commit().await;
        assert!(matches!(result, Err(Error::NotConnected)));
    }

    #[tokio::test]
    async fn test_rollback_not_connected() {
        let mut client = Client::new("test", 5236);
        let result = client.rollback().await;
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
