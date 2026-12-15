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
use std::time::Duration;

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
