//! Benchmark: tokio-dameng (async driver, this repo).
use tokio_dameng::config::ConnectOptions;
use tokio_dameng::Client;
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pass = std::env::var("DM_PASS").unwrap_or_else(|_| "SYSDBA001".into());
    // 明文会话:与 dm-go/dm-pure 同条件。注:loginEncrypt=1 的 DES 会话
    // 在本服务器上每查询开销约 8.8x(服务器逐帧加解密),见 README。
    let opts = ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", &pass).auto_commit(true);
    let mut c = Client::connect_with(&opts).await?;

    // A: 2000 single-row SELECT round trips
    let t = Instant::now();
    for _ in 0..2000 {
        let rs = c.query_with_params("SELECT 1 FROM DUAL", &[]).await?;
        std::hint::black_box(rs.total_row_count);
    }
    let a = t.elapsed().as_millis();

    // B: 1000 parameterized INSERTs (auto-commit)
    let t = Instant::now();
    for i in 0..1000i32 {
        let name = format!("name-{}", i);
        c.execute_with_params("INSERT INTO DMBENCH VALUES (?, ?)", &[&i, &name])
            .await?;
    }
    let b = t.elapsed().as_millis();

    // C: fetch 20000 rows — pagination is internal to query()
    let t = Instant::now();
    let rs = c
        .query_with_params("SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= 20000", &[])
        .await?;
    let n = rs.rows.len();
    std::hint::black_box(&rs.rows);
    let c_ms = t.elapsed().as_millis();

    println!("A={} B={} C={} rows={}", a, b, c_ms, n);
    c.execute("DELETE FROM DMBENCH").await?;
    c.close().await?;
    Ok(())
}
