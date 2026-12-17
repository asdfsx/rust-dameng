# QueryRow/QueryRowRef::get::<T>() 不剥离 in-row LOB 头，TEXT/CLOB 列读出脏字节

- **日期**: 2026-12-17
- **状态**: 已修复（2026-12-17）。tokio 版由 `decode_cell` 剥头；sync 版（dameng/src/row.rs）当日补齐同一实现——两 crate 的 `QueryRow::get` 与 `QueryRowRef::get` 全部走剥头路径，并各加回归测试（`test_query_row_get_strips_in_row_lob_head`，覆盖 13 字节旧头/43 字节扩展头/非 LOB 透传/借用迭代路径）。修复中一并纠正了类型码常量：列头用的是 wire 码（`response::code`，CLOB=19/BLOB=12），原实现误用旧编号 `dm_type::CLOB/BLOB`（14/13，13 在 wire 里是 BOOLEAN）。经 DM 8.1.2.128 实测：非空 in-row TEXT 读取正确。
- **影响**: `tokio-dameng` 与 `dameng`（sync）两个 crate 的 `row.rs`（同一份拷贝实现）
- **发现途径**: trustflow-capsule-manager 单元测试（rules 表含 4 个 TEXT 列）

## 关键事实

**TEXT 列的线上 type_code 是 19**（TEXT/CLOB 家族专用码），不是 CLOB 常量
14——探针打印列元数据实测：`("s", 19)`。go-dm/dmPython 同样按 19 标识
TEXT。修复时若只匹配 13/14 会漏掉全部 TEXT 列。

## 症状

对含 TEXT/CLOB 列的表执行 SELECT，经 `row.get::<String>(idx)` 读取时，
内容不是纯文本，而是**带 NBLOB 头的原始 cell**（flag 字节 0x01 + blob id +
长度 + 内容，旧格式头 13 字节、扩展格式 43 字节）。上游业务侧表现为
base64 解码失败：

```
DecodeError: "Invalid byte 1, offset 0."          ← 第一个字节是 flag 0x01
DecodeError: "Encoded text cannot have a 6-bit remainder."  ← 长度被头撑坏
```

纯 VARCHAR 列的表（data_key 等）完全正常，只有 TEXT/CLOB 列受影响；
写入正常（INSERT/MERGE 落盘内容正确），仅读取路径损坏。

## 根因

两条读取路径行为不一致：

| 路径 | 处理 |
|---|---|
| 协议层 `Row::get(idx, columns)`（dameng-protocol/src/message.rs/response.rs） | 走 `decode_value(CLOB/BLOB, data, ...)` → `lob_in_row_data()` **正确剥离 in-row 头**，out-of-row 返回 locator |
| `QueryRow::get::<T>()` / `QueryRowRef::get::<T>()`（tokio-dameng/src/row.rs:593/606、dameng/src/row.rs:587/595） | 直接 `T::decode(raw_cell_bytes)`，**不看列类型、不剥头** |

README/feature-matrix 宣称的 SQLx 风格 `row.get::<T>(idx)` 正是后者，
与文档承诺不符。与 `lobMode` 无关：materialize_lobs 只重写 out-of-row
cell，in-row cell（小值内联，恰是业务常见 case）在任何模式下都带头。

## 复现

DM 8.1.2.128（本地容器），CASE_SENSITIVE=0 + UTF-8 初始化：

```sql
CREATE TABLE t1 (id INT, s TEXT);
INSERT INTO t1 VALUES (1, 'aGVsbG8=');   -- 任意小文本
-- SELECT s FROM t1 后 row.get::<String>(0) 返回的头 13 字节非内容
```

实际触发：capsule-manager `rules.signature`（TEXT）读回后
`base64_decode` 报上述错误（CM_TEST schema，CM_TEST_DB_URL 指向本地容器）。

## 修复方案

在两个 crate 的 row.rs 中，`get::<T>()` 解码前按列类型剥离 in-row 头：

```rust
fn decode_cell<'a>(
    row: &'a dameng_protocol::Row,
    columns: &'a [dameng_protocol::Column],
    idx: usize,
) -> Option<&'a [u8]> {
    let value = row.values.get(idx).and_then(|v| v.as_deref())?;
    let Some(col) = columns.get(idx) else { return Some(value) };
    let is_lob = matches!(col.type_code,
        19 | dameng_protocol::message::dm_type::CLOB | dameng_protocol::message::dm_type::BLOB);
    if is_lob && value.first() == Some(&dameng_types::LOB_IN_ROW_FLAG) {
        if let Some(inline) = dameng_types::lob_in_row_data(value) {
            return Some(inline);
        }
    }
    Some(value)
}
```

两个 `get()` 都改走该辅助函数。验证方式：
capsule-manager dameng_storage 全套单测（5/5，含多 TEXT 列 join 行）
+ 新增 TEXT 往返探针（小值 / 空串 / 中文 / >2048 出行值）。

## 备注

- `ResultSet` 消费式迭代（`into_iter`）产 `QueryRow`，借用式迭代
  （`iter`）产 `QueryRowRef`，两条路径的 get 都要改。
- 临时规避（上游未修时）：业务侧改用协议层
  `row.row.get(idx, &row.columns)` → `DmValue::Text`。
