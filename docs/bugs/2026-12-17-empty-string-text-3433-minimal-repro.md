# 空串 TEXT 读取 -3433 最小复现（多列结果集）

- **日期**: 2026-12-17
- **关联**: [2026-12-17-text-empty-string-and-null-cell.md](2026-12-17-text-empty-string-and-null-cell.md)
- **结论先行**: 空串 TEXT 单元格在**多列结果集**中被 FETCH 应答打包为需要
  LOBREAD 的 cell，FetchAll 物化路径读取报 `-3433 表空间处于脱机状态`
  （表空间实际全部 ONLINE，为服务器误报性错误）。**单列结果集读同一行
  完全正常**。写入方式（绑定 / 字面量）**无关**——此前"参数化绑定写
  路径"的归因有误，以本文为准。
- **状态**: **已修复**（b1fa047b，2026-12-17）。真实根因不是本文假设的
  "空串 cell 按 off-row locator 打包"，而是**同行的 id 列**：INT 值 2 的
  cell 为 `02 00 00 00`，首字节恰为 LOB_OFF_ROW_FLAG(0x02)，FetchAll 物化
  把它误当 off-row locator（无列类型门禁）→ 对不存在的 blob 发 LOBGETLEN
  → -3433。本文矩阵逐条吻合：1 列 SELECT 无 INT cell 故不触发；写路径/
  首次执行/语句池均与该 cell 无关。修复 = 物化按列类型门禁（仅 LOB 族
  wire 码 19/12 与复合列），回归测试
  `fetchall_int_column_with_02_leading_value_no_3433`。本文代码修复后输出：
  `2col read ok: None` / `1col read ok: None` / `2col nonempty read ok:
  Some("aGVsbG8=")`。空串读为 `None` 属服务器对空 TEXT 的 NULL 样返回语义。

## 环境

- DM 8.1.2.128 单节点容器（`kongxr7/dameng:8.1`），`CASE_SENSITIVE=0` +
  UTF-8 初始化；
- rust-dameng main（8b13139 之后：含剥头修复与 NULL 挂起修复）；
- `V$TABLESPACE.STATUS$` 全部为 0（ONLINE）；disql 读同一行数据无损。

## 最小复现代码（已验证）

独立 cargo 项目（`[dependencies] tokio-dameng = { path = ".../tokio-dameng" }`,
`dameng-types = { path = ".../dameng-types" }`）：

```rust
use dameng_types::LobMode;
use tokio_dameng::{Client, ConnectOptions};

#[tokio::main]
async fn main() {
    let opts = ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", "SYSDBA001")
        .lob_mode(LobMode::FetchAll);
    let mut c = Client::connect_with(&opts).await.unwrap();

    c.execute("DROP TABLE REPRO_EMPTY").await.ok();
    c.execute("CREATE TABLE REPRO_EMPTY (id INT, s TEXT)").await.unwrap();
    let s8 = "aGVsbG8=";
    let s_empty = "";
    let id1 = 1i32;
    let id2 = 2i32;
    // 一行非空 + 一行空串（写入方式无关：绑定/字面量均触发）
    c.execute_with_params("INSERT INTO REPRO_EMPTY (id, s) VALUES (?, ?)", &[&id1, &s8])
        .await.unwrap();
    c.execute("INSERT INTO REPRO_EMPTY (id, s) VALUES (2, '')").await.unwrap();

    // 2 列结果集读空串行 → -3433
    match c.query_with_params("SELECT id, s FROM REPRO_EMPTY WHERE id = ?", &[&id2]).await {
        Ok(rs) => println!("2col read ok: {:?}",
            rs.iter().next().and_then(|r| r.get::<Option<String>>(1).ok()).flatten()),
        Err(e) => println!("2col SELECT ERR: {e}"),
    }
    // 1 列结果集读同一行 → 正常
    match c.query("SELECT s FROM REPRO_EMPTY WHERE id = 2").await {
        Ok(rs) => println!("1col read ok: {:?}",
            rs.iter().next().and_then(|r| r.get::<Option<String>>(0).ok()).flatten()),
        Err(e) => println!("1col SELECT ERR: {e}"),
    }
    // 非空行 2 列读 → 正常（对照）
    match c.query_with_params("SELECT id, s FROM REPRO_EMPTY WHERE id = ?", &[&id1]).await {
        Ok(rs) => println!("2col nonempty read ok: {:?}",
            rs.iter().next().and_then(|r| r.get::<Option<String>>(1).ok()).flatten()),
        Err(e) => println!("2col nonempty SELECT ERR: {e}"),
    }
    c.execute("DROP TABLE REPRO_EMPTY").await.ok();
}
```

## 预期输出

```text
2col SELECT ERR: server error -3433: 表空间处于脱机状态
1col read ok: None
2col nonempty read ok: Some("aGVsbG8=")
```

## 触发矩阵（逐级二分实测）

| 条件 | 是否触发 -3433 |
|---|---|
| 2 列 SELECT（`SELECT id, s`），空串行 + 非空行共存 | **触发**（首次执行即触发，与执行顺序、语句池无关） |
| 1 列 SELECT（`SELECT s`），同一张表同一行 | 不触发（读为 NULL 样 `None`） |
| 表中只有空串一行（无非空行），2 列 SELECT | 不触发 |
| 写入方式：绑定 `&""` / 字面量 `''` | 均触发（**写路径无关**） |
| 空串行上 `LENGTH/GETLENGTH`（disql） | 均为 0，数据无损 |

要点：

1. **决定因素是 SELECT 结果形状**（多列 + 空串 TEXT cell），不是写入
   路径——修正本 bug 此前记录中"参数化绑定写路径"的归因。
2. Locator 模式下同一行不报错（cell 以 NULL 样返回），验证时须用
   FetchAll 连接才能看到问题。
3. 失败行会**污染整表扫描**：含该行的表 `SELECT *` 直接 -3433，逐行
   `WHERE` 读取时把空串行放最后。

## 根因方向

多列 FETCH 应答中，空串 TEXT cell 的打包与单列时不同（疑似服务器按
off-row locator 形态打包零长 LOB），驱动 FetchAll 物化对该 cell 发起
LOBREAD → 服务器按错误位置读取 → -3433。修复建议（驱动侧）：

1. 物化前识别**零长 locator**（NBLOB 头中 length=0）直接置空内容，
   不发起 LOBREAD；
2. 或抓 wire capture（`docs/dameng_wireshark.lua`）核对多列 FETCH 中
   空串 TEXT cell 的确切格式（对照官方 JDBC）。
