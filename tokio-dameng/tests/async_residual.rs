//! Async client (tokio-dameng) residual-issue tests against a live server.
//!
//!   DM_TEST=1 DM_PASS=SYSDBA001 cargo test -p tokio-dameng --test async_residual
//!
//! Skips silently when DM_TEST is unset.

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
        c.execute("CREATE TABLE DM_RT_OPTS (ID INT)").await.expect("ddl");
        c.execute("INSERT INTO DM_RT_OPTS VALUES (1)").await.expect("insert");

        // Another session must not see the row.
        let other = Client::connect_with(&opts).await.expect("second session");
        let mut other = other;
        let rs = other.query("SELECT COUNT(*) FROM DM_RT_OPTS").await.expect("count");
        let n: i32 = rs.first().unwrap().get_i32(0).unwrap();
        assert_eq!(n, 0, "pooled connection committed despite auto_commit(false)");

        c.rollback().await.expect("rollback");
        let _ = c.execute("DROP TABLE DM_RT_OPTS").await;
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
