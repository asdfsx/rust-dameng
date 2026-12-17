//! Connection configuration options.
//!
//! Provides `ConnectOptions` for configuring Dameng database connections
//! with charset, schema, timezone, SSL, and other parameters.
//! Also provides DSN string parsing for convenient connection setup.

use std::time::Duration;

use dameng_protocol::message::isolation::IsolationLevel;

/// Result-set column name casing (go-dm `columnNameCase`; 0 natural,
/// 1 upper, 2 lower).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColumnNameCase {
    #[default]
    Natural,
    Upper,
    Lower,
}

/// Connection configuration options for Dameng database.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Database host (required). The first of `hosts`.
    pub host: String,
    /// Database port (default: 5236). The first of `hosts`.
    pub port: u16,
    /// Endpoint list for connect-time failover (go-dm EP 组): the DSN
    /// authority may carry `host1:port1,host2:port2,...`. `hosts[0]` mirrors
    /// `host`/`port`.
    pub hosts: Vec<(String, u16)>,
    /// Username (required).
    pub username: String,
    /// Password (required).
    pub password: String,
    /// Character set (e.g., "utf8", "gb18030").
    pub charset: Option<String>,
    /// Database schema.
    pub schema: Option<String>,
    /// Timezone offset in hours.
    pub timezone: Option<i16>,
    /// Enable SSL/TLS encryption.
    pub ssl: bool,
    /// Maximum row size.
    pub max_row_size: Option<i32>,
    /// Connection timeout.
    pub connect_timeout: Option<Duration>,
    /// Auto-commit mode (default: true).
    pub auto_commit: bool,
    /// Where result-set LOB cells are once a statement has run: locators to
    /// read on demand (default), or the content itself, read by the driver
    /// while the statement's transaction is still open (go-dm `lobMode`
    /// 1 / 2; DSN `lobMode=1|2`).
    pub lob_mode: dameng_types::LobMode,
    /// Transaction isolation level (default: ReadCommitted).
    pub isolation_level: IsolationLevel,
    /// SSL client-certificate directory (dmPython `ssl_path` semantics:
    /// `<dir>/<user>/client-cert.pem` + `client-key.pem`, Go zzi.go:30-37;
    /// a `.p12`/`.pfx` file path is also accepted).
    pub ssl_path: Option<String>,
    /// SSL private-key password (for encrypted key PEMs — key decryption
    /// requires PKCS#12; plain PEM keys ignore this).
    pub ssl_pwd: Option<String>,
    /// Message-body compression negotiation (STARTUP @24; dmPython
    /// `compress_msg`, Go `compress` connection option). Default off.
    pub compress: dameng_protocol::compress::CompressMode,
    /// Encrypted login: DH + DES-CFB credential encryption (the official
    /// driver's loginEncrypt=1 default). Works against DM 8.1.2.128 since
    /// the login body was corrected to the clientType-2 layout (2026-12-15).
    pub login_encrypt: bool,
    /// Application name sent in the LOGIN body's third string (the JDBC
    /// driver sends "java"). Empty by default.
    pub app_name: Option<String>,
    /// OS name sent in the LOGIN body (default: detected from the process
    /// environment, e.g. "unix macos").
    pub os_name: Option<String>,
    /// Server-side session timeout in seconds (LOGIN header @35..39).
    /// 0 = server default.
    pub session_timeout: i32,
    /// Column-name casing applied to result-set metadata. Default Natural.
    pub column_name_case: ColumnNameCase,
    /// Compatibility mode (0 = none, 1 = Oracle, 2 = MySQL — go-dm
    /// `compatibleMode`). Stored on the client for behavioral switches.
    pub compatible_mode: u8,
    /// Maximum rows per result set (0 = unlimited). Sent in the EXEC opts
    /// (`@7..15`, go-dm zq.go:2369) and enforced by the fetch loop.
    pub max_rows: i64,
    /// Return in-row CLOB values as bytes instead of text.
    pub clob_to_bytes: bool,
    /// Login mode for EP groups (go-dm `loginMode`): 0 = primary-first,
    /// 1 = primary-only, 2 = standby-only, 3 = standby-first,
    /// 4 = normal-first (default). v1 connects in DSN order — the
    /// mode-based sort needs the per-endpoint login status, which is
    /// only known after connecting.
    pub login_mode: u8,
    /// Per-read timeout: each frame read fails if the server doesn't deliver
    /// a complete frame within this window (connection destroyed on timeout).
    /// Default 30s. (sync crate parity — was missing on tokio.)
    pub read_timeout: std::time::Duration,
    /// Opt-in for in-place LOB writes (`write_lob`/`truncate_lob`).
    ///
    /// The LOBSETDATA/LOBTRUNCATE frames match the official JDBC driver
    /// byte-for-byte (verified against live frame captures), but on DM
    /// 8.1.2.128 the server acknowledges them from a Rust session without
    /// applying them correctly — the target LOB ends up emptied and the
    /// row can disappear. Until the remaining session-negotiation delta is
    /// identified, the safe API is read + UPDATE with a streamed parameter.
    /// Default off.
    pub lob_inplace_write: bool,
}

impl ConnectOptions {
    /// Create new ConnectOptions with required fields.
    pub fn new(host: &str, port: u16, username: &str, password: &str) -> Self {
        Self {
            host: host.to_string(),
            port,
            hosts: vec![(host.to_string(), port)],
            username: username.to_string(),
            password: password.to_string(),
            charset: None,
            schema: None,
            timezone: None,
            ssl: false,
            max_row_size: None,
            connect_timeout: None,
            auto_commit: true,
            lob_mode: dameng_types::LobMode::default(),
            isolation_level: IsolationLevel::ReadCommitted,
            ssl_path: None,
            ssl_pwd: None,
            compress: dameng_protocol::compress::CompressMode::Off,
            login_encrypt: false,
            app_name: None,
            os_name: None,
            session_timeout: 0,
            column_name_case: ColumnNameCase::Natural,
            compatible_mode: 0,
            max_rows: 0,
            clob_to_bytes: false,
            login_mode: 4,
            read_timeout: std::time::Duration::from_secs(30),
            lob_inplace_write: false,
        }
    }

    /// Set the character set.
    pub fn charset(mut self, charset: &str) -> Self {
        self.charset = Some(charset.to_string());
        self
    }

    /// Set the message-body compression mode.
    pub fn compress(mut self, mode: dameng_protocol::compress::CompressMode) -> Self {
        self.compress = mode;
        self
    }

    /// Smart compression (bodies > 8192 bytes only).
    pub fn compress_smart(self) -> Self {
        self.compress(dameng_protocol::compress::CompressMode::Smart)
    }

    /// Always-on compression (every body except STARTUP).
    pub fn compress_always(self) -> Self {
        self.compress(dameng_protocol::compress::CompressMode::Always)
    }

    /// Disable encrypted login (loginEncrypt=0): plaintext credentials.
    pub fn login_encrypt_off(mut self) -> Self {
        self.login_encrypt = false;
        self
    }

    /// Enable encrypted login (loginEncrypt=1): DH + DES-CFB credential
    /// encryption. EXPERIMENTAL — verified against DM 8.1.2.128.
    pub fn login_encrypt(mut self, on: bool) -> Self {
        self.login_encrypt = on;
        self
    }

    /// Set the EP login mode: 0 primary-first, 1 primary-only, 2 standby-only,
    /// 3 standby-first, 4 DSN order (default).
    pub fn login_mode(mut self, mode: u8) -> Self {
        self.login_mode = mode;
        self
    }

    /// Set the EP host list (multi-endpoint failover; equivalent to the
    /// comma-separated DSN host form).
    pub fn hosts(mut self, hosts: Vec<(String, u16)>) -> Self {
        self.hosts = hosts;
        self
    }

    /// Set the per-frame read timeout (hang protection; default 30s).
    pub fn read_timeout(mut self, t: std::time::Duration) -> Self {
        self.read_timeout = t;
        self
    }

    /// Set the database schema.
    pub fn schema(mut self, schema: &str) -> Self {
        self.schema = Some(schema.to_string());
        self
    }

    /// Set the timezone offset in hours.
    pub fn timezone(mut self, timezone: i16) -> Self {
        self.timezone = Some(timezone);
        self
    }

    /// Enable SSL/TLS encryption.
    pub fn ssl(mut self, ssl: bool) -> Self {
        self.ssl = ssl;
        self
    }

    /// Set the maximum row size.
    pub fn max_row_size(mut self, max_row_size: i32) -> Self {
        self.max_row_size = Some(max_row_size);
        self
    }

    /// Set the connection timeout.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Set the auto-commit mode.
    pub fn auto_commit(mut self, auto_commit: bool) -> Self {
        self.auto_commit = auto_commit;
        self
    }

    /// Set the LOB mode (see [`ConnectOptions::lob_mode`]).
    pub fn lob_mode(mut self, lob_mode: dameng_types::LobMode) -> Self {
        self.lob_mode = lob_mode;
        self
    }
    /// Set the application name (LOGIN body, third string).
    pub fn app_name(mut self, v: impl Into<String>) -> Self {
        self.app_name = Some(v.into());
        self
    }

    /// Set the OS name (LOGIN body).
    pub fn os_name(mut self, v: impl Into<String>) -> Self {
        self.os_name = Some(v.into());
        self
    }

    /// Server-side session timeout (seconds).
    pub fn session_timeout(mut self, v: i32) -> Self {
        self.session_timeout = v;
        self
    }

    /// Column-name casing for result-set metadata.
    pub fn column_name_case(mut self, v: ColumnNameCase) -> Self {
        self.column_name_case = v;
        self
    }

    /// Compatibility mode (0 none, 1 oracle, 2 mysql).
    pub fn compatible_mode(mut self, v: u8) -> Self {
        self.compatible_mode = v;
        self
    }

    /// Maximum rows per result set (0 = unlimited).
    pub fn max_rows(mut self, v: i64) -> Self {
        self.max_rows = v;
        self
    }

    /// In-row CLOB cells return bytes instead of text.
    pub fn clob_to_bytes(mut self, v: bool) -> Self {
        self.clob_to_bytes = v;
        self
    }

    /// Opt in to in-place LOB writes (experimental).
    pub fn lob_inplace_write(mut self, v: bool) -> Self {
        self.lob_inplace_write = v;
        self
    }


    /// Set the transaction isolation level.
    pub fn isolation_level(mut self, level: IsolationLevel) -> Self {
        self.isolation_level = level;
        self
    }

    /// Parse a DSN string into ConnectOptions.
    ///
    /// DSN format: `dm://username:password@host:port/schema?param1=value1&param2=value2`
    ///
    /// Supported query parameters:
    /// - `charset`: Character set (e.g., "utf8", "gb18030")
    /// - `timezone`: Timezone offset in hours
    /// - `ssl`: Enable SSL ("true" or "false")
    /// - `max_row_size`: Maximum row size
    /// - `connect_timeout`: Connection timeout in seconds
    /// - `auto_commit`: Auto-commit mode ("true" or "false")
    /// - `lobMode`: `1` = LOB cells as locators (default), `2` = LOB content read up front
    /// - `isolation_level`: Transaction isolation level ("read_uncommitted", "read_committed",
    ///   "repeatable_read", "serializable")
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let opts = ConnectOptions::from_dsn(
    ///     "dm://SYSDBA:SYSDBA@127.0.0.1:5236/?charset=utf8&auto_commit=true"
    /// ).unwrap();
    /// ```
    pub fn from_dsn(dsn: &str) -> crate::error::Result<Self> {
        use crate::error::Error;

        // Parse scheme
        let (uri, _scheme) = if let Some(rest) = dsn.strip_prefix("dm://") {
            (rest, "dm")
        } else if let Some(rest) = dsn.strip_prefix("dm") {
            (rest, "dm")
        } else {
            return Err(Error::ConfigError("invalid DSN: missing 'dm://' scheme".to_string()));
        };

        // Parse query parameters
        let (uri, query_params) = if let Some((before, after)) = uri.split_once('?') {
            (before, Self::parse_query_params(after))
        } else {
            (uri, std::collections::HashMap::new())
        };

        // Parse authority@host:port/schema
        let (userinfo, hostport) = if let Some((before, after)) = uri.split_once('@') {
            (Some(before), after)
        } else {
            (None, uri)
        };

        // Extract schema from hostport/schema
        let (hostport, schema) = if let Some((hp, sc)) = hostport.split_once('/') {
            (hp, Some(sc.to_string()))
        } else {
            (hostport, None)
        };

        // Parse host:port — the authority may carry an EP list for
        // connect-time failover: `host1:port1,host2:port2,...` (go-dm EP 组).
        // Each entry without a port defaults to 5236.
        let mut hosts: Vec<(String, u16)> = Vec::new();
        for ep in hostport.split(',') {
            let (h, port) = if let Some((h, p)) = ep.rsplit_once(':') {
                match p.parse::<u16>() {
                    Ok(port) => (h.to_string(), port),
                    Err(_) => (ep.to_string(), 5236),
                }
            } else {
                (ep.to_string(), 5236)
            };
            if !h.is_empty() {
                hosts.push((h, port));
            }
        }
        if hosts.is_empty() {
            return Err(Error::ConfigError("invalid DSN: missing host".to_string()));
        }
        let (host, port) = hosts[0].clone();

        if host.is_empty() {
            return Err(Error::ConfigError("invalid DSN: missing host".to_string()));
        }

        // Parse username:password
        let (username, password) = if let Some(ui) = userinfo {
            if let Some((u, p)) = ui.split_once(':') {
                (u, p)
            } else {
                (ui, "")
            }
        } else {
            ("", "")
        };

        let mut opts = ConnectOptions::new(&host, port, username, password);
        // EP list for connect-time failover (single host = list of one)
        opts.hosts = hosts;

        // Apply schema from URL path (if present)
        if let Some(sc) = schema {
            opts.schema = Some(sc);
        }

        // Apply query parameters (can override URL path values)
        if let Some(charset) = query_params.get("charset") {
            opts.charset = Some(charset.clone());
        }
        if let Some(schema) = query_params.get("schema") {
            opts.schema = Some(schema.clone());
        }
        if let Some(tz) = query_params.get("timezone") {
            if let Ok(tz) = tz.parse::<i16>() {
                opts.timezone = Some(tz);
            }
        }
        if let Some(ssl_str) = query_params.get("ssl") {
            opts.ssl = ssl_str == "true";
        }
        if let Some(sp) = query_params.get("ssl_path") {
            opts.ssl_path = Some(sp.clone());
        }
        if let Some(sp) = query_params.get("ssl_pwd") {
            opts.ssl_pwd = Some(sp.clone());
        }
        if let Some(le) = query_params.get("loginEncrypt") {
            opts.login_encrypt = !matches!(le.as_str(), "0" | "false");
        }
        if let Some(cm) = query_params.get("compress") {
            match cm.as_str() {
                "1" | "always" | "true" => {
                    opts.compress = dameng_protocol::compress::CompressMode::Always;
                }
                "2" | "smart" => {
                    opts.compress = dameng_protocol::compress::CompressMode::Smart;
                }
                _ => opts.compress = dameng_protocol::compress::CompressMode::Off,
            }
        }
        if let Some(mrs) = query_params.get("max_row_size") {
            if let Ok(mrs) = mrs.parse::<i32>() {
                opts.max_row_size = Some(mrs);
            }
        }
        if let Some(ct) = query_params.get("connect_timeout") {
            if let Ok(ct) = ct.parse::<u64>() {
                opts.connect_timeout = Some(Duration::from_secs(ct));
            }
        }
        if let Some(ac) = query_params.get("auto_commit") {
            opts.auto_commit = ac == "true";
        }
                if let Some(an) = query_params.get("appName") {
            opts.app_name = Some(an.clone());
        }
        if let Some(on) = query_params.get("osName") {
            opts.os_name = Some(on.clone());
        }
        if let Some(st) = query_params.get("sessionTimeout") {
            if let Ok(v) = st.parse::<i32>() {
                opts.session_timeout = v;
            }
        }
        if let Some(cnc) = query_params.get("columnNameCase") {
            opts.column_name_case = match cnc.as_str() {
                "1" | "upper" | "upper_case" | "UPPER" => ColumnNameCase::Upper,
                "2" | "lower" | "lower_case" | "LOWER" => ColumnNameCase::Lower,
                _ => ColumnNameCase::Natural,
            };
        }
        if let Some(cmv) = query_params.get("compatibleMode") {
            opts.compatible_mode = match cmv.as_str() {
                "1" | "oracle" | "ORACLE" => 1,
                "2" | "mysql" | "MYSQL" => 2,
                _ => 0,
            };
        }
        if let Some(mr) = query_params.get("maxRows") {
            if let Ok(v) = mr.parse::<i64>() {
                opts.max_rows = v;
            }
        }
        if let Some(cb) = query_params.get("clobToBytes") {
            opts.clob_to_bytes = matches!(cb.as_str(), "1" | "true");
        }
        if let Some(rt) = query_params.get("readTimeout") {
            if let Ok(v) = rt.parse::<u64>() {
                opts.read_timeout = std::time::Duration::from_secs(v);
            }
        }
        if let Some(lm) = query_params.get("loginMode") {
            if let Ok(v) = lm.parse::<u8>() {
                if v <= 4 {
                    opts.login_mode = v;
                }
            }
        }
if let Some(lm) = query_params.get("lobMode").or_else(|| query_params.get("lob_mode")) {
            opts.lob_mode = match lm.as_str() {
                "1" | "locator" => dameng_types::LobMode::Locator,
                "2" | "fetchAll" | "fetch_all" => dameng_types::LobMode::FetchAll,
                other => {
                    return Err(Error::ConfigError(format!(
                        "invalid lobMode {other:?}: expected 1 (locator) or 2 (fetchAll)"
                    )))
                }
            };
        }
        if let Some(iso) = query_params.get("isolation_level") {
            if let Some(level) = match iso.as_str() {
                "read_uncommitted" => Some(IsolationLevel::ReadUncommitted),
                "read_committed" => Some(IsolationLevel::ReadCommitted),
                "repeatable_read" => Some(IsolationLevel::RepeatableRead),
                "serializable" => Some(IsolationLevel::Serializable),
                _ => None,
            } {
                opts.isolation_level = level;
            }
        }

        Ok(opts)
    }

    /// Parse query parameter string into a HashMap.
    fn parse_query_params(params: &str) -> std::collections::HashMap<String, String> {
        let mut map = std::collections::HashMap::new();
        for pair in params.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                map.insert(key.to_string(), value.to_string());
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_connect_options_new() {
        let opts = ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", "SYSDBA");
        assert_eq!(opts.host, "127.0.0.1");
        assert_eq!(opts.port, 5236);
        assert_eq!(opts.username, "SYSDBA");
        assert_eq!(opts.password, "SYSDBA");
        assert_eq!(opts.charset, None);
        assert_eq!(opts.schema, None);
        assert!(!opts.ssl);
        assert!(opts.auto_commit);
        assert_eq!(opts.isolation_level, IsolationLevel::ReadCommitted);
    }

    #[test]
    fn test_connect_options_builder() {
        let opts = ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", "SYSDBA")
            .charset("utf8")
            .schema("TEST")
            .timezone(8)
            .ssl(true)
            .max_row_size(8192)
            .connect_timeout(Duration::from_secs(30))
            .auto_commit(false)
            .isolation_level(IsolationLevel::Serializable);

        assert_eq!(opts.charset, Some("utf8".to_string()));
        assert_eq!(opts.schema, Some("TEST".to_string()));
        assert_eq!(opts.timezone, Some(8));
        assert!(opts.ssl);
        assert_eq!(opts.max_row_size, Some(8192));
        assert_eq!(opts.connect_timeout, Some(Duration::from_secs(30)));
        assert!(!opts.auto_commit);
        assert_eq!(opts.isolation_level, IsolationLevel::Serializable);
    }

    #[test]
    fn test_dsn_basic() {
        let opts =
            ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@127.0.0.1:5236/").unwrap();
        assert_eq!(opts.host, "127.0.0.1");
        assert_eq!(opts.port, 5236);
        assert_eq!(opts.username, "SYSDBA");
        assert_eq!(opts.password, "SYSDBA");
    }

    #[test]
    fn test_dsn_with_params() {
        let opts =
            ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@127.0.0.1:5236/?charset=utf8&ssl=true&auto_commit=false")
                .unwrap();
        assert_eq!(opts.charset, Some("utf8".to_string()));
        assert!(opts.ssl);
        assert!(!opts.auto_commit);
    }

    #[test]
    fn test_dsn_with_schema() {
        let opts =
            ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@127.0.0.1:5236/TEST?charset=gb18030")
                .unwrap();
        assert_eq!(opts.schema, Some("TEST".to_string()));
        assert_eq!(opts.charset, Some("gb18030".to_string()));
    }

    #[test]
    fn test_dsn_default_port() {
        let opts = ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@127.0.0.1").unwrap();
        assert_eq!(opts.host, "127.0.0.1");
        assert_eq!(opts.port, 5236);
    }
    #[test]
    fn test_dsn_new_options() {
        let opts = ConnectOptions::from_dsn(
            "dm://SYSDBA:SYSDBA@127.0.0.1:5236/?appName=myapp&osName=linux&sessionTimeout=300&columnNameCase=upper&compatibleMode=oracle&maxRows=100&clobToBytes=1",
        )
        .unwrap();
        assert_eq!(opts.app_name.as_deref(), Some("myapp"));
        assert_eq!(opts.os_name.as_deref(), Some("linux"));
        assert_eq!(opts.session_timeout, 300);
        assert_eq!(opts.column_name_case, ColumnNameCase::Upper);
        assert_eq!(opts.compatible_mode, 1);
        assert_eq!(opts.max_rows, 100);
        assert!(opts.clob_to_bytes);
    }


    #[test]
    fn test_dsn_isolation_level() {
        let opts =
            ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@127.0.0.1:5236/?isolation_level=serializable")
                .unwrap();
        assert_eq!(opts.isolation_level, IsolationLevel::Serializable);
    }

    #[test]
    fn test_dsn_invalid_scheme() {
        let result = ConnectOptions::from_dsn("mysql://SYSDBA:SYSDBA@127.0.0.1:5236/");
        assert!(result.is_err());
    }

    #[test]
    fn test_dsn_missing_host() {
        let result = ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@");
        assert!(result.is_err());
    }

    #[test]
    fn test_dsn_connect_timeout() {
        let opts =
            ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@127.0.0.1:5236/?connect_timeout=60")
                .unwrap();
        assert_eq!(opts.connect_timeout, Some(Duration::from_secs(60)));
    }

    #[test]
    fn test_dsn_max_row_size() {
        let opts =
            ConnectOptions::from_dsn("dm://SYSDBA:SYSDBA@127.0.0.1:5236/?max_row_size=16384")
                .unwrap();
        assert_eq!(opts.max_row_size, Some(16384));
    }
}
