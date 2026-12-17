//! Async client (tokio-dameng) residual-issue tests against a live server.
//!
//!   DM_TEST=1 DM_PASS=SYSDBA001 cargo test -p tokio-dameng --test async_residual
//!
//! Skips silently when DM_TEST is unset.

use dameng_types::DmValue;
use tokio_dameng::config::ConnectOptions;
use tokio_dameng::{Client, Pool, PoolConfig};

fn env(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

async fn connect() -> Result<Client, Box<dyn std::error::Error>> {
    let mut c = Client::new(&env("DM_HOST", "127.0.0.1"), env("DM_PORT", "5236").parse().unwrap_or(5236));
    c.connect(&env("DM_USER", "SYSDBA"), &env("DM_PASS", "SYSDBA001")).await?;
    Ok(c)
}

async fn connect_opts() -> Result<Client, Box<dyn std::error::Error>> {
    let mut opts = tokio_dameng::config::ConnectOptions::new(
        &env("DM_HOST", "127.0.0.1"),
        env("DM_PORT", "5236").parse().unwrap_or(5236),
        &env("DM_USER", "SYSDBA"),
        &env("DM_PASS", "SYSDBA001"),
    );
    opts.lob_inplace_write = true;
    let c = Client::connect_with(&opts).await?;
    Ok(c)
}

fn gated_rt() -> Option<tokio::runtime::Runtime> {
    if std::env::var("DM_TEST").is_err() {
        eprintln!("skip: DM_TEST not set");
        return None;
    }
    Some(tokio::runtime::Runtime::new().expect("rt"))
}

/// Issue: async read_exec_response returns ResultSet::new() for the empty-ACK
/// DML response and drops frame.update_count (header bytes 24-31), so
/// execute() always reports 0 affected rows although the server applied them
/// (sync reads the same field correctly).
#[test]
fn async_execute_returns_affected_rows() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        let _ = c.execute("DROP TABLE DM_RT_ASYNC").await;
        c.execute("CREATE TABLE DM_RT_ASYNC (ID INT)").await.expect("create");

        let n = c.execute("INSERT INTO DM_RT_ASYNC VALUES (1)").await.expect("insert");
        assert_eq!(n, 1, "INSERT must report 1 affected row");

        let n = c
            .execute("UPDATE DM_RT_ASYNC SET ID = 2 WHERE ID = 1")
            .await
            .expect("update");
        assert_eq!(n, 1, "UPDATE must report 1 affected row");

        let n = c.execute("DELETE FROM DM_RT_ASYNC").await.expect("delete");
        assert_eq!(n, 1, "DELETE must report 1 affected row");

        let _ = c.execute("DROP TABLE DM_RT_ASYNC").await;
    });
}

/// Same field loss through the parameterized path.
#[test]
fn async_execute_with_params_returns_affected_rows() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        let _ = c.execute("DROP TABLE DM_RT_APAR").await;
        c.execute("CREATE TABLE DM_RT_APAR (ID INT, NAME VARCHAR(20))").await.expect("create");

        let id = 7i32;
        let name = "async-param";
        let n = c
            .execute_with_params("INSERT INTO DM_RT_APAR VALUES (?, ?)", &[&id, &name])
            .await
            .expect("insert");
        assert_eq!(n, 1, "parameterized INSERT must report 1 affected row");

        let _ = c.execute("DROP TABLE DM_RT_APAR").await;
    });
}

/// Issue: async error text is decoded with String::from_utf8_lossy although
/// the session encoding is GB18030 on this server — Chinese error text
/// arrives as U+FFFD mojibake (sync uses decode_error_msg).
/// Trigger: primary-key violation, whose message is Chinese and deterministic.
#[test]
fn async_error_text_is_decoded_with_server_encoding() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        let _ = c.execute("DROP TABLE DM_RT_ERR2").await;
        c.execute("CREATE TABLE DM_RT_ERR2 (ID INT PRIMARY KEY)").await.expect("create");
        c.execute("INSERT INTO DM_RT_ERR2 VALUES (1)").await.expect("first insert");
        let r = c.execute("INSERT INTO DM_RT_ERR2 VALUES (1)").await;
        let err = r.expect_err("duplicate primary key must fail");
        let msg = format!("{err}");
        assert!(
            !msg.contains('\u{FFFD}'),
            "server error text must be decoded with the session encoding, got {msg:?}"
        );
        let _ = c.execute("DROP TABLE DM_RT_ERR2").await;
    });
}

/// Issue: the pool hands out connections with open transactions and never
/// resets auto_commit on release (pool.rs Drop pushes the client back as-is).
/// Observable: a dropped PooledConnection leaks an uncommitted INSERT, and
/// the next borrower's COMMIT lands the previous user's work.
#[test]
fn pool_release_resets_uncommitted_transaction_state() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let opts = ConnectOptions::new(
            &env("DM_HOST", "127.0.0.1"),
            env("DM_PORT", "5236").parse().unwrap_or(5236),
            &env("DM_USER", "SYSDBA"),
            &env("DM_PASS", "SYSDBA001"),
            )
            .auto_commit(true);
        let pool = Pool::new(
            opts,
            PoolConfig {
                max_size: 2,
                wait_timeout: std::time::Duration::from_secs(5),
                ..Default::default()
            },
        );

        let _ = pool.get().await.unwrap().execute("DROP TABLE DM_RT_POOL").await;
        pool.get()
            .await
            .unwrap()
            .execute("CREATE TABLE DM_RT_POOL (ID INT)")
            .await
            .expect("create");

        // Borrower 1 opens a transaction, inserts, and drops the connection
        // WITHOUT committing.
        {
            let mut c1 = pool.get().await.expect("c1");
            c1.begin().await.expect("begin");
            c1.execute("INSERT INTO DM_RT_POOL VALUES (1)").await.expect("insert");
            // dropped without commit
        }

        // Borrower 2 gets (the same) connection, does plain auto-commit work.
        let mut c2 = pool.get().await.expect("c2");
        c2.execute("INSERT INTO DM_RT_POOL VALUES (2)").await.expect("insert b");
        c2.commit().await.expect("commit b");
        drop(c2);

        // Server-side truth via a fresh, un-pooled client.
        let mut raw = connect().await.expect("raw");
        let rs = raw.query("SELECT COUNT(*) FROM DM_RT_POOL").await.expect("count");
        let n = rs.first().unwrap().get_i32(0).expect("n");
        // Correct pool semantics: borrower 1's open transaction is rolled back
        // on release, so only borrower 2's committed row survives. With the
        // current leak, borrower 2's commit also lands borrower 1's row (n=2).
        assert_eq!(n, 1, "uncommitted work of a dropped borrower must not leak");

        let _ = raw.execute("DROP TABLE DM_RT_POOL").await;
    });
}

#[test]
fn async_smoke_query_roundtrip() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        let rs = c.query("SELECT 1 FROM DUAL").await.expect("select");
        assert_eq!(rs.first().unwrap().get_i32(0).unwrap(), 1);
    });
}

/// Migrated feature 1 — prepared-statement cache (go-dm m.go:105-112,
/// u.go:538-616): repeated execute_with_params on the same SQL must reuse
/// the cached statement and stay correct; distinct SQLs get distinct
/// entries; cross-statement binds remain addressable.
#[test]
fn async_stmt_cache_reuses_prepared_statements() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        let _ = c.execute("DROP TABLE DM_RT_ACACHE").await;
        c.execute("CREATE TABLE DM_RT_ACACHE (ID INT, NAME VARCHAR(20))")
            .await
            .expect("create");
        let sql = "INSERT INTO DM_RT_ACACHE VALUES (?, ?)";

        for i in 0..5 {
            let n = c
                .execute_with_params(sql, &[&i, &format!("name{i}")])
                .await
                .expect("cached insert");
            assert_eq!(n, 1);
        }
        assert_eq!(c.pstmt_cache_len(), 1, "identical SQL must hit one cache entry");

        let n = c
            .execute_with_params("INSERT INTO DM_RT_ACACHE (ID) VALUES (?)", &[&99])
            .await
            .expect("second sql insert");
        assert_eq!(n, 1);
        assert_eq!(c.pstmt_cache_len(), 2, "distinct SQL must get its own entry");

        let rs = c
            .query("SELECT COUNT(*), MIN(NAME), MAX(ID) FROM DM_RT_ACACHE")
            .await
            .expect("verify");
        let row = rs.first().unwrap();
        assert_eq!(row.get_i32(0).unwrap(), 6);
        assert_eq!(row.get_str(1).unwrap(), "name0");
        assert_eq!(row.get_i32(2).unwrap(), 99);
        let _ = c.execute("DROP TABLE DM_RT_ACACHE").await;
    });
}

/// Migrated feature 4 — compression (go-dm f.go, a.go:63-135): a
/// smart-compress session must connect and round-trip DML + SELECT with
/// large compressed responses decoded transparently.
#[test]
fn async_compressed_session_roundtrip() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let host = env("DM_HOST", "127.0.0.1");
        let port = env("DM_PORT", "5236").parse().unwrap_or(5236);
        let opts = tokio_dameng::ConnectOptions::new(&host, port, &env("DM_USER", "SYSDBA"), &env("DM_PASS", "SYSDBA001"))
            .compress_smart();
        let mut c = tokio_dameng::Client::connect_with(&opts)
            .await
            .expect("smart-compress connect");

        let _ = c.execute("DROP TABLE DM_RT_ACMP").await;
        c.execute("CREATE TABLE DM_RT_ACMP (ID INT, TXT VARCHAR(100))")
            .await
            .expect("create");
        for i in 0..50 {
            let n = c
                .execute_with_params("INSERT INTO DM_RT_ACMP VALUES (?, ?)", &[&i, &"x".repeat(100)])
                .await
                .expect("compressed insert");
            assert_eq!(n, 1);
        }
        let rs = c
            .query("SELECT COUNT(*), MAX(TXT) FROM DM_RT_ACMP WHERE ID < 1000")
            .await
            .expect("compressed select");
        let row = rs.first().unwrap();
        assert_eq!(row.get_i32(0).unwrap(), 50);
        assert_eq!(row.get_str(1).unwrap().len(), 100);
        let _ = c.execute("DROP TABLE DM_RT_ACMP").await;
    });
}

/// go-dm gap #1: a parameterized SELECT must be FETCH-paginated like a
/// parameter-less one. The BIND_EXEC2 frame was sent with an all-zero opts
/// area (maxRows = 0), so the server finished the statement after the
/// inline batch and only 1 of 5000 rows came back.
#[test]
fn parameterized_select_is_paginated() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        for _ in 0..2 {
            let rs = c
                .query_with_params(
                    "SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= ?",
                    &[&5000i32],
                )
                .await
                .expect("parameterized select");
            assert_eq!(rs.rows.len(), 5000, "every row must be fetched");
            for (i, row) in rs.into_iter().enumerate() {
                let l: i32 = row.get(0).unwrap();
                let d: i32 = row.get(1).unwrap();
                assert_eq!(l, (i + 1) as i32, "LEVEL at {i}");
                assert_eq!(d, 2 * l, "LEVEL*2 at {i}");
            }
        }
    });
}

/// go-dm gap #2: a query future dropped mid-flight (timeout!/select!/abort)
/// leaves the frame stream undefined. The connection must be discarded:
/// the bare client fails fast on its next use instead of reading leftover
/// frames, and the pool never hands such a connection out again.
#[test]
fn cancelled_query_discards_connection() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        // Bare client.
        let mut c = connect().await.expect("connect");
        let big = "SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= 20000";
        tokio::select! {
            r = c.query(big) => panic!("query finished before the cancel: {r:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
        }
        let err = c.query("SELECT 1 FROM DUAL").await.expect_err("must fail fast");
        assert!(err.to_string().contains("cancelled mid-flight"), "{err}");
        assert!(c.query("SELECT 1 FROM DUAL").await.is_err(), "stays closed");

        // Pool: abort a task in the middle of a large result set, then make
        // sure the next borrower gets a sound connection.
        let opts = ConnectOptions::new(
            &env("DM_HOST", "127.0.0.1"),
            env("DM_PORT", "5236").parse().unwrap_or(5236),
            &env("DM_USER", "SYSDBA"),
            &env("DM_PASS", "SYSDBA001"),
        )
        .auto_commit(true);
        let pool = Pool::new(
            opts.clone(),
            PoolConfig { max_size: 1, ..Default::default() },
        );
        for _ in 0..3 {
            let p = pool.clone();
            let h = tokio::spawn(async move {
                let mut c = p.get().await.expect("get");
                c.query(big).await.map(|rs| rs.rows.len())
            });
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.abort();
            assert!(h.await.is_err(), "task was aborted mid-flight");

            let mut c = pool.get().await.expect("get after abort");
            let rs = c.query("SELECT 1 FROM DUAL").await.expect("sound connection");
            assert_eq!(rs.first().unwrap().get_i32(0).unwrap(), 1);
        }
    });
}

/// go-dm gap #3: the pool creates every connection from `ConnectOptions`,
/// so TLS / compression / timezone / schema / login-encryption settings
/// reach pooled connections too. Observable through `auto_commit(false)`:
/// a pooled INSERT must stay uncommitted.
#[test]
fn pool_honours_connect_options() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let opts = ConnectOptions::new(
            &env("DM_HOST", "127.0.0.1"),
            env("DM_PORT", "5236").parse().unwrap_or(5236),
            &env("DM_USER", "SYSDBA"),
            &env("DM_PASS", "SYSDBA001"),
        )
        .auto_commit(false)
        .login_encrypt(true);
        let pool = Pool::new(
            opts.clone(),
            PoolConfig { max_size: 1, ..Default::default() },
        );
        let mut c = pool.get().await.expect("get");
        c.execute("CREATE TABLE DM_RT_OPTX (ID INT)").await.expect("ddl");
        c.execute("INSERT INTO DM_RT_OPTX VALUES (1)").await.expect("insert");

        // Another session must not see the row.
        let other = Client::connect_with(&opts).await.expect("second session");
        let mut other = other;
        let rs = other.query("SELECT COUNT(*) FROM DM_RT_OPTX").await.expect("count");
        let n: i32 = rs.first().unwrap().get_i32(0).unwrap();
        assert_eq!(n, 0, "pooled connection committed despite auto_commit(false)");

        c.rollback().await.expect("rollback");
        let _ = c.execute("DROP TABLE DM_RT_OPTX").await;
    });
}

/// go-dm gap #5: server errors carry a machine-readable code and the
/// server's text (decoded with the session encoding), go-dm DmError style.
#[test]
fn server_error_is_structured() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        let err = c.query("SELECT * FROM DM_RT_NO_SUCH_TABLE").await.expect_err("must fail");
        assert!(err.is_code(-2106), "{err}");
        assert_eq!(err.code(), Some(-2106));
        let text = err.to_string();
        assert!(text.starts_with("server error -2106: "), "{text}");
        assert!(text.contains("DM_RT_NO_SUCH_TABLE"), "{text}");
        match &err {
            tokio_dameng::Error::ServerError(se) => assert_eq!(se.code, -2106),
            other => panic!("expected ServerError, got {other:?}"),
        }
    });
}

/// Session id of the connection running this query: the statement text itself
/// carries the marker, so `V$SESSIONS.SQL_TEXT` identifies our own session.
async fn own_session_id(c: &mut tokio_dameng::pool::PooledConnection, marker: &str) -> i64 {
    let sql = format!("SELECT SESS_ID FROM V$SESSIONS WHERE SQL_TEXT LIKE '%{marker}%'");
    let rs = c.query(&sql).await.expect("session id query");
    let sid: i64 = rs.first().unwrap().get(0).expect("SESS_ID");
    sid
}

/// Close another session's server process from a separate connection.
async fn close_session(sid: i64) {
    let mut killer = connect().await.expect("killer connect");
    killer.execute(&format!("CALL SP_CLOSE_SESSION({sid})")).await.expect("close session");
}

fn single_pool(validate_after: Option<std::time::Duration>, max_lifetime: Option<std::time::Duration>) -> Pool {
    let opts = ConnectOptions::new(
        &env("DM_HOST", "127.0.0.1"),
        env("DM_PORT", "5236").parse().unwrap_or(5236),
        &env("DM_USER", "SYSDBA"),
        &env("DM_PASS", "SYSDBA001"),
    )
    .auto_commit(true);
    Pool::new(
        opts,
        PoolConfig { max_size: 1, validate_after, max_lifetime, ..Default::default() },
    )
}

/// go-dm gap #4 (database/sql semantics): checkout does not probe, but a
/// connection that was already dead when handed out is replaced and the
/// first operation retried once, instead of the caller seeing the failure.
#[test]
fn dead_idle_connection_is_replaced_on_first_use() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let pool = single_pool(None, None);
        let marker = format!("DM_RT_MARK_{}{}", std::process::id(), "A");
        let sid = {
            let mut c = pool.get().await.expect("first get");
            own_session_id(&mut c, &marker).await
        };
        assert_eq!(pool.idle_len(), 1, "connection returned to the pool");
        close_session(sid).await;

        let mut c = pool.get().await.expect("get after session kill");
        let rs = c.query("SELECT 1 FROM DUAL").await.expect("retried on a fresh connection");
        assert_eq!(rs.first().unwrap().get::<i32>(0).unwrap(), 1);
        let new_sid = own_session_id(&mut c, &marker).await;
        assert_ne!(new_sid, sid, "the dead connection must have been replaced");
    });
}

/// A connection idle for at least `validate_after` is probed before checkout
/// and recycled when the probe fails.
#[test]
fn idle_connection_is_probed_after_validate_after() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let pool = single_pool(Some(std::time::Duration::ZERO), None);
        let marker = format!("DM_RT_MARK_{}{}", std::process::id(), "B");
        let sid = {
            let mut c = pool.get().await.expect("first get");
            own_session_id(&mut c, &marker).await
        };
        close_session(sid).await;

        // The probe at checkout fails, so a new connection is established
        // before anything is handed out.
        let mut c = pool.get().await.expect("get after session kill");
        let rs = c.query("SELECT 1 FROM DUAL").await.expect("query on a sound connection");
        assert_eq!(rs.first().unwrap().get::<i32>(0).unwrap(), 1);
        let new_sid = own_session_id(&mut c, &marker).await;
        assert_ne!(new_sid, sid);
    });
}

/// Connections older than `max_lifetime` are not handed out again.
#[test]
fn max_lifetime_recycles_connection() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let pool = single_pool(None, Some(std::time::Duration::from_millis(1)));
        let marker = format!("DM_RT_MARK_{}{}", std::process::id(), "C");
        let sid = {
            let mut c = pool.get().await.expect("first get");
            own_session_id(&mut c, &marker).await
        };
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let mut c = pool.get().await.expect("second get");
        let new_sid = own_session_id(&mut c, &marker).await;
        assert_ne!(new_sid, sid, "expired connection must be recycled");
    });
}

/// An empty result set (descriptors only, no rows) must yield zero rows —
/// the descriptors used to be walked as one all-NULL garbage row, so
/// `for row in rs` ran once and typed accessors failed with "column is NULL".
#[test]
fn empty_result_set_has_no_rows() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        let rs = c.query("SELECT 1 AS ID, 'x' AS N FROM DUAL WHERE 1 = 0").await.expect("query");
        assert_eq!(rs.columns.len(), 2);
        assert_eq!(rs.rows.len(), 0, "empty result must have no rows");
        let rs = c
            .query_with_params("SELECT LEVEL FROM DUAL WHERE 1 = 0 CONNECT BY LEVEL <= ?", &[&10i32])
            .await
            .expect("parameterized query");
        assert_eq!(rs.rows.len(), 0);
        // The next query on the same (pooled) statement handle still works.
        let rs = c.query("SELECT 1 FROM DUAL").await.expect("query");
        assert_eq!(rs.rows.len(), 1);
    });
}

    async fn setup(c: &mut Client) {
        let _ = c.execute("DROP TABLE DM_RT_CT").await;
        for t in ["DM_RT_CT_PERSON_ARR", "DM_RT_CT_BIG_ARR", "DM_RT_CT_PERSON", "DM_RT_CT_INT_ARR"] {
            let _ = c.execute(&format!("DROP TYPE {t}")).await;
        }
        c.execute("CREATE TYPE DM_RT_CT_INT_ARR AS VARRAY(10) OF INT").await.expect("type int arr");
        c.execute("CREATE TYPE DM_RT_CT_PERSON AS OBJECT (NAME VARCHAR(20), AGE INT)").await.expect("type person");
        c.execute("CREATE TYPE DM_RT_CT_PERSON_ARR AS VARRAY(5) OF DM_RT_CT_PERSON").await.expect("type person arr");
        c.execute("CREATE TYPE DM_RT_CT_BIG_ARR AS VARRAY(100) OF VARCHAR(200)").await.expect("type big arr");
        c.execute(
            "CREATE TABLE DM_RT_CT (
                ID INT, A DM_RT_CT_INT_ARR, P DM_RT_CT_PERSON,
                PA DM_RT_CT_PERSON_ARR, BIG DM_RT_CT_BIG_ARR)",
        ).await.expect("create");
        c.execute(
            "INSERT INTO DM_RT_CT VALUES (1, DM_RT_CT_INT_ARR(1,2,3), DM_RT_CT_PERSON('alice', 30),
                DM_RT_CT_PERSON_ARR(DM_RT_CT_PERSON('bob', 1), DM_RT_CT_PERSON('carol', 2)), NULL)",
        ).await.expect("insert 1");
        c.execute(
            "INSERT INTO DM_RT_CT VALUES (2, DM_RT_CT_INT_ARR(), DM_RT_CT_PERSON('dave', NULL),
                DM_RT_CT_PERSON_ARR(), NULL)",
        ).await.expect("insert 2");
        let mut items: Vec<String> = (1..=10).map(|i| format!("'{}_{i}'", "x".repeat(190))).collect();
        items.push("'end'".to_string());
        c.execute(&format!(
            "INSERT INTO DM_RT_CT VALUES (3, NULL, NULL, NULL, DM_RT_CT_BIG_ARR({}))",
            items.join(",")
        )).await.expect("insert 3");
        c.execute("COMMIT").await.expect("commit");
    }

    /// go-dm gap #7 (batch 2): composite columns — ARRAY / VARRAY, CLASS
    /// (object) and nested arrays. A composite column is reported as BLOB
    /// with scale 5 and its descriptor is followed by a TypeDescriptor; the
    /// cell is a LOB head (in-row for small values, a locator otherwise).
    #[test]
    fn composite_array_and_record_columns_decode() {
        let Some(rt) = gated_rt() else { return };
        rt.block_on(async move {
            let mut c = connect().await.expect("connect");
            setup(&mut c).await;

            let rs = c.query("SELECT * FROM DM_RT_CT ORDER BY ID").await.expect("select");
            assert_eq!(rs.columns.len(), 5);
            assert!(rs.columns[0].type_desc.is_none(), "INT column has no type descriptor");
            assert!(rs.columns[1].type_desc.is_some(), "composite column carries one");
            assert_eq!(rs.rows.len(), 3);

            // In-row values.
            let r1 = &rs.rows[0];
            assert_eq!(r1.get_str(0).unwrap(), "1");
            assert_eq!(r1.get_str(1).unwrap(), "DM_RT_CT_INT_ARR(1,2,3)");
            assert_eq!(r1.get_str(2).unwrap(), "DM_RT_CT_PERSON(alice,30)");
            assert_eq!(
                r1.get_str(3).unwrap(),
                "DM_RT_CT_PERSON_ARR(DM_RT_CT_PERSON(bob,1),DM_RT_CT_PERSON(carol,2))"
            );
            match r1.get(1, &rs.columns) {
                Some(dameng_types::DmValue::Array { items, .. }) => {
                    assert_eq!(items.len(), 3);
                    assert!(matches!(&items[2], dameng_types::DmValue::Int(3)));
                }
                other => panic!("expected array, got {other:?}"),
            }
            match r1.get(2, &rs.columns) {
                Some(dameng_types::DmValue::Struct { fields, .. }) => {
                    assert!(matches!(&fields[0], dameng_types::DmValue::Text(s) if s == "alice"));
                    assert!(matches!(&fields[1], dameng_types::DmValue::Int(30)));
                }
                other => panic!("expected struct, got {other:?}"),
            }
            assert!(matches!(
                r1.get(3, &rs.columns),
                Some(dameng_types::DmValue::Array { ref items, .. }) if items.len() == 2
                    && matches!(items[0], dameng_types::DmValue::Struct { .. })
            ));

            // Empty collections and a NULL field.
            let r2 = &rs.rows[1];
            assert_eq!(r2.get_str(1).unwrap(), "DM_RT_CT_INT_ARR()");
            assert_eq!(r2.get_str(2).unwrap(), "DM_RT_CT_PERSON(dave,NULL)");
            assert_eq!(r2.get_str(3).unwrap(), "DM_RT_CT_PERSON_ARR()");
            assert!(matches!(
                r2.get(2, &rs.columns),
                Some(dameng_types::DmValue::Struct { ref fields, .. }) if matches!(&fields[1], dameng_types::DmValue::Null)
            ));

            // NULL composite columns and an out-of-row value.
            let r3 = &rs.rows[2];
            assert!(r3.is_null(1) && r3.is_null(2) && r3.is_null(3));
            let desc = rs.columns[4].type_desc.as_ref().expect("descriptor");
            let locator = match r3.get(4, &rs.columns) {
                Some(dameng_types::DmValue::LobLocator(loc)) => loc,
                other => panic!("large composite value must be an out-of-row locator, got {other:?}"),
            };
            assert!(r3.get_str(4).unwrap_err().to_string().contains("out-of-row"));
            let big = c.read_composite(&locator, desc).await.expect("read composite");
            let text = dameng_types::complex::complex_text(&big).expect("text");
            assert!(text.starts_with("DM_RT_CT_BIG_ARR("), "{text}");
            assert!(text.ends_with(",end)"), "{text}");
            match &big {
                dameng_types::DmValue::Array { items, .. } => {
                    assert_eq!(items.len(), 11);
                    assert!(matches!(&items[10], dameng_types::DmValue::Text(s) if s == "end"));
                }
                other => panic!("{other:?}"),
            }

            // A plain query on the same connection still parses correctly.
            let rs = c.query("SELECT 1 AS ID, 'x' AS N FROM DUAL").await.expect("plain select");
            assert_eq!(rs.rows[0].get_str(1).unwrap(), "x");

            let _ = c.execute("DROP TABLE DM_RT_CT").await;
            for t in ["DM_RT_CT_PERSON_ARR", "DM_RT_CT_BIG_ARR", "DM_RT_CT_PERSON", "DM_RT_CT_INT_ARR"] {
                let _ = c.execute(&format!("DROP TYPE {t}")).await;
            }
        });
}

    /// Procedures used by the stored-procedure tests; created fresh each time.
    async fn create_procedures(c: &mut Client) {
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_TWO AS BEGIN SELECT 1 AS A FROM DUAL UNION ALL SELECT 11 FROM DUAL; SELECT 2 AS B FROM DUAL; END;").await.expect("create two");
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_CUR(P OUT CURSOR, N IN INT) AS BEGIN OPEN P FOR SELECT LEVEL AS ID, 'name' || LEVEL AS NAME FROM DUAL CONNECT BY LEVEL <= N ORDER BY LEVEL; END;").await.expect("create cur");
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_MULTI(A OUT CURSOR, N IN INT, B OUT CURSOR) AS BEGIN OPEN A FOR SELECT LEVEL AS X FROM DUAL CONNECT BY LEVEL <= N; OPEN B FOR SELECT 'b' AS Y, N AS Z FROM DUAL; END;").await.expect("create multi");
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_PLAIN(N IN INT, TOTAL OUT INT) AS BEGIN SELECT COUNT(*) INTO TOTAL FROM DUAL CONNECT BY LEVEL <= N; END;").await.expect("create plain");
    }

    async fn drop_procedures(c: &mut Client) {
        for p in ["DM_RT_SP_TWO", "DM_RT_SP_CUR", "DM_RT_SP_MULTI", "DM_RT_SP_PLAIN"] {
            let _ = c.execute(&format!("DROP PROCEDURE {p}"));
        }
    }

    fn texts(rs: &tokio_dameng::ResultSet) -> Vec<Vec<String>> {
        rs.rows
            .iter()
            .map(|r| (0..rs.columns.len()).map(|i| r.get_str(i).unwrap_or_default()).collect())
            .collect()
    }

    /// Multiple result sets: a procedure body with two SELECTs answers with
    /// the first result set and the code -7036 ("more follow"); each
    /// `next_result_set` fetches the next one, and the last call reports the
    /// end. Before, the CALL failed with "server error -7036".
    #[test]
    fn procedure_with_multiple_result_sets() {
        let Some(rt) = gated_rt() else { return };
        rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        create_procedures(&mut c).await;

        let mut rs = c.query("CALL DM_RT_SP_TWO()").await.expect("call");
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["A"]);
        assert_eq!(texts(&rs), [["1"], ["11"]]);
        assert!(rs.more_results, "-7036 must surface as more_results");
        assert!(c.next_result_set(&mut rs).await.expect("next"), "second result set");
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["B"]);
        assert_eq!(texts(&rs), [["2"]]);
        assert!(!c.next_result_set(&mut rs).await.expect("end"), "no third result set");
        assert!(!rs.more_results);
        // The statement was released: plain queries keep working.
        let rs = c.query("SELECT 1 FROM DUAL").await.expect("follow-up");
        assert_eq!(rs.rows.len(), 1);

        // Abandoning pending result sets is fine: the next statement
        // releases the old one.
        let rs = c.query("CALL DM_RT_SP_TWO()").await.expect("call again");
        assert!(rs.more_results);
        drop(rs);
        let rs = c.query("SELECT 2 FROM DUAL").await.expect("follow-up");
        assert_eq!(texts(&rs), [["2"]]);

        drop_procedures(&mut c).await;
        });
    }

    /// Cursor OUT parameters (go-dm gap #7 batch 3): the cursor's result set
    /// is the CALL's answer; several cursors come back in parameter order,
    /// large cursors are paged, and a procedure without cursors yields none.
    #[test]
    fn cursor_out_parameters() {
        let Some(rt) = gated_rt() else { return };
        rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        create_procedures(&mut c).await;

        let sets = c.call("CALL DM_RT_SP_CUR(?, ?)", &[&None::<i32>, &300i32]).await.expect("call");
        assert_eq!(sets.len(), 1);
        let rs = &sets[0];
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["ID", "NAME"]);
        assert_eq!(rs.rows.len(), 300, "rows beyond the first batch are fetched");
        assert_eq!(texts(rs)[0], ["1", "name1"]);
        assert_eq!(texts(rs)[299], ["300", "name300"]);

        let sets = c.call("CALL DM_RT_SP_MULTI(?, ?, ?)", &[&None::<i32>, &3i32, &None::<i32>]).await.expect("call multi");
        assert_eq!(sets.len(), 2, "one result set per cursor parameter");
        assert_eq!(texts(&sets[0]), [["1"], ["2"], ["3"]]);
        assert_eq!(texts(&sets[1]), [["b", "3"]]);

        let sets = c.call("CALL DM_RT_SP_PLAIN(?, ?)", &[&7i32, &None::<i32>]).await.expect("call plain");
        assert!(sets.is_empty(), "no cursor parameters, no result sets");

        let rs = c.query("SELECT 1 FROM DUAL").await.expect("follow-up");
        assert_eq!(rs.rows.len(), 1);
        drop_procedures(&mut c).await;
        });
    }

// ===== go-dm gap #7 (composite parameters) and #8 (LOB), added together =====

/// Fixtures: collection / object / record types, a table with composite
/// columns, procedures taking and returning them, and a LOB table.
async fn setup_composite_lob_fixtures(c: &mut Client) {
    let sqls = [
        "DROP PROCEDURE DM_RT_CP_PV",
        "DROP PROCEDURE DM_RT_CP_PP",
        "DROP PROCEDURE DM_RT_CP_PO",
        "DROP PROCEDURE DM_RT_CP_PNO",
        "DROP TABLE DM_RT_CP",
        "DROP TABLE DM_RT_LB",
        "DROP TYPE DM_RT_CP_PERSON_ARR",
        "DROP TYPE DM_RT_CP_BIG",
        "DROP TYPE DM_RT_CP_PERSON",
        "DROP TYPE DM_RT_CP_INT_ARR",
        "DROP TYPE DM_RT_CP_NT",
        "DROP TYPE DM_RT_CP_REC",
        "CREATE TYPE DM_RT_CP_INT_ARR AS VARRAY(10) OF INT",
        "CREATE TYPE DM_RT_CP_PERSON AS OBJECT (NAME VARCHAR(20), AGE INT)",
        "CREATE TYPE DM_RT_CP_PERSON_ARR AS VARRAY(5) OF DM_RT_CP_PERSON",
        "CREATE TYPE DM_RT_CP_BIG AS VARRAY(100) OF VARCHAR(200)",
        "CREATE TYPE DM_RT_CP_NT AS TABLE OF VARCHAR(30)",
        "CREATE TYPE DM_RT_CP_REC AS RECORD (A INT, B VARCHAR(10))",
        "CREATE TABLE DM_RT_CP (ID INT, A DM_RT_CP_INT_ARR, P DM_RT_CP_PERSON, PA DM_RT_CP_PERSON_ARR, NT DM_RT_CP_NT, BIG DM_RT_CP_BIG)",
        "CREATE OR REPLACE PROCEDURE DM_RT_CP_PV (A IN DM_RT_CP_INT_ARR, N OUT INT) AS BEGIN N := A.COUNT; END;",
        "CREATE OR REPLACE PROCEDURE DM_RT_CP_PP (R IN DM_RT_CP_REC, N OUT INT) AS BEGIN N := R.A; END;",
        "CREATE OR REPLACE PROCEDURE DM_RT_CP_PO (P IN DM_RT_CP_PERSON, N OUT INT) AS BEGIN N := 1; END;",
        "CREATE OR REPLACE PROCEDURE DM_RT_CP_PNO (A OUT DM_RT_CP_NT) AS BEGIN A := DM_RT_CP_NT('x','y'); END;",
        "CREATE TABLE DM_RT_LB (ID INT, B BLOB, C CLOB)",
    ];
    for sql in sqls {
        // the drops fail when nothing is left over; only the creates assert
        let _ = c.execute(sql).await;
    }
}

/// The bytes of a LOB cell: inline data, or the content its locator points at.
async fn lob_bytes(c: &mut Client, v: DmValue) -> Vec<u8> {
    match v {
        DmValue::LobLocator(ref l) => c.read_lob(l).await.expect("read"),
        DmValue::Bytea(ref b) => b.clone(),
        DmValue::Text(ref s) => s.as_bytes().to_vec(),
        other => panic!("{other:?}"),
    }
}

fn cell(rs: &tokio_dameng::ResultSet, r: usize, col: usize) -> DmValue {
    rs.rows[r].get(col, &rs.columns).unwrap_or(DmValue::Null)
}

fn cell_text(rs: &tokio_dameng::ResultSet, r: usize, col: usize) -> String {
    rs.rows[r].get_str(col).unwrap_or_default()
}

/// go-dm gap #7: composite values as parameters. A composite column binds as
/// BLOB with scale 5 — magic + check descriptor + object, streamed off-row
/// past 2048 bytes — byte-identical to what go-dm sends (wire-compared).
#[test]
fn composite_parameters_bind_columns() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        setup_composite_lob_fixtures(&mut c).await;
        let person = DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text("eve".into()), DmValue::Int(41)]);
        let people = DmValue::array(
            "DM_RT_CP_PERSON_ARR",
            [DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text("frank".into()), DmValue::Null]), DmValue::Null],
        );
        let nested = DmValue::array("DM_RT_CP_NT", [DmValue::Text("中文".into()), DmValue::Null, DmValue::Text("e".into())]);
        let empty = DmValue::array("DM_RT_CP_INT_ARR", Vec::<DmValue>::new());
        let big = DmValue::array("DM_RT_CP_BIG", (1..=12).map(|i| DmValue::Text(format!("{}_{}", "y".repeat(190), i))).collect::<Vec<_>>());
        for (sql, params) in [
            ("INSERT INTO DM_RT_CP VALUES (?, ?, ?, ?, ?, ?)", vec![DmValue::Int(9), DmValue::array("DM_RT_CP_INT_ARR", [4, 5, 6]), person.clone(), people.clone(), nested.clone(), DmValue::Null]),
            ("INSERT INTO DM_RT_CP (ID, A) VALUES (?, ?)", vec![DmValue::Int(10), empty.clone()]),
            ("INSERT INTO DM_RT_CP (ID, BIG) VALUES (?, ?)", vec![DmValue::Int(11), big.clone()]),
            ("UPDATE DM_RT_CP SET NT = ? WHERE ID = 10", vec![nested.clone()]),
        ] {
            let refs: Vec<&dyn dameng_types::ToDmValue> = params.iter().map(|p| p as &dyn dameng_types::ToDmValue).collect();
            c.execute_with_params(sql, &refs).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        c.execute("COMMIT").await.expect("commit");
        let rs = c.query("SELECT ID, A, P, PA, NT, BIG FROM DM_RT_CP WHERE ID >= 9 ORDER BY ID").await.expect("select");
        assert_eq!(rs.rows.len(), 3);
        let row = |r: usize| (0..6).map(|col| cell_text(&rs, r, col)).collect::<Vec<_>>();
        let texts = row(0);
        assert_eq!(&texts[..5], ["9", "DM_RT_CP_INT_ARR(4,5,6)", "DM_RT_CP_PERSON(eve,41)",
            "DM_RT_CP_PERSON_ARR(DM_RT_CP_PERSON(frank,NULL),NULL)", "DM_RT_CP_NT(中文,NULL,e)"]);
        // a NULL composite cell has no text form
        assert!(texts[5].is_empty() || texts[5] == "NULL");
        let texts = row(1);
        assert_eq!(texts[0], "10");
        assert_eq!(texts[1], "DM_RT_CP_INT_ARR()");
        // NULL composite cells have no text form
        assert!(texts[2].is_empty() || texts[2] == "NULL");
        assert!(texts[3].is_empty() || texts[3] == "NULL");
        assert_eq!(texts[4], "DM_RT_CP_NT(中文,NULL,e)");
        assert!(texts[5].is_empty() || texts[5] == "NULL");
        // the big collection went off-row: read the locator with its descriptor
        match cell(&rs, 2, 5) {
            DmValue::LobLocator(loc) => {
                let desc = rs.columns[5].type_desc.clone().expect("descriptor");
                let v = c.read_composite(&loc, &desc).await.expect("read composite");
                let DmValue::Array { items, .. } = &v else { panic!("{v:?}") };
                assert_eq!(items.len(), 12);
                assert_eq!(items[11], DmValue::Text(format!("{}_12", "y".repeat(190))));
            }
            other => panic!("expected a locator, got {other:?}"),
        }
    });
}

/// Composite procedure parameters: a CLASS / RECORD parameter carries the
/// packed type descriptor after its bind descriptor and the bare object as
/// value; OUT values decode with the server's descriptor.
#[test]
fn composite_parameters_bind_procedures() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        setup_composite_lob_fixtures(&mut c).await;
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_CP_PI (N IN INT, M OUT INT) AS BEGIN M := N * 2; END;").await.expect("create proc");
        let cases: [(&str, DmValue, DmValue); 5] = [
            ("CALL DM_RT_CP_PI(?, ?)", DmValue::Int(21), DmValue::Int(42)),
            ("CALL DM_RT_CP_PV(?, ?)", DmValue::array("DM_RT_CP_INT_ARR", [7, 8]), DmValue::Int(2)),
            ("CALL DM_RT_CP_PP(?, ?)", DmValue::structure("DM_RT_CP_REC", [DmValue::Int(3), DmValue::Text("zz".into())]), DmValue::Int(3)),
            ("CALL DM_RT_CP_PO(?, ?)", DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text("gina".into()), DmValue::Int(50)]), DmValue::Int(1)),
            ("CALL DM_RT_CP_PNO(?)", DmValue::Null, DmValue::array("DM_RT_CP_NT", ["x", "y"])),
        ];
        for (sql, input, expected) in cases {
            let sets = if matches!(input, DmValue::Null) {
                c.call(sql, &[&None::<i32>]).await
            } else {
                c.call(sql, &[&input, &None::<i32>]).await
            }
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert!(sets.is_empty(), "{sql}");
            assert_eq!(c.output_values().expect("output values"), vec![Some(expected)], "{sql}");
        }
    });
}

/// A value that does not fit the server's descriptor is refused by the
/// driver with code 6007 (go-dm ECGO_DATA_CONVERTION_ERROR) before anything
/// reaches the server, and the connection stays usable.
#[test]
fn composite_parameter_errors_are_reported() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        setup_composite_lob_fixtures(&mut c).await;
        let too_long = DmValue::array("DM_RT_CP_INT_ARR", (1..=11).map(DmValue::Int).collect::<Vec<_>>());
        let err = c.execute_with_params("INSERT INTO DM_RT_CP (ID, A) VALUES (?, ?)", &[&1i32, &too_long]).await.expect_err("11 elements for VARRAY(10)");
        assert!(
            matches!(err, tokio_dameng::Error::ServerError(ref se) if se.code == 6007)
                || matches!(err, tokio_dameng::Error::Protocol(dameng_protocol::Error::ServerError(ref se)) if se.code == 6007),
            "{err}"
        );
        let wrong_shape = DmValue::array("DM_RT_CP_INT_ARR", [1]);
        let err = c.execute_with_params("INSERT INTO DM_RT_CP (ID, P) VALUES (?, ?)", &[&1i32, &wrong_shape]).await.expect_err("array for an object column");
        assert!(
            matches!(err, tokio_dameng::Error::ServerError(ref se) if se.code == 6007)
                || matches!(err, tokio_dameng::Error::Protocol(dameng_protocol::Error::ServerError(ref se)) if se.code == 6007),
            "{err}"
        );
        let rs = c.query("SELECT COUNT(*) FROM DM_RT_CP").await.expect("connection still usable");
        assert_eq!(cell_text(&rs, 0, 0), "0");
    });
}

/// go-dm gap #8: LOB parameters stream off-row past 2048 bytes (PUT_DATA,
/// msg 14, 16000-byte chunks), so LOBs of any size bind; a result LOB is
/// read by length, chunk or stream — bytes for a BLOB, characters for a CLOB.
#[test]
fn lob_parameters_stream_and_reads_are_chunked() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        setup_composite_lob_fixtures(&mut c).await;
        let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let text: String = "达梦dm ".repeat(2_500); // 22500 bytes, 12500 characters
        c.execute_with_params("INSERT INTO DM_RT_LB VALUES (1, ?, ?)", &[&big, &text]).await.expect("insert streamed");
        c.execute_with_params("INSERT INTO DM_RT_LB VALUES (2, ?, ?)", &[&b"small".to_vec(), &"tiny"]).await.expect("insert inline");
        c.execute("COMMIT").await.expect("commit");
        let rs = c.query("SELECT B, C FROM DM_RT_LB ORDER BY ID").await.expect("select");
        let (b, cl) = (cell(&rs, 0, 0), cell(&rs, 0, 1));
        let (DmValue::LobLocator(blob), DmValue::LobLocator(clob)) = (&b, &cl) else { panic!("{b:?} {cl:?}") };
        assert_eq!(c.lob_length(blob).await.unwrap(), 70_000, "BLOB length is in bytes");
        assert_eq!(c.lob_length(clob).await.unwrap(), 12_500, "CLOB length is in characters");
        assert_eq!(c.read_lob(blob).await.unwrap(), big);
        assert_eq!(c.read_lob(clob).await.unwrap(), text.as_bytes());
        assert_eq!(c.read_lob_chunk(blob, 1000, 10).await.unwrap().data, big[1000..1010]);
        let chunk = c.read_lob_chunk(clob, 7, 5).await.unwrap();
        assert_eq!(String::from_utf8(chunk.data).unwrap(), text.chars().skip(7).take(5).collect::<String>());
        assert!(!chunk.read_over);
        let tail = c.read_lob_chunk(blob, 69_997, 100).await.unwrap();
        assert_eq!((tail.data.len(), tail.read_over), (3, true));
        let mut streamed = Vec::new();
        let mut reader = c.lob_reader(blob);
        while let Some(part) = reader.next_chunk().await.expect("chunk") {
            streamed.extend_from_slice(&part);
        }
        assert_eq!(streamed, big);
        let mut streamed = String::new();
        let mut reader = c.lob_reader(clob);
        while let Some(part) = reader.next_chunk().await.expect("chunk") {
            streamed.push_str(std::str::from_utf8(&part).unwrap());
        }
        assert_eq!(streamed, text);
        // in-row LOBs come back as plain values
        assert_eq!(cell(&rs, 1, 0), DmValue::Bytea(b"small".to_vec()));
        assert_eq!(cell(&rs, 1, 1), DmValue::Text("tiny".into()));
    });
}

/// A LOB read from the database binds as a parameter (go-dm
/// offRowBlobBinder): the driver reads it and sends it like local data.
#[test]
fn lob_locator_binds_as_parameter() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        setup_composite_lob_fixtures(&mut c).await;
        let big: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        let text = "达梦dm ".repeat(300);
        c.execute_with_params("INSERT INTO DM_RT_LB VALUES (1, ?, ?)", &[&big, &text]).await.expect("insert");
        c.execute_with_params("INSERT INTO DM_RT_LB VALUES (2, ?, ?)", &[&b"in".to_vec(), &"row"]).await.expect("insert");
        c.execute("COMMIT").await.expect("commit");
        let rs = c.query("SELECT B, C FROM DM_RT_LB ORDER BY ID").await.expect("select");
        for (id, r) in [(11, 0usize), (12, 1)] {
            let (b, cl) = (cell(&rs, r, 0), cell(&rs, r, 1));
            assert_eq!(matches!(b, DmValue::LobLocator(_)), r == 0, "{b:?}");
            c.execute_with_params("INSERT INTO DM_RT_LB VALUES (?, ?, ?)", &[&id, &b, &cl]).await.unwrap_or_else(|e| panic!("copy {id}: {e}"));
        }
        c.execute("COMMIT").await.expect("commit");
        let rs = c.query("SELECT ID, B, C FROM DM_RT_LB WHERE ID >= 11 ORDER BY ID").await.expect("select copies");
        assert_eq!(rs.rows.len(), 2);
        assert_eq!(lob_bytes(&mut c, cell(&rs, 0, 1)).await, big);
        assert_eq!(lob_bytes(&mut c, cell(&rs, 0, 2)).await, text.as_bytes());
        assert_eq!(lob_bytes(&mut c, cell(&rs, 1, 1)).await, b"in".to_vec());
        assert_eq!(lob_bytes(&mut c, cell(&rs, 1, 2)).await, b"row".to_vec());
    });
}

/// LOBSETDATA / LOBTRUNCATE (in-place LOB writes) are REFUSED by default:
/// the frames match the official JDBC driver byte-for-byte and the server
/// acknowledges them, but from a Rust session it misapplies them (the target
/// LOB ends up emptied and the row can disappear — verified on DM
/// 8.1.2.128). The gate keeps user data safe; the optimistic flow is kept in
/// the ignored test below for future re-investigation.
#[test]
fn lob_inplace_write_refuses_by_default() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
            c.execute("DROP TABLE DM_RT_LBW").await.ok();
    c.execute("CREATE TABLE DM_RT_LBW (ID INT, B BLOB, C CLOB)").await.expect("create");
        c.execute("DELETE FROM DM_RT_LBW WHERE ID = 901").await.expect("pre-clean");
        c.execute("COMMIT").await.expect("pre-clean commit");
        let big: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let text = "达梦dm文字".repeat(2_000);
        c.execute_with_params("INSERT INTO DM_RT_LBW VALUES (901, ?, ?)", &[&big, &text]).await.expect("insert");
        c.execute("COMMIT").await.expect("commit");

        c.begin().await.expect("begin");
        let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").await.expect("select");
        let (mut b, mut cl) = (cell(&rs, 0, 0), cell(&rs, 0, 1));
        let (DmValue::LobLocator(blob), DmValue::LobLocator(clob)) = (&mut b, &mut cl) else { panic!("{b:?} {cl:?}") };
        let err = c.write_lob(blob, 2, b"XYZW").await.unwrap_err().to_string();
        assert!(err.contains("in-place LOB write is disabled"), "{err}");
        let err = c.truncate_lob(blob, 10).await.unwrap_err().to_string();
        assert!(err.contains("in-place LOB truncate is disabled"), "{err}");
        let err = c.write_lob(clob, 2, "x").await.unwrap_err().to_string();
        assert!(err.contains("in-place LOB write is disabled"), "{err}");
        // untouched: the in-transaction read still sees the original content
        let mid = c.read_lob(blob).await.expect("read");
        assert_eq!(mid.len(), 40_000);
        assert_eq!(&mid[2..6], &big[2..6]);
        c.rollback().await.expect("rollback");

        let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").await.expect("re-read");
        let persisted = lob_bytes(&mut c, cell(&rs, 0, 0)).await;
        assert_eq!(persisted, big);
        c.execute("DELETE FROM DM_RT_LBW WHERE ID = 901").await.expect("cleanup");
        c.execute("COMMIT").await.expect("cleanup commit");
    });
}

/// The optimistic in-place write flow
/// #11 EP failover (tokio): unreachable first endpoint -> second endpoint.
#[test]
fn dsn_multi_host_fails_over_to_second_endpoint() {
    if std::env::var("DM_TEST").is_err() {
        eprintln!("skip: DM_TEST not set");
        return;
    }
    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(async move {
        let dsn = format!(
            "dm://{}:{}@127.0.0.1:1,{}:{}/?loginMode=0",
            env("DM_USER", "SYSDBA"),
            env("DM_PASS", "SYSDBA001"),
            env("DM_HOST", "127.0.0.1"),
            env("DM_PORT", "5236")
        );
        let opts = tokio_dameng::config::ConnectOptions::from_dsn(&dsn).expect("dsn");
        assert_eq!(opts.hosts.len(), 2);
        assert_eq!(opts.login_mode, 0);
        let mut c = Client::connect_with(&opts).await.expect("failover connect");
        let rs = c.query("SELECT 1 FROM DUAL").await.expect("query");
        assert_eq!(rs.rows.len(), 1);
    });
}

/// #9 streaming Rows API (tokio): 150 rows (> one inline batch) stream row
/// by row across the FETCH boundary; `max_rows` caps delivery; an abandoned
/// stream defers its cursor and the next query still works.
#[test]
fn query_stream_streams_and_caps() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        c.execute("DROP TABLE DM_RT_STRM").await.ok();
        c.execute("CREATE TABLE DM_RT_STRM (ID INT)").await.expect("create");
        for i in 0..150 {
            c.execute_with_params("INSERT INTO DM_RT_STRM VALUES (?)", &[&i]).await.expect("insert");
        }
        c.commit().await.expect("commit");

        let opts = tokio_dameng::config::ConnectOptions::new(
            &env("DM_HOST", "127.0.0.1"),
            env("DM_PORT", "5236").parse().unwrap_or(5236),
            &env("DM_USER", "SYSDBA"),
            &env("DM_PASS", "SYSDBA001"),
        )
        .max_rows(10)
        .column_name_case(tokio_dameng::config::ColumnNameCase::Upper);
        let mut c = Client::connect_with(&opts).await.expect("connect");

        let mut rows = c.query_stream("SELECT ID FROM DM_RT_STRM ORDER BY ID").await.expect("stream");
        assert_eq!(rows.columns()[0].name, "ID", "columnNameCase=upper");
        let mut seen = Vec::new();
        while let Some(r) = rows.next().await.expect("row") {
            seen.push(r.get_i32(0).expect("id"));
        }
        assert_eq!(seen.len(), 10, "max_rows caps the stream");
        assert_eq!(seen[0], 0);
        drop(rows);

        // without the cap: all 150 rows stream across the batch boundary
        let mut c = Client::connect_with(
            &tokio_dameng::config::ConnectOptions::new(
                &env("DM_HOST", "127.0.0.1"),
                env("DM_PORT", "5236").parse().unwrap_or(5236),
                &env("DM_USER", "SYSDBA"),
                &env("DM_PASS", "SYSDBA001"),
            )
            .column_name_case(tokio_dameng::config::ColumnNameCase::Upper),
        )
        .await
        .expect("connect");
        let mut rows = c.query_stream("SELECT ID FROM DM_RT_STRM ORDER BY ID").await.expect("stream");
        let mut count = 0usize;
        let mut last = -1i32;
        while let Some(r) = rows.next().await.expect("row") {
            let id = r.get_i32(0).expect("id");
            assert_eq!(id, count as i32, "streaming order");
            last = id;
            count += 1;
        }
        assert_eq!(count, 150, "all rows stream across batch boundaries");
        assert_eq!(last, 149);
        drop(rows);

        // abandoned mid-stream: the next query on the same client still works
        let mut rows = c.query_stream("SELECT ID FROM DM_RT_STRM ORDER BY ID").await.expect("stream");
        let _ = rows.next().await;
        drop(rows);
        let rs = c.query("SELECT COUNT(*) FROM DM_RT_STRM").await.expect("query after abandon");
        assert_eq!(rs.rows.len(), 1);

        c.execute("DROP TABLE DM_RT_STRM").await.ok();
        c.commit().await.ok();
    });
}
/// #10/#15: connect options with wire/client behaviour (tokio mirror).
#[test]
fn connect_options_max_rows_name_case_clob_bytes() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect().await.expect("connect");
        c.execute("DROP TABLE DM_RT_OPTX").await.ok();
        c.execute("CREATE TABLE DM_RT_OPTX (ID INT, NOTE CLOB)").await.expect("create");
        for i in 0..30 {
            c.execute_with_params("INSERT INTO DM_RT_OPTX VALUES (?, ?)", &[&i, &format!("row{i}")])
                .await
                .expect("insert");
        }
        c.commit().await.expect("commit");

        let opts = tokio_dameng::config::ConnectOptions::new(
            &env("DM_HOST", "127.0.0.1"),
            env("DM_PORT", "5236").parse().unwrap_or(5236),
            &env("DM_USER", "SYSDBA"),
            &env("DM_PASS", "SYSDBA001"),
        )
        .max_rows(10)
        .column_name_case(tokio_dameng::config::ColumnNameCase::Upper)
        .clob_to_bytes(true);
        let mut c = Client::connect_with(&opts).await.expect("connect");

        let rs = c.query("SELECT ID, NOTE FROM DM_RT_OPTX ORDER BY ID").await.expect("query");
        assert_eq!(rs.rows.len(), 10, "max_rows must cap the fetch loop");
        assert_eq!(rs.columns[1].name, "NOTE", "columnNameCase=upper");
        let note = cell(&rs, 0, 1);
        assert_eq!(note, DmValue::Bytea(b"row0".to_vec()), "clobToBytes returns bytes");

        c.execute("DROP TABLE DM_RT_OPTX").await.ok();
        c.commit().await.ok();
    });
}

/// The optimistic in-place write flow (JDBC-shaped frames: clientType-2
/// login, 31-byte LOBGETLEN ping, long-LOB LOBSETDATA/LOBTRUNCATE). The
/// frames are byte-verified against live DmJdbcDriver8 captures and the
/// server acknowledges them — but from a Rust session they are misapplied
/// (LOB emptied / row deleted), so this stays ignored behind
/// `ConnectOptions::lob_inplace_write` until the remaining session
/// negotiation is identified.
#[test]
#[ignore = "in-place LOB writes misapply from a Rust session (server acks but empties the LOB / deletes the row); kept for re-investigation with ConnectOptions::lob_inplace_write"]
fn lob_inplace_write_jdbc_shape_persists() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut c = connect_opts().await.expect("connect");
        let big: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let text = "达梦dm文字".repeat(2_000);
        c.execute_with_params("INSERT INTO DM_RT_LBW VALUES (901, ?, ?)", &[&big, &text]).await.expect("insert");
        c.execute("COMMIT").await.expect("commit");

        c.begin().await.expect("begin");
        let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").await.expect("select");
        let (mut b, mut cl) = (cell(&rs, 0, 0), cell(&rs, 0, 1));
        let (DmValue::LobLocator(blob), DmValue::LobLocator(clob)) = (&mut b, &mut cl) else { panic!("{b:?} {cl:?}") };
        assert_eq!(c.write_lob(blob, 2, b"XYZW").await.expect("write"), 4);
        assert_eq!(c.write_lob(clob, 2, "中文写").await.expect("write clob"), 3);
        let mid = c.read_lob(blob).await.expect("read");
        assert_eq!(&mid[2..6], b"XYZW");
        c.commit().await.expect("commit");
        let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").await.expect("re-read");
        let persisted = lob_bytes(&mut c, cell(&rs, 0, 0)).await;
        assert_eq!(&persisted[2..6], b"XYZW");
        assert_eq!(persisted.len(), 40_000);
        let cv = cell(&rs, 0, 1);
        let persisted_c = match &cv {
            DmValue::LobLocator(l) => String::from_utf8(c.read_lob(l).await.expect("read clob")).unwrap(),
            other => panic!("{other:?}"),
        };
        assert!(persisted_c.starts_with("达梦中文写"));
        c.execute("DELETE FROM DM_RT_LBW WHERE ID = 901").await.expect("cleanup");
        c.execute("COMMIT").await.expect("cleanup commit");
    });
}

/// go-dm lobMode 2: the driver reads every LOB of a result set while its
/// transaction is still open, so cells hold the content itself and survive
/// the transaction's end; composite columns decode in the same pass.
#[test]
fn lob_mode_fetch_all_materializes_cells() {
    let Some(rt) = gated_rt() else { return };
    rt.block_on(async move {
        let mut plain = connect().await.expect("connect");
        setup_composite_lob_fixtures(&mut plain).await;
        let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let text = "达梦dm ".repeat(3_000);
        let people = DmValue::array(
            "DM_RT_CP_PERSON_ARR",
            (1..=5).map(|i| DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text(format!("p{i}")), DmValue::Int(i)])),
        );
        plain.execute_with_params("INSERT INTO DM_RT_LB VALUES (1, ?, ?)", &[&big, &text]).await.expect("insert");
        plain.execute_with_params("INSERT INTO DM_RT_CP (ID, PA) VALUES (1, ?)", &[&people]).await.expect("insert");
        plain.execute("COMMIT").await.expect("commit");
        drop(plain);

        let opts = ConnectOptions::new(&env("DM_HOST", "127.0.0.1"), env("DM_PORT", "5236").parse().unwrap_or(5236), &env("DM_USER", "SYSDBA"), &env("DM_PASS", "SYSDBA001"))
            .lob_mode(dameng_types::LobMode::FetchAll);
        assert_eq!(
            ConnectOptions::from_dsn(&format!("dm://{}:{}@{}:{}/?lobMode=2", env("DM_USER", "SYSDBA"), env("DM_PASS", "SYSDBA001"), env("DM_HOST", "127.0.0.1"), env("DM_PORT", "5236")))
                .unwrap()
                .lob_mode,
            dameng_types::LobMode::FetchAll
        );
        let mut c = Client::connect_with(&opts).await.expect("connect");
        let rs = c.query("SELECT ID, B, C FROM DM_RT_LB").await.expect("select");
        assert_eq!(cell(&rs, 0, 1), DmValue::Bytea(big.clone()));
        assert_eq!(cell(&rs, 0, 2), DmValue::Text(text.clone()));
        // the cells are plain data: valid after the transaction ended
        c.execute("COMMIT").await.expect("commit");
        c.execute("SELECT 1 FROM DUAL").await.expect("next statement");
        let rs = c.query("SELECT PA FROM DM_RT_CP WHERE ID = 1").await.expect("select composite");
        let v = cell(&rs, 0, 0);
        let DmValue::Array { items, .. } = &v else { panic!("{v:?}") };
        assert_eq!(items.len(), 5);
        assert_eq!(items[4], DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text("p5".into()), DmValue::Int(5)]));
        assert_eq!(
            cell_text(&rs, 0, 0),
            "DM_RT_CP_PERSON_ARR(DM_RT_CP_PERSON(p1,1),DM_RT_CP_PERSON(p2,2),DM_RT_CP_PERSON(p3,3),DM_RT_CP_PERSON(p4,4),DM_RT_CP_PERSON(p5,5))"
        );
    });
}

// ─── auto-commit durability (BIND_EXEC2 flag, no explicit COMMIT) ───────────

/// DML under auto_commit=true commits server-side via the BIND_EXEC2 flag
/// byte: rows must be durably visible from a NEW connection. Guards against
/// reintroducing a silent lost-commit (the explicit per-DML COMMIT message
/// was removed as a redundant round trip).
#[tokio::test]
async fn auto_commit_dml_durability_across_connections() {
    if std::env::var("DM_TEST").is_err() {
        return; // live test: skip silently
    }
    let mut c = connect().await.expect("connect");
    c.execute("DROP TABLE DM_AC_DUR").await.ok();
    c.execute("CREATE TABLE DM_AC_DUR (ID INT, V VARCHAR(20))")
        .await
        .expect("create");

    for i in 0..5i32 {
        let n = c
            .execute_with_params("INSERT INTO DM_AC_DUR VALUES (?, ?)", &[&i, &"x".to_string()])
            .await
            .expect("insert");
        assert_eq!(n, 1);
    }
    // also the no-params DML path (EXEC message auto_commit flag)
    c.execute("INSERT INTO DM_AC_DUR VALUES (99, 'bare')")
        .await
        .expect("bare insert");
    c.close().await.expect("close");

    // fresh connection: everything must be durable
    let mut c2 = connect().await.expect("reconnect");
    let rs = c2.query("SELECT COUNT(*) FROM DM_AC_DUR").await.expect("count");
    let n = rs
        .iter_rows()
        .next()
        .expect("row")
        .get::<i64>(0)
        .expect("col");
    assert_eq!(n, 6, "all auto-committed DML must be visible cross-connection");
    c2.execute("DROP TABLE DM_AC_DUR").await.expect("drop");
    c2.close().await.unwrap();
}

/// Regression for docs/bugs/2026-12-17-text-empty-string-and-null-cell.md:
/// a row whose only TEXT column is NULL answers with a tiny (14-byte) data
/// frame — the old body-length heuristic (<=30) swallowed it as a short ACK
/// notice and the query hung until read_timeout, destroying the connection.
/// Repeated NULL/non-null/empty selects on one pooled statement must all
/// complete (the hang hit the 2nd..4th executions, not the first).
#[tokio::test]
async fn text_null_and_empty_rows_no_hang() {
    if std::env::var("DM_TEST").is_err() {
        return;
    }
    let mut c = connect().await.expect("connect");
    c.execute("DROP TABLE DM_TXT_EDGE").await.ok();
    c.execute("CREATE TABLE DM_TXT_EDGE (ID INT, T TEXT)").await.expect("create");
    c.execute("INSERT INTO DM_TXT_EDGE VALUES (1, 'hello')").await.expect("ins1");
    c.execute("INSERT INTO DM_TXT_EDGE VALUES (2, NULL)").await.expect("ins2");
    c.execute("INSERT INTO DM_TXT_EDGE VALUES (3, '')").await.expect("ins3");

    // repeat: NULL first, then non-null, then NULL again, then empty — the
    // hang reproduced on later executions of the pooled statement
    for round in 0..2 {
        let rs = c.query_with_params("SELECT T FROM DM_TXT_EDGE WHERE ID = 2", &[]).await.expect("null row");
        assert!(rs.rows[0].values[0].is_none() || rs.rows[0].values[0].as_deref().map(|v| v.len() < 4).unwrap_or(false),
            "NULL TEXT cell must be empty/marker, got {:?}",
            rs.rows[0].values[0]);
        let rs = c.query_with_params("SELECT T FROM DM_TXT_EDGE WHERE ID = 1", &[]).await.expect("text row");
        let v: String = rs.iter_rows().next().unwrap().get(0).expect("col");
        assert_eq!(v, "hello");
        let _ = round;
    }
    // empty string
    let rs = c.query_with_params("SELECT T FROM DM_TXT_EDGE WHERE ID = 3", &[]).await.expect("empty row");
    let v: String = rs.iter_rows().next().unwrap().get(0).expect("col");
    assert_eq!(v, "", "empty TEXT must read as an empty string");
    c.execute("DROP TABLE DM_TXT_EDGE").await.expect("drop");
    c.close().await.unwrap();
}

/// Regression for the -3433 half of docs/bugs/2026-12-17-text-empty-string-
/// and-null-cell.md: FetchAll materialization treated ANY cell whose first
/// byte is 0x02 as an off-row LOB locator — an INT column holding 2
/// (02 00 00 00 LE) qualified, and the driver sent LOBGETLEN against a
/// nonexistent blob; the server answered -3433 表空间处于脱机状态 for the
/// whole query. Materialization is now gated on the column being LOB-family.
#[tokio::test]
async fn fetchall_int_column_with_02_leading_value_no_3433() {
    if std::env::var("DM_TEST").is_err() {
        return;
    }
    let mut opts = ConnectOptions::new(
        &env("DM_HOST", "127.0.0.1"),
        env("DM_PORT", "5236").parse().unwrap_or(5236),
        &env("DM_USER", "SYSDBA"),
        &env("DM_PASS", "SYSDBA001"),
    );
    opts.lob_mode = dameng_types::LobMode::FetchAll;
    let mut c = Client::connect_with(&opts).await.expect("connect");
    c.execute("DROP TABLE DM_LOB_GATE").await.ok();
    c.execute("CREATE TABLE DM_LOB_GATE (ID INT, A TEXT, B TEXT, C TEXT, D TEXT)").await.expect("create");
    let big = "L".repeat(3000);
    c.execute_with_params(
        "INSERT INTO DM_LOB_GATE VALUES (?, ?, ?, ?, ?)",
        &[&5i32, &big, &"".to_string(), &"mid".to_string(), &"end".to_string()],
    ).await.expect("ins big");
    c.execute_with_params(
        "INSERT INTO DM_LOB_GATE VALUES (?, ?, ?, ?, ?)",
        &[&2i32, &"".to_string(), &"".to_string(), &"".to_string(), &"".to_string()],
    ).await.expect("ins empty");
    // ID=2 and ID=5: INT cells 02 00 00 00 / 05 00 00 00 (05 isn't a trigger,
    // 02 is) plus mixed TEXT cells, one SELECT, FetchAll
    let rs = c.query("SELECT ID, A, B, C, D FROM DM_LOB_GATE ORDER BY ID").await.expect("select must not -3433");
    assert_eq!(rs.rows.len(), 2);
    for row in rs.iter_rows() {
        let id: i32 = row.get(0).expect("id");
        let a: String = row.get(1).expect("a");
        if id == 5 {
            assert_eq!(a.len(), 3000, "big text must materialize fully");
        } else {
            assert_eq!(a, "", "empty TEXT reads as empty string");
        }
    }
    c.execute("DROP TABLE DM_LOB_GATE").await.expect("drop");
    c.close().await.unwrap();
}
