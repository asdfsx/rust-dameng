//! Flow-comparison probe: mirrors LobProbe.java step for step.
use dameng_types::DmValue;
use tokio_dameng::Client;

#[tokio::main]
async fn main() {
    let mut opts = tokio_dameng::config::ConnectOptions::new("127.0.0.1", 5239, "SYSDBA", "SYSDBA001");
    opts.lob_inplace_write = true;
    let mut c = Client::connect_with(&opts).await.expect("connect");
    c.begin().await.expect("begin");
    c.execute("DELETE FROM DM_RT_LB WHERE ID = 30").await.ok();
    c.commit().await.expect("commit");

    let big: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let mut sb = String::new();
    for _ in 0..10_000 { sb.push_str("达梦dm文字"); }
    c.execute_with_params("INSERT INTO DM_RT_LB VALUES (30, ?, ?)", &[&big, &sb.as_str()]).await.expect("insert");
    c.commit().await.expect("commit");

    c.begin().await.expect("begin");
    let rs = c.query("SELECT B, C FROM DM_RT_LB WHERE ID = 30").await.expect("select");
    let (mut b, mut cl) = (cell(&rs, 0, 0), cell(&rs, 0, 1));
    let (DmValue::LobLocator(blob), DmValue::LobLocator(clob)) = (&mut b, &mut cl) else { panic!("{b:?} {cl:?}") };
    println!("BLOB len={}", c.lob_length(blob).await.expect("len"));
    println!("SETBYTES ret={}", c.write_lob(blob, 2, b"XYZW").await.expect("write"));
    c.truncate_lob(blob, 30_000).await.expect("truncate");
    println!("TRUNCATE ok len={}", c.lob_length(blob).await.expect("len"));
    println!("CLOB SETSTRING ret={}", c.write_lob(clob, 6, "中文写").await.expect("write clob"));
    c.truncate_lob(clob, 20).await.expect("clob truncate");
    println!("CLOB TRUNCATE ok len={}", c.lob_length(clob).await.expect("len"));
    c.commit().await.expect("commit");

    let rs = c.query("SELECT DBMS_LOB.SUBSTR(B, 20, 1) FROM DM_RT_LB WHERE ID = 30").await.expect("re-read");
    let head = match cell(&rs, 0, 0) {
        DmValue::Bytea(v) => String::from_utf8_lossy(&v).to_string(),
        DmValue::LobLocator(ref l) => String::from_utf8_lossy(&c.read_lob(l).await.expect("read")).to_string(),
        other => panic!("{other:?}"),
    };
    println!("PERSISTED head={head:?}");
    c.execute("DELETE FROM DM_RT_LB WHERE ID = 30").await.ok();
    c.commit().await.ok();
}

fn cell(rs: &tokio_dameng::ResultSet, r: usize, col: usize) -> DmValue {
    rs.rows[r].get(col, &rs.columns).unwrap_or(DmValue::Null)
}
