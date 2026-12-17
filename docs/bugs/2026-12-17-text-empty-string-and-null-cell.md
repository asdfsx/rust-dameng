# TEXT/CLOB 两个边界值缺陷：空串报 -3433，NULL 读挂起 30s 断连

- **日期**: 2026-12-17
- **状态**: NULL 挂起 **已修复**（2026-12-17）；空串 -3433 复核未复现（见下方复核表）
- **根因（NULL 挂起，已定位并修复）**: 应答帧分类用了"body ≤ 30 字节 = 短 ACK 通知"的长度启发式——而 NULL-only TEXT 行的应答是 **14 字节的数据帧**（header 标志 = 0xa0，与 62 字节正常数据帧相同），被吞成 ACK 后死等永不到来的数据帧，直至 read_timeout 断连。修复：按 **header_area 字节 20 的帧标志**分类（wire 实测：ACK=0x01、数据=0xa0、错误=0x00），不再用长度。挂起只在池化语句的第 2+ 次执行出现（首次执行走 EXEC+OPE 路径，数据帧较大），与复现规律吻合。
- **修复验证**: 两序列实测（NULL 先行/重复、非空×3 后 NULL）全部正确返回 `None`/内容；sync crate 因 bind 路由直接解析未受影响（实测 6 次 NULL 查询正常）；新增在线回归测试 `text_null_and_empty_rows_no_hang`（重复 NULL/非空/空串选择）
- **影响**: `tokio-dameng`（sync `dameng` 未复测，实现同源大概率相同）
- **发现途径**: trustflow-capsule-manager 的 TEXT 往返探针
  （.scratch/dameng-performance/dsn-schema-probe text-roundtrip bin）

## 现象（DM 8.1.2.128 容器，lobMode=FetchAll）

| 用例 | 结果 |
|---|---|
| 非空 in-row TEXT（8/26/60 字节，含中文） | ✅ 修复 type-19 剥头后读取正确 |
| 空串 TEXT（`''`）写入成功，SELECT 该行 | ❌ `server error -3433: 表空间处于脱机状态` |
| NULL TEXT 单元格（列允许 NULL，值为 NULL） | ❌ SELECT 挂起 30s（read_timeout），连接被销毁 |

同一数据 disql 直读完全正常（6 行含空串/NULL 全部返回）——**数据无损，
问题在驱动的读取路径**。所有表空间 `V$TABLESPACE.STATUS$=0`（ONLINE），
-3433 为服务器对异常 LOB 定位符读取的误报性错误。

## 初步分析

- **空串 TEXT**：服务器把零长 CLOB 存为 out-of-row（cell 首字节 0x02
  locator）。FetchAll 物化路径 `materialize_lobs` → `read_lob_inner`，
  locator 由 `from_nblob_head(raw).with_tab_col_id(col.lob_tab_id,
  col.lob_col_id)` 构造——疑似 TEXT(19) 列的 lob_tab_id/lob_col_id 元数据
  没有正确透传（或零长 locator 不应发起 LOBREAD，直接置空串即可），
  服务器按错误位置读 LOB → -3433。
- **NULL TEXT**：SELECT 一到含 NULL TEXT 的行就等满 read_timeout，之后
  连接被关（`NotConnected`）——像 FETCH/OPE 应答解析对 NULL CLOB 单元格
  的字段长度判读错了，多读/少读了字节导致协议失步。

## 2026-12-17 复核（bug 1 剥头修复后）

| 用例 | 当前结果（lobMode=Locator 与 FetchAll 均测） |
|---|---|
| 非空 in-row TEXT | ✅ 55 字节 cell（0x01 头），`get::<String>` 正确 |
| 空串 TEXT（字面量与参数化两条写路径） | ✅ 43 字节 in-row 头 + 零内容，读出空串；**-3433 未复现**（疑似原探针路径差异或服务器重启前后状态差异） |
| NULL TEXT 单元格 | ❌ **两种 lobMode 都挂起**（比原报告更严重：不限于 FetchAll）——SELECT 到含 NULL TEXT 的行即等满 read_timeout 后断连 |

复核命令要点：建表 `(ID INT, T TEXT)`，插入 1='hello 中文'、2=''（两种写法）、3=NULL，逐行 `WHERE ID=n` 单独 SELECT（挂起会销毁连接，需把 NULL 放最后测）。

## 待办

1. 抓 wire capture（docs/dameng_wireshark.lua）对照官方 JDBC 对 NULL TEXT 行的 FETCH 应答格式——驱动大概率把 NULL TEXT 单元格的长度判读错（多读/少读字节致协议失步，等待永远不会到的帧）；
2. 空 case 暂挂起（当前未复现，观察即可）；
3. NULL case：对 CLOB/TEXT 列的 NULL 标记修协议步进；修复前用户可用 `WHERE T IS NOT NULL` 规避。

## 复现

`.scratch/dameng-performance/dsn-schema-probe`（capsule-manager 仓库）：

```bash
cargo run --release --bin text-roundtrip
# id=2(空串) → -3433；id=6(NULL) → 30s 超时断连；其余全 OK
```

## 备注

- capsule-manager 的业务写入永不产生这两种值（rules 的 op/global 约束
  最小为 "[]"，signature 为非空 base64；data_meta.parents 为 VARCHAR
  非 TEXT），故主流程不受影响；
- 与 in-row 剥头缺陷（2026-12-17-queryrow-get-does-not-strip-inrow-lob-head.md）
  相互独立。
