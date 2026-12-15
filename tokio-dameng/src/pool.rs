//! Async connection pool for tokio-dameng.
//!
//! Provides a simple, tokio-native connection pool without external pooling
//! dependencies. Uses `std::sync::Mutex<Vec<_>>` for idle pool management
//! (since Drop is synchronous) with a `Semaphore` to limit concurrent connections.
//!
//! Liveness follows `database/sql` rather than probing on every checkout:
//! a connection is probed (`SELECT 1 FROM DUAL`) only after it sat idle for
//! [`PoolConfig::validate_after`], and one older than
//! [`PoolConfig::max_lifetime`] is recycled. A connection that fails on the
//! network is discarded, and when that happens on the first operation after
//! checkout (it was already dead when handed out) the operation is retried
//! once on a fresh connection — `driver.ErrBadConn` semantics.
//!
//! # Example
//!
//! ```no_run
//! use tokio_dameng::config::ConnectOptions;
//! use tokio_dameng::pool::{Pool, PoolConfig};
//!
//! # async fn run() {
//! let opts = ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", "SYSDBA");
//! let pool = Pool::new(opts, PoolConfig::default());
//! let mut conn = pool.get().await.unwrap();
//! let rs = conn.query("SELECT 1 FROM DUAL").await.unwrap();
//! drop(conn); // Returns connection to pool
//! # }
//! ```

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::client::Client;
use crate::config::ConnectOptions;
use crate::error::{Error, Result};

/// Run an operation on the pooled connection. When the FIRST operation
/// after checkout fails on the network, the connection was already dead
/// when handed out, so it is replaced and the operation retried once
/// (`driver.ErrBadConn` semantics). Later failures are surfaced as-is: the
/// statement may have reached the server.
macro_rules! pooled_op {
    ($self:ident, $body:expr) => {{
        match $body {
            Ok(v) => {
                $self.fresh = false;
                Ok(v)
            }
            Err(e) if $self.fresh && $self.dead(&e) => {
                $self.replace_dead_connection().await?;
                $body
            }
            Err(e) => Err(e),
        }
    }};
}

/// A checked-out connection from the pool.
///
/// Automatically returns the connection to the idle pool when dropped, unless
/// it must be discarded (operation dropped mid-flight, network failure).
/// The semaphore permit was forgotten (not auto-released) so it is added back
/// in Drop.
pub struct PooledConnection {
    conn: Option<Client>,
    /// Options the connection was created with; used to replace a dead one.
    opts: ConnectOptions,
    /// No operation has succeeded on this checkout yet.
    fresh: bool,
    /// When the underlying connection was established (max_lifetime).
    created_at: Instant,
    semaphore: Arc<Semaphore>,
    return_to_pool: Option<Arc<StdMutex<Vec<IdleConnection>>>>,
}

impl PooledConnection {
    fn conn(&mut self) -> &mut Client {
        self.conn.as_mut().expect("pooled connection")
    }

    fn dead(&self, e: &Error) -> bool {
        e.is_connection_error() || self.conn.as_ref().is_some_and(|c| c.is_closed())
    }

    /// Drop the dead connection (it is never returned to the pool) and
    /// establish a new one under the same pool slot.
    async fn replace_dead_connection(&mut self) -> Result<()> {
        self.conn = None;
        self.conn = Some(Client::connect_with(&self.opts).await?);
        self.fresh = false;
        self.created_at = Instant::now();
        Ok(())
    }

    /// Execute a SQL SELECT query and return the result set.
    pub async fn query(&mut self, sql: &str) -> Result<crate::row::ResultSet> {
        pooled_op!(self, self.conn().query(sql).await)
    }

    /// Execute a DML/DDL statement and return the affected row count.
    pub async fn execute(&mut self, sql: &str) -> Result<u64> {
        pooled_op!(self, self.conn().execute(sql).await)
    }

    /// Begin a transaction.
    pub async fn begin(&mut self) -> Result<()> {
        pooled_op!(self, self.conn().begin().await)
    }

    /// Commit the current transaction.
    pub async fn commit(&mut self) -> Result<()> {
        pooled_op!(self, self.conn().commit().await)
    }

    /// Roll back the current transaction.
    pub async fn rollback(&mut self) -> Result<()> {
        pooled_op!(self, self.conn().rollback().await)
    }

    /// Explicit liveness check (`SELECT 1 FROM DUAL`), go-dm `Ping`.
    pub async fn ping(&mut self) -> bool {
        self.conn().query("SELECT 1 FROM DUAL").await.is_ok()
    }

    /// Execute DML with dynamic parameters.
    pub async fn execute_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<u64> {
        pooled_op!(self, self.conn().execute_with_params(sql, params).await)
    }

    /// Execute SELECT with dynamic parameters.
    pub async fn query_with_params(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<crate::row::ResultSet> {
        pooled_op!(self, self.conn().query_with_params(sql, params).await)
    }

    /// Fetch more rows from a result set.
    pub async fn fetch_more(
        &mut self,
        result_set: &mut crate::row::ResultSet,
        start_row: usize,
        prefetch_bytes: i32,
    ) -> Result<u64> {
        pooled_op!(
            self,
            self.conn().fetch_more(result_set, start_row, prefetch_bytes).await
        )
    }

    /// Set transaction isolation level.
    pub async fn set_isolation(
        &mut self,
        level: dameng_protocol::message::isolation::IsolationLevel,
    ) -> Result<()> {
        pooled_op!(self, self.conn().set_isolation(level).await)
    }

    /// Read LOB data from a LOB locator.
    pub async fn read_lob(&mut self, locator: &dameng_types::LobLocator) -> Result<Vec<u8>> {
        pooled_op!(self, self.conn().read_lob(locator).await)
    }

    /// Call a stored procedure; cursor OUT parameters come back as result
    /// sets in parameter order (see [`Client::call`]).
    pub async fn call(
        &mut self,
        sql: &str,
        params: &[&dyn dameng_types::ToDmValue],
    ) -> Result<Vec<crate::row::ResultSet>> {
        pooled_op!(self, self.conn().call(sql, params).await)
    }

    /// Advance to the next result set (see [`Client::next_result_set`]).
    pub async fn next_result_set(&mut self, rs: &mut crate::row::ResultSet) -> Result<bool> {
        pooled_op!(self, self.conn().next_result_set(rs).await)
    }

    /// Fetch and decode an out-of-row composite value (ARRAY / CLASS / RECORD).
    pub async fn read_composite(
        &mut self,
        locator: &dameng_types::LobLocator,
        desc: &dameng_types::TypeDescriptor,
    ) -> Result<dameng_types::DmValue> {
        pooled_op!(self, self.conn().read_composite(locator, desc).await)
    }

    /// Length of a LOB in bytes (BLOB) or characters (CLOB) (see [`Client::lob_length`]).
    pub async fn lob_length(&mut self, locator: &dameng_types::LobLocator) -> Result<i64> {
        pooled_op!(self, self.conn().lob_length(locator).await)
    }

    /// Read one chunk of a LOB (see [`Client::read_lob_chunk`]).
    pub async fn read_lob_chunk(
        &mut self,
        locator: &dameng_types::LobLocator,
        offset: u64,
        len: usize,
    ) -> Result<dameng_types::LobChunk> {
        pooled_op!(self, self.conn().read_lob_chunk(locator, offset, len).await)
    }

    /// Overwrite part of a LOB (see [`Client::write_lob`]).
    pub async fn write_lob(
        &mut self,
        locator: &mut dameng_types::LobLocator,
        offset: u64,
        data: impl AsRef<[u8]>,
    ) -> Result<u64> {
        pooled_op!(self, self.conn().write_lob(locator, offset, data.as_ref()).await)
    }

    /// Cut a LOB down to a length (see [`Client::truncate_lob`]).
    pub async fn truncate_lob(&mut self, locator: &mut dameng_types::LobLocator, len: u64) -> Result<()> {
        pooled_op!(self, self.conn().truncate_lob(locator, len).await)
    }

    /// Output parameter values of the last `call` (see [`Client::output_values`]).
    pub fn output_values(&mut self) -> Result<Vec<Option<dameng_types::DmValue>>> {
        self.conn().output_values()
    }

    /// Read output parameters from a stored procedure call.
    pub fn read_output_params(
        &self,
        params: &[dameng_protocol::message::BindParam],
    ) -> Vec<(i32, Vec<u8>)> {
        self.conn.as_ref().unwrap().read_output_params(params)
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        // Return connection to idle pool (using std::sync::Mutex for sync Drop).
        // Flag connections returned with an open transaction — Pool::get()
        // rolls them back and restores auto-commit before reuse (mirrors
        // database/sql pinning a conn while a Tx is open).
        if let Some(mut conn) = self.conn.take() {
            // Discard: an operation was dropped mid-flight (timeout!/select!/
            // abort) or the network failed — the frame stream is undefined.
            // Dropping the client closes the socket and the server session;
            // it is never handed out again.
            if !conn.in_flight && !conn.is_closed() {
                if conn.in_trx {
                    conn.needs_reset = true;
                }
                if let Some(return_to_pool) = self.return_to_pool.take() {
                    let mut idle = return_to_pool.lock().unwrap_or_else(|e| e.into_inner());
                    idle.push(IdleConnection {
                        conn,
                        returned_at: Instant::now(),
                        created_at: self.created_at,
                    });
                }
            }
        }
        // Release the semaphore permit (we forgot the Permit in get(), so it wasn't auto-released)
        self.semaphore.add_permits(1);
    }
}

/// Owns a pool slot between `Semaphore::acquire` and the hand-out of a
/// `PooledConnection`; gives the slot back when dropped before `disarm`.
struct PermitReservation {
    semaphore: Arc<Semaphore>,
    armed: bool,
}

impl PermitReservation {
    fn new(semaphore: Arc<Semaphore>) -> Self {
        Self { semaphore, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PermitReservation {
    fn drop(&mut self) {
        if self.armed {
            self.semaphore.add_permits(1);
        }
    }
}

/// An idle connection waiting for its next checkout.
struct IdleConnection {
    conn: Client,
    /// When it was last returned to the pool (validate_after).
    returned_at: Instant,
    /// When it was established (max_lifetime).
    created_at: Instant,
}

/// Connection pool configuration.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Maximum number of connections in the pool.
    pub max_size: usize,
    /// Maximum lifetime of a connection: one older than this is not handed
    /// out again (None = unlimited).
    pub max_lifetime: Option<Duration>,
    /// Timeout when waiting for a connection from the pool.
    pub wait_timeout: Duration,
    /// Probe a connection with `SELECT 1 FROM DUAL` before handing it out
    /// once it has been idle at least this long (None = never probe).
    pub validate_after: Option<Duration>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_size: 10,
            max_lifetime: Some(Duration::from_secs(300)),
            wait_timeout: Duration::from_secs(30),
            validate_after: Some(Duration::from_secs(30)),
        }
    }
}

/// Async connection pool for Dameng database.
///
/// Thread-safe and cloneable. Creates connections lazily up to `max_size`.
#[derive(Clone)]
pub struct Pool {
    config: PoolConfig,
    /// Options every pooled connection is created with (TLS, compression,
    /// timezone, schema, charset, login encryption...).
    opts: ConnectOptions,
    semaphore: Arc<Semaphore>,
    /// Idle connections; the last one returned is the next one handed out.
    idle: Arc<StdMutex<Vec<IdleConnection>>>,
}

impl Pool {
    /// Create a new connection pool. Every connection it creates uses
    /// `opts` in full (`Client::connect_with`).
    pub fn new(opts: ConnectOptions, config: PoolConfig) -> Self {
        let semaphore = Arc::new(Semaphore::new(config.max_size));
        let idle = Arc::new(StdMutex::new(Vec::new()));

        Self {
            config,
            opts,
            semaphore,
            idle,
        }
    }

    /// Get a connection from the pool.
    ///
    /// Waits up to `wait_timeout` for an available connection. Idle
    /// connections older than `max_lifetime` are recycled; one idle for at
    /// least `validate_after` is probed first and recycled when the probe
    /// fails. A new connection is created when none is left.
    pub async fn get(&self) -> Result<PooledConnection> {
        // Acquire a semaphore permit (blocks if pool is full)
        let permit = match timeout(self.config.wait_timeout, self.semaphore.acquire()).await {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => {
                return Err(Error::ConnectionFailed("Semaphore acquire failed".to_string()));
            }
            Err(_) => {
                return Err(Error::ConnectionFailed("Pool acquire timeout".to_string()));
            }
        };

        // The permit itself is forgotten so it is never auto-released: the
        // slot belongs to the PooledConnection once handed out, and its
        // Drop gives it back. Until then this reservation owns the slot — if
        // `get()` is cancelled (probe, connect) it releases it on drop
        // instead of leaking pool capacity.
        std::mem::forget(permit);
        let mut reservation = PermitReservation::new(self.semaphore.clone());

        let now = Instant::now();
        loop {
            let idle = {
                let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
                idle.pop()
            };
            let Some(entry) = idle else { break };

            if let Some(max) = self.config.max_lifetime {
                if now.duration_since(entry.created_at) >= max {
                    continue;
                }
            }
            let mut conn = entry.conn;
            // Reset a connection returned with an open transaction: roll back
            // the leaked trx and restore the pool's auto-commit default, so a
            // borrower never inherits (or commits) previous work.
            if conn.needs_reset {
                let _ = conn.rollback().await;
                conn.auto_commit = self.opts.auto_commit;
                conn.needs_reset = false;
            }
            // Liveness probe, only after a long idle (database/sql semantics).
            let idle_for = now.duration_since(entry.returned_at);
            let validate = self.config.validate_after.is_some_and(|d| idle_for >= d);
            if validate && conn.query("SELECT 1 FROM DUAL").await.is_err() {
                continue;
            }
            reservation.disarm();
            return Ok(PooledConnection {
                conn: Some(conn),
                opts: self.opts.clone(),
                fresh: true,
                created_at: entry.created_at,
                semaphore: self.semaphore.clone(),
                return_to_pool: Some(self.idle.clone()),
            });
        }

        // Create a new connection
        let conn = Client::connect_with(&self.opts).await?;

        reservation.disarm();
        Ok(PooledConnection {
            conn: Some(conn),
            opts: self.opts.clone(),
            fresh: true,
            created_at: Instant::now(),
            semaphore: self.semaphore.clone(),
            return_to_pool: Some(self.idle.clone()),
        })
    }

    /// Get the maximum pool size.
    pub fn max_size(&self) -> usize {
        self.config.max_size
    }

    /// Number of connections currently sitting idle in the pool.
    pub fn idle_len(&self) -> usize {
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Get the current number of available semaphore permits (idle + available slots).
    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("host", &self.opts.host)
            .field("port", &self.opts.port)
            .field("max_size", &self.config.max_size)
            .field("idle", &self.idle_len())
            .field("available_permits", &self.available_permits())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pool_config_default() {
        let config = PoolConfig::default();
        assert_eq!(config.max_size, 10);
        assert_eq!(config.max_lifetime, Some(Duration::from_secs(300)));
        assert_eq!(config.wait_timeout, Duration::from_secs(30));
        assert_eq!(config.validate_after, Some(Duration::from_secs(30)));
    }

    #[test]
    fn test_pool_new() {
        let pool = Pool::new(ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", "SYSDBA"), PoolConfig::default());
        assert_eq!(pool.max_size(), 10);
        assert!(pool.available_permits() > 0);
        assert_eq!(pool.idle_len(), 0);
    }

    #[test]
    fn test_pool_clone() {
        let pool = Pool::new(ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", "SYSDBA"), PoolConfig::default());
        let pool2 = pool.clone();
        assert_eq!(pool.max_size(), pool2.max_size());
    }
}
