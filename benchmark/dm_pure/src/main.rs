//! Benchmark: dm-pure crate (sync).
use dm_pure::{DmClient, Param};
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pass = std::env::var("DM_PASS").unwrap_or_else(|_| "SYSDBA001".into());
    let mut c = DmClient::new("127.0.0.1", 5236, "SYSDBA", &pass);
    c.connect()?;

    // A: 2000 single-row SELECT round trips
    let t = Instant::now();
    for _ in 0..2000 {
        let r = c.execute("SELECT 1 FROM DUAL", &[])?;
        if let dm_pure::ExecuteResult::Query { rows, .. } = r {
            std::hint::black_box(rows.len());
        }
    }
    let a = t.elapsed().as_millis();

    // B: 1000 parameterized INSERTs (auto-commit default true)
    let t = Instant::now();
    for i in 0..1000i64 {
        c.execute(
            "INSERT INTO DMBENCH VALUES (?, ?)",
            &[Param::Int(i), Param::Str(format!("name-{}", i))],
        )?;
    }
    let b = t.elapsed().as_millis();

    // C: fetch 20000 rows, single query
    let t = Instant::now();
    let r = c.execute("SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= 20000", &[])?;
    let n = match r {
        dm_pure::ExecuteResult::Query { rows, .. } => rows.len(),
        _ => 0,
    };
    let c_ms = t.elapsed().as_millis();

    println!("A={} B={} C={} rows={}", a, b, c_ms, n);
    c.execute("DELETE FROM DMBENCH", &[])?;
    Ok(())
}
