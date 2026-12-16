//! Server round-trip conformance tests for the sync `dameng` client.
//!
//! Each test documents a residual issue found by comparing the Rust driver
//! with the official Go driver (dm8 8.1.4.80); failing today = issue proven,
//! passing after a fix = regression contract.
//!
//! Run against a live DM server (default 127.0.0.1:5236):
//!   DM_TEST=1 DM_PASS=SYSDBA001 cargo test -p dameng --test server_roundtrip
//!
//! Skips silently when DM_TEST is unset, so the default suite stays green
//! without infrastructure.

use dameng::Client;
use dameng_types::DmValue;
use std::time::Duration;

fn env(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

fn connect() -> Result<Client, Box<dyn std::error::Error>> {
    let host = std::env::var("DM_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("DM_PORT")
        .unwrap_or_else(|_| "5236".into())
        .parse()
        .unwrap_or(5236);
    let user = std::env::var("DM_USER").unwrap_or_else(|_| "SYSDBA".into());
    let pass = std::env::var("DM_PASS").unwrap_or_else(|_| "SYSDBA001".into());
    let mut c = Client::new(&host, port);
    c.connect(&user, &pass)?;
    Ok(c)
}

fn gated() -> Option<Client> {
    if std::env::var("DM_TEST").is_err() {
        eprintln!("skip: DM_TEST not set");
        return None;
    }
    match connect() {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("skip: server unreachable: {e}");
            None
        }
    }
}

fn gated_opts() -> Option<Client> {
    let Some(mut c) = gated() else { return None };
    let mut opts = dameng::config::ConnectOptions::new(
        &env("DM_HOST", "127.0.0.1"),
        env("DM_PORT", "5236").parse().unwrap_or(5236),
        &env("DM_USER", "SYSDBA"),
        &env("DM_PASS", "SYSDBA001"),
    );
    opts.lob_inplace_write = true;
    match dameng::Client::connect_with(&opts) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("skip: server unreachable: {e}");
            None
        }
    }
}

/// Issue: DECIMAL decoding drops the exponent/weight — 12.34 comes back as
/// the raw digit value. Go applies weight in DmDecimal (o.go:129-164).
#[test]
fn decimal_roundtrip_keeps_scale() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_DEC");
    c.execute("CREATE TABLE DM_RT_DEC (D DECIMAL(10,2))").expect("create");
    c.execute("INSERT INTO DM_RT_DEC VALUES (12.34)").expect("insert");

    let rs = c.query("SELECT D FROM DM_RT_DEC").expect("select");
    let row = rs.first().unwrap();
    let v = row.get_str(0).expect("dec");
    assert_eq!(v, "12.34", "DECIMAL(10,2) round-trip must keep the fractional part");
    let _ = c.execute("DROP TABLE DM_RT_DEC");
}

/// Issue: get_timestamp implements a nonexistent 11-byte big-endian layout;
/// real cells are Go packed DATETIME bytes and decode as mojibake.
#[test]
fn timestamp_roundtrip_decodes_packed_datetime() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_TS");
    c.execute("CREATE TABLE DM_RT_TS (TS TIMESTAMP)").expect("create");
    c.execute("INSERT INTO DM_RT_TS VALUES ('2024-06-15 10:30:00.123456')")
        .expect("insert");

    let rs = c.query("SELECT TS FROM DM_RT_TS").expect("select");
    let v = rs.first().unwrap().get_timestamp(0).expect("ts decode");
    assert!(
        v.starts_with("2024-06-15 10:30:00"),
        "packed DATETIME must decode as wall-clock text, got {v:?}"
    );
    let _ = c.execute("DROP TABLE DM_RT_TS");
}

/// Issue: zero-length cells are reported as NULL; Go treats only 0xFFFE as
/// NULL and an empty length as an empty (non-NULL) value (zq.go:1496-1505).
#[test]
fn empty_string_roundtrip_is_not_null() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_ES");
    c.execute("CREATE TABLE DM_RT_ES (S VARCHAR(10))").expect("create");
    c.execute("INSERT INTO DM_RT_ES VALUES ('')").expect("insert");

    let rs = c.query("SELECT S FROM DM_RT_ES").expect("select");
    let row = rs.first().unwrap();
    assert!(!row.is_null(0), "empty string must not be NULL");
    assert_eq!(row.get_str(0).unwrap_or_default(), "", "empty string decodes to empty text");
    let _ = c.execute("DROP TABLE DM_RT_ES");
}

/// Issue: row accessors are type-blind — get_str on an INT column
/// reinterprets the raw bytes instead of converting (Go raises
/// ECGO_DATA_CONVERTION_ERROR, i.go:125-143).
#[test]
fn cross_type_access_is_a_conversion_error_not_garbage() {
    let Some(mut c) = gated() else { return };
    let rs = c.query("SELECT 12345 AS N FROM DUAL").expect("select");
    let row = rs.first().unwrap();
    match row.get_str(0) {
        Ok(s) => assert_eq!(s, "12345", "INT must convert to its textual form, not raw bytes"),
        Err(e) => panic!("INT->str must convert or raise a typed conversion error, got {e}"),
    }
}

/// Issue: substitute_params renders f64::NaN as a bare `NaN` identifier →
/// server error -2120 无效的变量名 (probed live at HEAD).
#[test]
fn nan_double_param_does_not_emit_bare_nan_literal() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_NAN");
    c.execute("CREATE TABLE DM_RT_NAN (D DOUBLE)").expect("create");
    let nan = f64::NAN;
    let r = c.execute_with_params(
        "INSERT INTO DM_RT_NAN VALUES (?)",
        &[&nan],
    );
    // Either it succeeds (encoded as a proper DOUBLE literal/value) or fails
    // with a clean type error — but never with -2120 无效的变量名[NaN].
    if let Err(e) = r {
        assert!(
            !format!("{e}").contains("无效的变量名"),
            "NaN must not be substituted as a bare identifier: {e}"
        );
    }
    let _ = c.execute("DROP TABLE DM_RT_NAN");
}

/// Issue: BLOB round-trip — insert succeeds but readback fails
/// (probe: DecodeError "column 1 is NULL or out of range").
#[test]
fn blob_roundtrip_returns_inserted_bytes() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_BLOB");
    c.execute("CREATE TABLE DM_RT_BLOB (B BLOB)").expect("create");
    let data: Vec<u8> = vec![0x00, 0x01, 0xFF, 0xAB, 0x27];
    c.execute_with_params("INSERT INTO DM_RT_BLOB VALUES (?)", &[&data])
        .expect("insert blob");

    let rs = c.query("SELECT B FROM DM_RT_BLOB").expect("select");
    let got = rs.first().unwrap().get_bytes(0).expect("blob readback");
    assert_eq!(got, data, "BLOB round-trip must return the inserted bytes");
    let _ = c.execute("DROP TABLE DM_RT_BLOB");
}

/// Issue: any failing DML inside a user transaction triggers a client-side
/// rollback of the WHOLE transaction and flips auto_commit back on
/// (dameng/src/client.rs do_prepare_execute error path). Go only propagates
/// the statement error (zq.go:706-708).
#[test]
fn dml_error_inside_transaction_does_not_rollback_user_work() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_TXN");
    c.execute("CREATE TABLE DM_RT_TXN (ID INT PRIMARY KEY)").expect("create");

    c.begin().expect("begin");
    c.execute("INSERT INTO DM_RT_TXN VALUES (1)").expect("insert 1");
    // Constraint violation on the second row — statement must fail but the
    // first row must survive commit.
    let dup = c.execute("INSERT INTO DM_RT_TXN VALUES (1)");
    assert!(dup.is_err(), "duplicate insert must fail");
    c.commit().expect("commit");

    let rs = c.query("SELECT COUNT(*) FROM DM_RT_TXN").expect("count");
    let n = rs.first().unwrap().get_i32(0).expect("count value");
    assert_eq!(n, 1, "statement error must not roll back the user's transaction");
    let _ = c.execute("DROP TABLE DM_RT_TXN");
}

/// Sanity gate for the suite itself: the happy path must keep working.
#[test]
fn smoke_insert_update_select_roundtrip() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_SMOKE");
    c.execute("CREATE TABLE DM_RT_SMOKE (ID INT, NAME VARCHAR(20))").expect("create");
    c.execute("INSERT INTO DM_RT_SMOKE VALUES (1, 'ok')").expect("insert");
    let n = c.execute("UPDATE DM_RT_SMOKE SET NAME = 'ok2' WHERE ID = 1").expect("update");
    assert_eq!(n, 1, "UPDATE must report 1 affected row (sync client)");
    let rs = c.query("SELECT NAME FROM DM_RT_SMOKE").expect("select");
    let row = rs.first().unwrap();
    assert_eq!(row.get_str(0).unwrap(), "ok2");
    let _ = c.execute("DROP TABLE DM_RT_SMOKE");
}

/// Every test leaves no tables behind even on failure paths above is not
/// guaranteed; this cleaner runs last alphabetically-ish — kept explicit.
#[test]
fn cleanup_leftover_tables() {
    let Some(mut c) = gated() else { return };
    for t in ["DM_RT_DEC", "DM_RT_TS", "DM_RT_ES", "DM_RT_NAN", "DM_RT_BLOB", "DM_RT_TXN", "DM_RT_SMOKE", "DM_RT_CACHE", "DM_RT_CPAIR"] {
        let _ = c.execute(&format!("DROP TABLE {t}"));
    }
    let _ = Duration::from_secs(0); // silence unused-import lint if any
}

/// Migrated feature 1 — prepared-statement cache (official-driver pstmtPool,
/// go-dm m.go:105-112): repeated execute_with_params on the same SQL must
/// reuse the cached statement (one cache entry) and stay correct.
#[test]
fn stmt_cache_reuses_prepared_statements() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_CACHE");
    c.execute("CREATE TABLE DM_RT_CACHE (ID INT, NAME VARCHAR(20))").expect("create");
    let sql = "INSERT INTO DM_RT_CACHE VALUES (?, ?)";

    for i in 0..5 {
        let n = c
            .execute_with_params(sql, &[&i, &format!("name{i}")])
            .expect("cached insert");
        assert_eq!(n, 1);
    }
    assert_eq!(c.pstmt_cache_len(), 1, "identical SQL must hit one cache entry");

    // A different SQL allocates its own entry; both stay addressable.
    let n = c
        .execute_with_params("INSERT INTO DM_RT_CACHE (ID) VALUES (?)", &[&99])
        .expect("second sql insert");
    assert_eq!(n, 1);
    assert_eq!(c.pstmt_cache_len(), 2, "distinct SQL must get its own entry");

    let rs = c.query("SELECT COUNT(*), MIN(NAME), MAX(ID) FROM DM_RT_CACHE").expect("verify");
    let row = rs.first().unwrap();
    assert_eq!(row.get_i32(0).unwrap(), 6, "all six rows must have landed");
    assert_eq!(row.get_str(1).unwrap(), "name0");
    assert_eq!(row.get_i32(2).unwrap(), 99);
    let _ = c.execute("DROP TABLE DM_RT_CACHE");
}

/// Migrated feature 2 — MsgVersion min() negotiation (go-dm zq.go:2835-2836):
/// the client offers 8 at STARTUP @38 and stores min(8, server) — 6 on the
/// 8.1.2.x container.
#[test]
fn msg_version_negotiates_down() {
    let Some(mut c) = gated() else { return };
    assert_eq!(c.server_msg_version, 6, "8.1.2.128 must negotiate MsgVersion 6");
}

/// Migrated feature 4 — snappy/zlib message compression (go-dm f.go,
/// a.go:63-135): a smart-compress session must connect, run DML + SELECT
/// with large results decompressed transparently (@18 flag + zlib body).
#[test]
fn compressed_session_roundtrip() {
    let host = std::env::var("DM_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("DM_PORT").unwrap_or_else(|_| "5236".into()).parse().unwrap_or(5236);
    let user = std::env::var("DM_USER").unwrap_or_else(|_| "SYSDBA".into());
    let pass = std::env::var("DM_PASS").unwrap_or_else(|_| "SYSDBA001".into());
    if std::env::var("DM_TEST").is_err() {
        eprintln!("skip: DM_TEST not set");
        return;
    }

    let opts = dameng::ConnectOptions::new(&host, port, &user, &pass).compress_smart();
    let mut c = dameng::Client::connect_with(&opts).expect("smart-compress connect");

    let _ = c.execute("DROP TABLE DM_RT_CMP");
    c.execute("CREATE TABLE DM_RT_CMP (ID INT, TXT VARCHAR(100))").expect("create");
    for i in 0..50 {
        let n = c
            .execute_with_params("INSERT INTO DM_RT_CMP VALUES (?, ?)", &[&i, &"x".repeat(100)])
            .expect("compressed insert");
        assert_eq!(n, 1);
    }
    let rs = c
        .query("SELECT COUNT(*), MAX(TXT) FROM DM_RT_CMP WHERE ID < 1000")
        .expect("compressed select");
    let row = rs.first().unwrap();
    assert_eq!(row.get_i32(0).unwrap(), 50);
    assert_eq!(row.get_str(1).unwrap().len(), 100);
    let _ = c.execute("DROP TABLE DM_RT_CMP");
}

/// go-dm gap #1: a parameterized SELECT is FETCH-paginated like a
/// parameter-less one. The BIND_EXEC2 data frame carries rows only (the
/// columns come from the PREPARE response) and used to be parsed as a DML
/// acknowledgement, so 0 rows came back.
#[test]
fn parameterized_select_is_paginated() {
    let Some(mut c) = gated() else { return };
    let rs = c
        .query_with_params(
            "SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= ?",
            &[&5000i32],
        )
        .expect("parameterized select");
    assert_eq!(rs.rows.len(), 5000, "every row must be fetched");
    for (i, row) in rs.rows.iter().enumerate() {
        let l = row.get_i32(0).unwrap();
        assert_eq!(l, (i + 1) as i32, "LEVEL at {i}");
        assert_eq!(row.get_i32(1).unwrap(), 2 * l, "LEVEL*2 at {i}");
    }
}

/// Same in-row LOB head offset as the BLOB round-trip above, through the
/// text path: a small CLOB lives in the extended NBLOB head and used to
/// decode as head bytes instead of the text.
#[test]
fn clob_roundtrip_in_row_text() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_CLOB");
    c.execute("CREATE TABLE DM_RT_CLOB (C CLOB)").expect("create");
    let text = "行内 CLOB：hello, 达梦";
    c.execute_with_params("INSERT INTO DM_RT_CLOB VALUES (?)", &[&text])
        .expect("insert clob");

    let rs = c.query("SELECT C FROM DM_RT_CLOB").expect("select");
    assert_eq!(rs.first().unwrap().get_str(0).expect("clob readback"), text);
    let _ = c.execute("DROP TABLE DM_RT_CLOB");
}

/// go-dm gap #5: server errors carry a machine-readable code and the
/// server's text (decoded with the session encoding), go-dm DmError style.
#[test]
fn server_error_is_structured() {
    let Some(mut c) = gated() else { return };
    let err = c.query("SELECT * FROM DM_RT_NO_SUCH_TABLE").expect_err("must fail");
    assert!(err.is_code(-2106), "{err}");
    assert_eq!(err.code(), Some(-2106));
    let text = err.to_string();
    assert!(text.starts_with("server error -2106: "), "{text}");
    assert!(text.contains("DM_RT_NO_SUCH_TABLE"), "{text}");
    match &err {
        dameng::Error::ServerError(se) => assert_eq!(se.code, -2106),
        other => panic!("expected ServerError, got {other:?}"),
    }
}

/// go-dm gap #7 (batch 1): INTERVAL columns decode (they used to fail with
/// "cannot decode column ... as str"), TIME renders as time only, BIT/int
/// columns have a bool accessor. Expected texts are go-dm's
/// `DmIntervalYM.String()` / `DmIntervalDT.String()` forms.
#[test]
fn interval_time_and_bool_columns_decode() {
    let Some(mut c) = gated() else { return };
    let _ = c.execute("DROP TABLE DM_RT_TYPES");
    c.execute(
        "CREATE TABLE DM_RT_TYPES (
            YM  INTERVAL YEAR TO MONTH,
            MO  INTERVAL MONTH,
            DS  INTERVAL DAY TO SECOND,
            DS3 INTERVAL DAY(3) TO SECOND(6),
            DH  INTERVAL DAY TO HOUR,
            HMS INTERVAL HOUR TO SECOND,
            S   INTERVAL SECOND,
            T   TIME,
            T6  TIME(6),
            B   BIT,
            I   INT)",
    )
    .expect("create");
    c.execute(
        "INSERT INTO DM_RT_TYPES VALUES (
            INTERVAL '1-2' YEAR TO MONTH, INTERVAL '14' MONTH,
            INTERVAL '2 03:04:05.678901' DAY TO SECOND, INTERVAL '100 01:02:03.000004' DAY TO SECOND,
            INTERVAL '3 05' DAY TO HOUR, INTERVAL '08:09:10' HOUR TO SECOND, INTERVAL '11' SECOND,
            TIME '12:34:56', TIME '01:02:03.456789', 1, 7)",
    )
    .expect("insert positive");
    c.execute(
        "INSERT INTO DM_RT_TYPES VALUES (
            INTERVAL '-1-2' YEAR TO MONTH, INTERVAL '-14' MONTH,
            INTERVAL '-2 03:04:05.678901' DAY TO SECOND, INTERVAL '-100 01:02:03.000004' DAY TO SECOND,
            INTERVAL '-3 05' DAY TO HOUR, INTERVAL '-08:09:10' HOUR TO SECOND, INTERVAL '-11' SECOND,
            TIME '23:59:59', TIME '00:00:00.000001', 0, 0)",
    )
    .expect("insert negative");

    let rs = c.query("SELECT * FROM DM_RT_TYPES ORDER BY B DESC").expect("select");
    let texts: Vec<Vec<String>> = rs
        .rows
        .iter()
        .map(|r| (0..11).map(|i| r.get_str(i).expect("text")).collect())
        .collect();
    assert_eq!(
        texts[0],
        vec![
            "INTERVAL '01-02' YEAR(2) TO MONTH",
            "INTERVAL '14' MONTH(2)",
            "INTERVAL '02 03:04:05.678901' DAY(2) TO SECOND(6)",
            "INTERVAL '100 01:02:03.000004' DAY(3) TO SECOND(6)",
            "INTERVAL '03 05' DAY(2) TO HOUR",
            "INTERVAL '08:09:10.000000' HOUR(2) TO SECOND(6)",
            "INTERVAL '11.000000' SECOND(2, 6)",
            "12:34:56",
            "01:02:03.456789",
            "1",
            "7",
        ]
    );
    assert_eq!(
        texts[1],
        vec![
            "INTERVAL -'01-02' YEAR(2) TO MONTH",
            "INTERVAL -'14' MONTH(2)",
            "INTERVAL -'02 03:04:05.678901' DAY(2) TO SECOND(6)",
            "INTERVAL -'100 01:02:03.000004' DAY(3) TO SECOND(6)",
            "INTERVAL -'03 05' DAY(2) TO HOUR",
            "INTERVAL -'08:09:10.000000' HOUR(2) TO SECOND(6)",
            "INTERVAL -'11.000000' SECOND(2, 6)",
            "23:59:59",
            "00:00:00.000001",
            "0",
            "0",
        ]
    );

    let (pos, neg) = (&rs.rows[0], &rs.rows[1]);
    let ym = pos.get_interval_ym(0).expect("ym");
    assert_eq!((ym.years, ym.months), (1, 2));
    assert_eq!(ym.total_months(), 14);
    assert_eq!(neg.get_interval_ym(0).expect("ym").total_months(), -14);
    let ds = pos.get_interval_ds(2).expect("ds");
    assert_eq!((ds.days, ds.hours, ds.minutes, ds.seconds, ds.micros), (2, 3, 4, 5, 678_901));
    assert_eq!(
        ds.total_micros(),
        (2 * 86_400 + 3 * 3_600 + 4 * 60 + 5) * 1_000_000 + 678_901
    );
    assert!(neg.get_interval_ds(2).expect("ds").total_micros() < 0);

    assert_eq!(pos.get_time(7).expect("time"), "12:34:56");
    assert_eq!(pos.get_time(8).expect("time"), "01:02:03.456789");
    assert!(pos.get_bool(9).expect("bit") && pos.get_bool(10).expect("int"));
    assert!(!neg.get_bool(9).expect("bit") && !neg.get_bool(10).expect("int"));
    assert!(pos.get_bool(7).is_err(), "TIME is not a bool");

    // DmValue path (typed row access) carries the interval structs.
    let v = pos.get(0, &rs.columns).expect("dm value");
    assert!(matches!(v, dameng_types::DmValue::IntervalYm(ref i) if i.total_months() == 14));
    let v = pos.get(2, &rs.columns).expect("dm value");
    assert!(matches!(v, dameng_types::DmValue::IntervalDs(_)));

    let _ = c.execute("DROP TABLE DM_RT_TYPES");
}

/// An empty result set must yield zero rows (see the tokio twin: the
/// descriptors used to be walked as one all-NULL garbage row).
#[test]
fn empty_result_set_has_no_rows() {
    let Some(mut c) = gated() else { return };
    let rs = c.query("SELECT 1 AS ID, 'x' AS N FROM DUAL WHERE 1 = 0").expect("query");
    assert_eq!(rs.columns.len(), 2);
    assert_eq!(rs.rows.len(), 0, "empty result must have no rows");
    let rs = c
        .query_with_params("SELECT LEVEL FROM DUAL WHERE 1 = 0 CONNECT BY LEVEL <= ?", &[&10i32])
        .expect("parameterized query");
    assert_eq!(rs.rows.len(), 0);
    let rs = c.query("SELECT 1 FROM DUAL").expect("query");
    assert_eq!(rs.rows.len(), 1);
}

    #[allow(clippy::too_many_lines)]
    fn setup(c: &mut dameng::Client) {
        let _ = c.execute("DROP TABLE DM_RT_CT");
        for t in ["DM_RT_CT_PERSON_ARR", "DM_RT_CT_BIG_ARR", "DM_RT_CT_PERSON", "DM_RT_CT_INT_ARR"] {
            let _ = c.execute(&format!("DROP TYPE {t}"));
        }
        c.execute("CREATE TYPE DM_RT_CT_INT_ARR AS VARRAY(10) OF INT").expect("type int arr");
        c.execute("CREATE TYPE DM_RT_CT_PERSON AS OBJECT (NAME VARCHAR(20), AGE INT)").expect("type person");
        c.execute("CREATE TYPE DM_RT_CT_PERSON_ARR AS VARRAY(5) OF DM_RT_CT_PERSON").expect("type person arr");
        c.execute("CREATE TYPE DM_RT_CT_BIG_ARR AS VARRAY(100) OF VARCHAR(200)").expect("type big arr");
        c.execute(
            "CREATE TABLE DM_RT_CT (
                ID INT, A DM_RT_CT_INT_ARR, P DM_RT_CT_PERSON,
                PA DM_RT_CT_PERSON_ARR, BIG DM_RT_CT_BIG_ARR)",
        )
        .expect("create");
        c.execute(
            "INSERT INTO DM_RT_CT VALUES (1, DM_RT_CT_INT_ARR(1,2,3), DM_RT_CT_PERSON('alice', 30),
                DM_RT_CT_PERSON_ARR(DM_RT_CT_PERSON('bob', 1), DM_RT_CT_PERSON('carol', 2)), NULL)",
        )
        .expect("insert 1");
        c.execute(
            "INSERT INTO DM_RT_CT VALUES (2, DM_RT_CT_INT_ARR(), DM_RT_CT_PERSON('dave', NULL),
                DM_RT_CT_PERSON_ARR(), NULL)",
        )
        .expect("insert 2");
        let mut items: Vec<String> = (1..=10).map(|i| format!("'{}_{i}'", "x".repeat(190))).collect();
        items.push("'end'".to_string());
        c.execute(&format!(
            "INSERT INTO DM_RT_CT VALUES (3, NULL, NULL, NULL, DM_RT_CT_BIG_ARR({}))",
            items.join(",")
        ))
        .expect("insert 3");
        c.execute("COMMIT").expect("commit");
    }

    /// go-dm gap #7 (batch 2): composite columns — ARRAY / VARRAY, CLASS
    /// (object) and nested arrays. A composite column is reported as BLOB
    /// with scale 5 and its descriptor is followed by a TypeDescriptor; the
    /// cell is a LOB head (in-row for small values, a locator otherwise).
    #[test]
    fn composite_array_and_record_columns_decode() {
        let Some(mut c) = gated() else { return };
        setup(&mut c);

        let rs = c.query("SELECT * FROM DM_RT_CT ORDER BY ID").expect("select");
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
        let big = c.read_composite(&locator, desc).expect("read composite");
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
        let rs = c.query("SELECT 1 AS ID, 'x' AS N FROM DUAL").expect("plain select");
        assert_eq!(rs.rows[0].get_str(1).unwrap(), "x");

        let _ = c.execute("DROP TABLE DM_RT_CT");
        for t in ["DM_RT_CT_PERSON_ARR", "DM_RT_CT_BIG_ARR", "DM_RT_CT_PERSON", "DM_RT_CT_INT_ARR"] {
            let _ = c.execute(&format!("DROP TYPE {t}"));
        }
    }

    /// Procedures used by the stored-procedure tests; created fresh each time.
    fn create_procedures(c: &mut dameng::Client) {
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_TWO AS BEGIN SELECT 1 AS A FROM DUAL UNION ALL SELECT 11 FROM DUAL; SELECT 2 AS B FROM DUAL; END;").expect("create two");
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_CUR(P OUT CURSOR, N IN INT) AS BEGIN OPEN P FOR SELECT LEVEL AS ID, 'name' || LEVEL AS NAME FROM DUAL CONNECT BY LEVEL <= N ORDER BY LEVEL; END;").expect("create cur");
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_MULTI(A OUT CURSOR, N IN INT, B OUT CURSOR) AS BEGIN OPEN A FOR SELECT LEVEL AS X FROM DUAL CONNECT BY LEVEL <= N; OPEN B FOR SELECT 'b' AS Y, N AS Z FROM DUAL; END;").expect("create multi");
        c.execute("CREATE OR REPLACE PROCEDURE DM_RT_SP_PLAIN(N IN INT, TOTAL OUT INT) AS BEGIN SELECT COUNT(*) INTO TOTAL FROM DUAL CONNECT BY LEVEL <= N; END;").expect("create plain");
    }

    fn drop_procedures(c: &mut dameng::Client) {
        for p in ["DM_RT_SP_TWO", "DM_RT_SP_CUR", "DM_RT_SP_MULTI", "DM_RT_SP_PLAIN"] {
            let _ = c.execute(&format!("DROP PROCEDURE {p}"));
        }
    }

    fn texts(rs: &dameng::ResultSet) -> Vec<Vec<String>> {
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
        let Some(mut c) = gated() else { return };
        create_procedures(&mut c);

        let mut rs = c.query("CALL DM_RT_SP_TWO()").expect("call");
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["A"]);
        assert_eq!(texts(&rs), [["1"], ["11"]]);
        assert!(rs.more_results, "-7036 must surface as more_results");
        assert!(c.next_result_set(&mut rs).expect("next"), "second result set");
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["B"]);
        assert_eq!(texts(&rs), [["2"]]);
        assert!(!c.next_result_set(&mut rs).expect("end"), "no third result set");
        assert!(!rs.more_results);
        // The statement was released: plain queries keep working.
        let rs = c.query("SELECT 1 FROM DUAL").expect("follow-up");
        assert_eq!(rs.rows.len(), 1);

        // Abandoning pending result sets is fine: the next statement
        // releases the old one.
        let rs = c.query("CALL DM_RT_SP_TWO()").expect("call again");
        assert!(rs.more_results);
        drop(rs);
        let rs = c.query("SELECT 2 FROM DUAL").expect("follow-up");
        assert_eq!(texts(&rs), [["2"]]);

        drop_procedures(&mut c);
    }

    /// Cursor OUT parameters (go-dm gap #7 batch 3): the cursor's result set
    /// is the CALL's answer; several cursors come back in parameter order,
    /// large cursors are paged, and a procedure without cursors yields none.
    #[test]
    fn cursor_out_parameters() {
        let Some(mut c) = gated() else { return };
        create_procedures(&mut c);

        let sets = c.call("CALL DM_RT_SP_CUR(?, ?)", &[&None::<i32>, &300i32]).expect("call");
        assert_eq!(sets.len(), 1);
        let rs = &sets[0];
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["ID", "NAME"]);
        assert_eq!(rs.rows.len(), 300, "rows beyond the first batch are fetched");
        assert_eq!(texts(rs)[0], ["1", "name1"]);
        assert_eq!(texts(rs)[299], ["300", "name300"]);

        let sets = c.call("CALL DM_RT_SP_MULTI(?, ?, ?)", &[&None::<i32>, &3i32, &None::<i32>]).expect("call multi");
        assert_eq!(sets.len(), 2, "one result set per cursor parameter");
        assert_eq!(texts(&sets[0]), [["1"], ["2"], ["3"]]);
        assert_eq!(texts(&sets[1]), [["b", "3"]]);

        let sets = c.call("CALL DM_RT_SP_PLAIN(?, ?)", &[&7i32, &None::<i32>]).expect("call plain");
        assert!(sets.is_empty(), "no cursor parameters, no result sets");

        let rs = c.query("SELECT 1 FROM DUAL").expect("follow-up");
        assert_eq!(rs.rows.len(), 1);
        drop_procedures(&mut c);
    }


// ===== go-dm gap #7 (composite parameters) and #8 (LOB), added together =====

/// Fixtures: collection / object / record types, a table with composite
/// columns, procedures taking and returning them, and a LOB table.
fn setup_composite_lob_fixtures(c: &mut dameng::Client) {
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
        let _ = c.execute(sql);
    }
}

fn cell(rs: &dameng::ResultSet, r: usize, col: usize) -> DmValue {
    rs.rows[r].get(col, &rs.columns).unwrap_or(DmValue::Null)
}

fn cell_text(rs: &dameng::ResultSet, r: usize, col: usize) -> String {
    rs.rows[r].get_str(col).unwrap_or_default()
}

/// The bytes of a LOB cell: inline data, or the content its locator points at.
fn lob_bytes(c: &mut dameng::Client, v: DmValue) -> Vec<u8> {
    match v {
        DmValue::LobLocator(ref l) => c.read_lob(l).expect("read"),
        DmValue::Bytea(ref b) => b.clone(),
        DmValue::Text(ref s) => s.as_bytes().to_vec(),
        other => panic!("{other:?}"),
    }
}

/// go-dm gap #7: composite values as parameters. A composite column binds as
/// BLOB with scale 5 — magic + check descriptor + object, streamed off-row
/// past 2048 bytes — byte-identical to what go-dm sends (wire-compared).
#[test]
fn composite_parameters_bind_columns() {
    let Some(mut c) = gated() else { return };
    setup_composite_lob_fixtures(&mut c);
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
        c.execute_with_params(sql, &refs).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c.execute("COMMIT").expect("commit");
    let rs = c.query("SELECT ID, A, P, PA, NT, BIG FROM DM_RT_CP WHERE ID >= 9 ORDER BY ID").expect("select");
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
    match cell(&rs, 2, 5) {
        DmValue::LobLocator(loc) => {
            let desc = rs.columns[5].type_desc.clone().expect("descriptor");
            let v = c.read_composite(&loc, &desc).expect("read composite");
            let DmValue::Array { items, .. } = &v else { panic!("{v:?}") };
            assert_eq!(items.len(), 12);
            assert_eq!(items[11], DmValue::Text(format!("{}_12", "y".repeat(190))));
        }
        other => panic!("expected a locator, got {other:?}"),
    }
}

/// Composite procedure parameters: a CLASS / RECORD parameter carries the
/// packed type descriptor after its bind descriptor and the bare object as
/// value; OUT values decode with the server's descriptor.
#[test]
fn composite_parameters_bind_procedures() {
    let Some(mut c) = gated() else { return };
    setup_composite_lob_fixtures(&mut c);
    c.execute("CREATE OR REPLACE PROCEDURE DM_RT_CP_PI (N IN INT, M OUT INT) AS BEGIN M := N * 2; END;").expect("create proc");
    let cases: [(&str, DmValue, DmValue); 5] = [
        ("CALL DM_RT_CP_PI(?, ?)", DmValue::Int(21), DmValue::Int(42)),
        ("CALL DM_RT_CP_PV(?, ?)", DmValue::array("DM_RT_CP_INT_ARR", [7, 8]), DmValue::Int(2)),
        ("CALL DM_RT_CP_PP(?, ?)", DmValue::structure("DM_RT_CP_REC", [DmValue::Int(3), DmValue::Text("zz".into())]), DmValue::Int(3)),
        ("CALL DM_RT_CP_PO(?, ?)", DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text("gina".into()), DmValue::Int(50)]), DmValue::Int(1)),
        ("CALL DM_RT_CP_PNO(?)", DmValue::Null, DmValue::array("DM_RT_CP_NT", ["x", "y"])),
    ];
    for (sql, input, expected) in cases {
        let sets = if matches!(input, DmValue::Null) {
            c.call(sql, &[&None::<i32>])
        } else {
            c.call(sql, &[&input, &None::<i32>])
        }
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(sets.is_empty(), "{sql}");
        assert_eq!(c.output_values().expect("output values"), vec![Some(expected)], "{sql}");
    }
}

/// A value that does not fit the server's descriptor is refused by the
/// driver with code 6007 (go-dm ECGO_DATA_CONVERTION_ERROR) before anything
/// reaches the server, and the connection stays usable.
#[test]
fn composite_parameter_errors_are_reported() {
    let Some(mut c) = gated() else { return };
    setup_composite_lob_fixtures(&mut c);
    let too_long = DmValue::array("DM_RT_CP_INT_ARR", (1..=11).map(DmValue::Int).collect::<Vec<_>>());
    let err = c.execute_with_params("INSERT INTO DM_RT_CP (ID, A) VALUES (?, ?)", &[&1i32, &too_long]).expect_err("11 elements for VARRAY(10)");
    assert!(
            matches!(err, dameng::Error::ServerError(ref se) if se.code == 6007)
                || matches!(err, dameng::Error::Protocol(dameng_protocol::Error::ServerError(ref se)) if se.code == 6007),
            "{err}"
        );
    let wrong_shape = DmValue::array("DM_RT_CP_INT_ARR", [1]);
    let err = c.execute_with_params("INSERT INTO DM_RT_CP (ID, P) VALUES (?, ?)", &[&1i32, &wrong_shape]).expect_err("array for an object column");
    assert!(
            matches!(err, dameng::Error::ServerError(ref se) if se.code == 6007)
                || matches!(err, dameng::Error::Protocol(dameng_protocol::Error::ServerError(ref se)) if se.code == 6007),
            "{err}"
        );
    let rs = c.query("SELECT COUNT(*) FROM DM_RT_CP").expect("connection still usable");
    assert_eq!(cell_text(&rs, 0, 0), "0");
}

/// go-dm gap #8: LOB parameters stream off-row past 2048 bytes (PUT_DATA,
/// msg 14, 16000-byte chunks), so LOBs of any size bind; a result LOB is
/// read by length, chunk or stream — bytes for a BLOB, characters for a CLOB.
#[test]
fn lob_parameters_stream_and_reads_are_chunked() {
    let Some(mut c) = gated() else { return };
    setup_composite_lob_fixtures(&mut c);
    let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    let text: String = "达梦dm ".repeat(2_500); // 22500 bytes, 12500 characters
    c.execute_with_params("INSERT INTO DM_RT_LB VALUES (1, ?, ?)", &[&big, &text]).expect("insert streamed");
    c.execute_with_params("INSERT INTO DM_RT_LB VALUES (2, ?, ?)", &[&b"small".to_vec(), &"tiny"]).expect("insert inline");
    c.execute("COMMIT").expect("commit");
    let rs = c.query("SELECT B, C FROM DM_RT_LB ORDER BY ID").expect("select");
    let (b, cl) = (cell(&rs, 0, 0), cell(&rs, 0, 1));
    let (DmValue::LobLocator(blob), DmValue::LobLocator(clob)) = (&b, &cl) else { panic!("{b:?} {cl:?}") };
    assert_eq!(c.lob_length(blob).unwrap(), 70_000, "BLOB length is in bytes");
    assert_eq!(c.lob_length(clob).unwrap(), 12_500, "CLOB length is in characters");
    assert_eq!(c.read_lob(blob).unwrap(), big);
    assert_eq!(c.read_lob(clob).unwrap(), text.as_bytes());
    assert_eq!(c.read_lob_chunk(blob, 1000, 10).unwrap().data, big[1000..1010]);
    let chunk = c.read_lob_chunk(clob, 7, 5).unwrap();
    assert_eq!(String::from_utf8(chunk.data).unwrap(), text.chars().skip(7).take(5).collect::<String>());
    assert!(!chunk.read_over);
    let tail = c.read_lob_chunk(blob, 69_997, 100).unwrap();
    assert_eq!((tail.data.len(), tail.read_over), (3, true));
    let mut streamed = Vec::new();
    for part in c.lob_chunks(blob).expect("chunks") {
        streamed.extend_from_slice(&part.expect("chunk"));
    }
    assert_eq!(streamed, big);
    let mut streamed = String::new();
    for part in c.lob_chunks(clob).expect("chunks") {
        streamed.push_str(std::str::from_utf8(&part.expect("chunk")).unwrap());
    }
    assert_eq!(streamed, text);
    assert_eq!(cell(&rs, 1, 0), DmValue::Bytea(b"small".to_vec()));
    assert_eq!(cell(&rs, 1, 1), DmValue::Text("tiny".into()));
}

/// A LOB read from the database binds as a parameter (go-dm
/// offRowBlobBinder): the driver reads it and sends it like local data.
#[test]
fn lob_locator_binds_as_parameter() {
    let Some(mut c) = gated() else { return };
    setup_composite_lob_fixtures(&mut c);
    let big: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
    let text = "达梦dm ".repeat(300);
    c.execute_with_params("INSERT INTO DM_RT_LB VALUES (1, ?, ?)", &[&big, &text]).expect("insert");
    c.execute_with_params("INSERT INTO DM_RT_LB VALUES (2, ?, ?)", &[&b"in".to_vec(), &"row"]).expect("insert");
    c.execute("COMMIT").expect("commit");
    let rs = c.query("SELECT B, C FROM DM_RT_LB ORDER BY ID").expect("select");
    for (id, r) in [(11, 0usize), (12, 1)] {
        let (b, cl) = (cell(&rs, r, 0), cell(&rs, r, 1));
        assert_eq!(matches!(b, DmValue::LobLocator(_)), r == 0, "{b:?}");
        c.execute_with_params("INSERT INTO DM_RT_LB VALUES (?, ?, ?)", &[&id, &b, &cl]).unwrap_or_else(|e| panic!("copy {id}: {e}"));
    }
    c.execute("COMMIT").expect("commit");
    let rs = c.query("SELECT ID, B, C FROM DM_RT_LB WHERE ID >= 11 ORDER BY ID").expect("select copies");
    assert_eq!(rs.rows.len(), 2);
    assert_eq!(lob_bytes(&mut c, cell(&rs, 0, 1)), big);
    assert_eq!(lob_bytes(&mut c, cell(&rs, 0, 2)), text.as_bytes());
    assert_eq!(lob_bytes(&mut c, cell(&rs, 1, 1)), b"in".to_vec());
    assert_eq!(lob_bytes(&mut c, cell(&rs, 1, 2)), b"row".to_vec());
}

/// LOBSETDATA / LOBTRUNCATE (in-place LOB writes) are REFUSED by default:
/// the frames match the official JDBC driver byte-for-byte and the server
/// acknowledges them, but from a Rust session it misapplies them (the target
/// LOB ends up emptied and the row can disappear — verified on DM
/// 8.1.2.128). The gate keeps user data safe; the optimistic flow is kept in
/// the ignored test below for future re-investigation.
#[test]
fn lob_inplace_write_refuses_by_default() {
    let Some(mut c) = gated() else { return };
        c.execute("DROP TABLE DM_RT_LBW").ok();
    c.execute("CREATE TABLE DM_RT_LBW (ID INT, B BLOB, C CLOB)").expect("create");
    c.execute("DELETE FROM DM_RT_LBW WHERE ID = 901").expect("pre-clean");
    c.execute("COMMIT").expect("pre-clean commit");
    let big: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let text = "达梦dm文字".repeat(2_000);
    c.execute_with_params("INSERT INTO DM_RT_LBW VALUES (901, ?, ?)", &[&big, &text]).expect("insert");
    c.execute("COMMIT").expect("commit");

    c.begin().expect("begin");
    let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").expect("select");
    let (mut b, mut cl) = (cell(&rs, 0, 0), cell(&rs, 0, 1));
    let (DmValue::LobLocator(blob), DmValue::LobLocator(clob)) = (&mut b, &mut cl) else { panic!("{b:?} {cl:?}") };
    let err = c.write_lob(blob, 2, b"XYZW").unwrap_err().to_string();
    assert!(err.contains("in-place LOB write is disabled"), "{err}");
    let err = c.truncate_lob(blob, 10).unwrap_err().to_string();
    assert!(err.contains("in-place LOB truncate is disabled"), "{err}");
    let err = c.write_lob(clob, 2, "x").unwrap_err().to_string();
    assert!(err.contains("in-place LOB write is disabled"), "{err}");
    // untouched: the in-transaction read still sees the original content
    let mid = c.read_lob(blob).expect("read");
    assert_eq!(mid.len(), 40_000);
    assert_eq!(&mid[2..6], &big[2..6]);
    c.rollback().expect("rollback");

    let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").expect("re-read");
    let persisted = lob_bytes(&mut c, cell(&rs, 0, 0));
    assert_eq!(persisted, big);
    c.execute("DELETE FROM DM_RT_LBW WHERE ID = 901").expect("cleanup");
    c.execute("COMMIT").expect("cleanup commit");
}

/// The optimistic in-place write flow
/// #11 EP failover: a multi-host DSN whose first endpoint is unreachable
/// connects via the second; `loginMode` parses (DSN-order connect in v1).
#[test]
fn dsn_multi_host_fails_over_to_second_endpoint() {
    if std::env::var("DM_TEST").is_err() {
        eprintln!("skip: DM_TEST not set");
        return;
    }
    let port = env("DM_PORT", "5236");
    let host = env("DM_HOST", "127.0.0.1");
    // first endpoint: an unreachable port on the loopback; second: the real server
    let dsn = format!(
        "dm://{}:{}@127.0.0.1:1,{}:{}/?loginMode=0",
        env("DM_USER", "SYSDBA"),
        env("DM_PASS", "SYSDBA001"),
        host,
        port
    );
    let opts = dameng::config::ConnectOptions::from_dsn(&dsn).expect("dsn");
    assert_eq!(opts.hosts.len(), 2, "EP list parsed");
    assert_eq!(opts.hosts[0].0, "127.0.0.1");
    assert_eq!(opts.hosts[0].1, 1);
    assert_eq!(opts.login_mode, 0);
    let mut c = dameng::Client::connect_with(&opts).expect("failover connect");
    let rs = c.query("SELECT 1 FROM DUAL").expect("query");
    assert_eq!(rs.rows.len(), 1);
}

/// #9 streaming Rows API: 150 rows (> one inline batch) stream row by row,
/// `max_rows` caps delivery, and an abandoned stream defers its cursor.
#[test]
fn query_rows_streams_and_caps() {
    let Some(mut c) = gated() else { return };
    c.execute("DROP TABLE DM_RT_STRM").ok();
    c.execute("CREATE TABLE DM_RT_STRM (ID INT)").expect("create");
    for i in 0..150 {
        c.execute_with_params("INSERT INTO DM_RT_STRM VALUES (?)", &[&i]).expect("insert");
    }
    c.execute("COMMIT").expect("commit");

    let opts = dameng::config::ConnectOptions::new(
        &env("DM_HOST", "127.0.0.1"),
        env("DM_PORT", "5236").parse().unwrap_or(5236),
        &env("DM_USER", "SYSDBA"),
        &env("DM_PASS", "SYSDBA001"),
    )
    .max_rows(10)
    .column_name_case(dameng::config::ColumnNameCase::Upper);
    let mut c = dameng::Client::connect_with(&opts).expect("connect");

    // streaming with the cap: 10 rows delivered, then drained
    let mut rows = c.query_rows("SELECT ID FROM DM_RT_STRM ORDER BY ID").expect("rows");
    let mut seen = Vec::new();
    while let Some(r) = rows.next() {
        let r = r.expect("row");
        seen.push(r.get_i32(0).expect("id"));
    }
    assert_eq!(seen.len(), 10, "max_rows caps the stream");
    assert_eq!(seen[0], 0);
    assert_eq!(rows.columns()[0].name, "ID", "columnNameCase=upper");
    drop(rows);

    // without the cap: all 150 rows stream across the batch boundary
    let mut c = dameng::Client::connect_with(
        &dameng::config::ConnectOptions::new(
            &env("DM_HOST", "127.0.0.1"),
            env("DM_PORT", "5236").parse().unwrap_or(5236),
            &env("DM_USER", "SYSDBA"),
            &env("DM_PASS", "SYSDBA001"),
        )
        .column_name_case(dameng::config::ColumnNameCase::Upper),
    )
    .expect("connect");
    let mut rows = c.query_rows("SELECT ID FROM DM_RT_STRM ORDER BY ID").expect("rows");
    let mut count = 0usize;
    let mut last = -1i32;
    while let Some(r) = rows.next() {
        let r = r.expect("row");
        let id = r.get_i32(0).expect("id");
        assert_eq!(id, count as i32, "streaming order");
        last = id;
        count += 1;
    }
    assert_eq!(count, 150, "all rows stream across batch boundaries");
    assert_eq!(last, 149);
    assert_eq!(rows.columns()[0].name, "ID", "columnNameCase=upper");
    drop(rows);

    // abandoned mid-stream: the next query on the same client still works
    // (deferred abandon), and the data is intact.
    let mut rows = c.query_rows("SELECT ID FROM DM_RT_STRM ORDER BY ID").expect("rows");
    let _ = rows.next();
    drop(rows);
    let rs = c.query("SELECT COUNT(*) FROM DM_RT_STRM").expect("query after abandon");
    assert_eq!(rs.rows.len(), 1);

    c.execute("DROP TABLE DM_RT_STRM").ok();
    c.execute("COMMIT").ok();
}
/// #10 connect options with wire/client behaviour: `max_rows` caps the fetch
/// loop (opts @7..15 carry it server-side), `columnNameCase` rewrites the
/// metadata names, `clobToBytes` returns in-row CLOB cells as bytes.
#[test]
fn connect_options_max_rows_name_case_clob_bytes() {
    let Some(mut c) = gated() else { return };
    c.execute("DROP TABLE DM_RT_OPTX").ok();
    c.execute("CREATE TABLE DM_RT_OPTX (ID INT, NOTE CLOB)").expect("create");
    for i in 0..30 {
        c.execute_with_params(
            "INSERT INTO DM_RT_OPTX VALUES (?, ?)",
            &[&i, &format!("row{i}")],
        )
        .expect("insert");
    }
    c.execute("COMMIT").expect("commit");

    let opts = dameng::config::ConnectOptions::new(
        &env("DM_HOST", "127.0.0.1"),
        env("DM_PORT", "5236").parse().unwrap_or(5236),
        &env("DM_USER", "SYSDBA"),
        &env("DM_PASS", "SYSDBA001"),
    )
    .max_rows(10)
    .column_name_case(dameng::config::ColumnNameCase::Upper)
    .clob_to_bytes(true);
    let mut c = dameng::Client::connect_with(&opts).expect("connect");

    let rs = c.query("SELECT ID, NOTE FROM DM_RT_OPTX ORDER BY ID").expect("query");
    assert_eq!(rs.rows.len(), 10, "max_rows must cap the fetch loop");
    assert_eq!(rs.columns[0].name, "ID");
    assert_eq!(rs.columns[1].name, "NOTE", "columnNameCase=upper");
    let note = cell(&rs, 0, 1);
    assert_eq!(note, DmValue::Bytea(b"row0".to_vec()), "clobToBytes returns bytes");

    c.execute("DROP TABLE DM_RT_OPTX").ok();
    c.execute("COMMIT").ok();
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
    let Some(mut c) = gated_opts() else { return };
    let big: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let text = "达梦dm文字".repeat(2_000);
    c.execute_with_params("INSERT INTO DM_RT_LBW VALUES (901, ?, ?)", &[&big, &text]).expect("insert");
    c.execute("COMMIT").expect("commit");

    c.begin().expect("begin");
    let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").expect("select");
    let (mut b, mut cl) = (cell(&rs, 0, 0), cell(&rs, 0, 1));
    let (DmValue::LobLocator(blob), DmValue::LobLocator(clob)) = (&mut b, &mut cl) else { panic!("{b:?} {cl:?}") };
    assert_eq!(c.write_lob(blob, 2, b"XYZW").expect("write"), 4);
    assert_eq!(c.write_lob(clob, 2, "中文写").expect("write clob"), 3);
    let mid = c.read_lob(blob).expect("read");
    assert_eq!(&mid[2..6], b"XYZW");
    c.commit().expect("commit");
    let rs = c.query("SELECT B, C FROM DM_RT_LBW WHERE ID = 901").expect("re-read");
    let persisted = lob_bytes(&mut c, cell(&rs, 0, 0));
    assert_eq!(&persisted[2..6], b"XYZW");
    assert_eq!(persisted.len(), 40_000);
    let cv = cell(&rs, 0, 1);
    let persisted_c = match &cv {
        DmValue::LobLocator(l) => String::from_utf8(c.read_lob(l).expect("read clob")).unwrap(),
        other => panic!("{other:?}"),
    };
    assert!(persisted_c.starts_with("达梦中文写"));
    c.execute("DELETE FROM DM_RT_LBW WHERE ID = 901").expect("cleanup");
    c.execute("COMMIT").expect("cleanup commit");
}

/// go-dm lobMode 2: the driver reads every LOB of a result set while its
/// transaction is still open, so cells hold the content itself and survive
/// the transaction's end; composite columns decode in the same pass.
#[test]
fn lob_mode_fetch_all_materializes_cells() {
    let Some(mut plain) = gated() else { return };
    setup_composite_lob_fixtures(&mut plain);
    let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    let text = "达梦dm ".repeat(3_000);
    let people = DmValue::array(
        "DM_RT_CP_PERSON_ARR",
        (1..=5).map(|i| DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text(format!("p{i}")), DmValue::Int(i)])),
    );
    plain.execute_with_params("INSERT INTO DM_RT_LB VALUES (1, ?, ?)", &[&big, &text]).expect("insert");
    plain.execute_with_params("INSERT INTO DM_RT_CP (ID, PA) VALUES (1, ?)", &[&people]).expect("insert");
    plain.execute("COMMIT").expect("commit");
    drop(plain);

    let opts = dameng::config::ConnectOptions::new(&env("DM_HOST", "127.0.0.1"), env("DM_PORT", "5236").parse().unwrap_or(5236), &env("DM_USER", "SYSDBA"), &env("DM_PASS", "SYSDBA001"))
        .lob_mode(dameng_types::LobMode::FetchAll);
    assert_eq!(
        dameng::config::ConnectOptions::from_dsn(&format!("dm://{}:{}@{}:{}/?lobMode=2", env("DM_USER", "SYSDBA"), env("DM_PASS", "SYSDBA001"), env("DM_HOST", "127.0.0.1"), env("DM_PORT", "5236")))
            .unwrap()
            .lob_mode,
        dameng_types::LobMode::FetchAll
    );
    let mut c = dameng::Client::connect_with(&opts).expect("connect");
    let rs = c.query("SELECT ID, B, C FROM DM_RT_LB").expect("select");
    assert_eq!(cell(&rs, 0, 1), DmValue::Bytea(big.clone()));
    assert_eq!(cell(&rs, 0, 2), DmValue::Text(text.clone()));
    c.execute("COMMIT").expect("commit");
    c.execute("SELECT 1 FROM DUAL").expect("next statement");
    let rs = c.query("SELECT PA FROM DM_RT_CP WHERE ID = 1").expect("select composite");
    let v = cell(&rs, 0, 0);
    let DmValue::Array { items, .. } = &v else { panic!("{v:?}") };
    assert_eq!(items.len(), 5);
    assert_eq!(items[4], DmValue::structure("DM_RT_CP_PERSON", [DmValue::Text("p5".into()), DmValue::Int(5)]));
    assert_eq!(
        cell_text(&rs, 0, 0),
        "DM_RT_CP_PERSON_ARR(DM_RT_CP_PERSON(p1,1),DM_RT_CP_PERSON(p2,2),DM_RT_CP_PERSON(p3,3),DM_RT_CP_PERSON(p4,4),DM_RT_CP_PERSON(p5,5))"
    );
}
