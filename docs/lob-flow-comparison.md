# LOB 就地写:Rust vs Java(DmJdbcDriver8)抓包流程对比

2026-12-16。两个驱动执行**完全相同的操作序列**(同一张表 `DM_RT_LB`、同一行 ID=30、同样的数据:40000 字节 BLOB + 60000 字符 CLOB),都经过帧代理,逐帧对齐对比。

- Java:`LobProbe.java`(DmJdbcDriver8,`Blob.setBytes/truncate` + `Clob.setString/truncate`),25 个 C→S 帧。
- Rust:`tokio-dameng` 流程探针(相同步骤),30 个 C→S 帧。

## 结论速览

| 项 | Java | Rust | 影响 |
|---|---|---|---|
| 登录体 | 107 字节(5 字符串 + 客户端信息 TLV) | 55 字节(3 字符串 + 分隔符) | 会话能力类别不同(见 #8) |
| DML(DELETE/INSERT) | `EXEC(5)` 直接在**会话句柄 0** 上 | `OPE(91)` + 独立语句句柄 | 无直接影响 |
| SELECT | `EXEC(5)` 句柄 0,行随 meta **内联返回,无 FETCH** | 池化句柄 + `FETCH` 分页 | 无直接影响 |
| PUT_DATA 分块 | 32000 字节/块 | 16000 字节/块 | 无直接影响 |
| msg 8 提交 | 空体、头部全零 | 完全一致 | — |
| msg 29 长度 | 31 字节精确布局 | 完全一致 | — |
| msg 30 写 | 62 字节长 LOB 变体 | **逐字节同构**(仅定位符值不同) | 服务器对 Java 会话应用、对 Rust 会话破坏 |
| msg 31 截断 | 39 字节长变体(newLen i64) | 完全一致 | — |

## msg 30 处理流程对照(关键段)

Java(BLOB 列,`setBytes(2,"XYZW")`):

```
EXEC    h=0  auto=0  sql='SELECT B, C FROM DM_RT_LB WHERE ID = 30'
LOB_GETLEN   lob=0 id=… grp=4 file=0 page=… tab=… col=1 row=…  (31 字节)
ACK          长度 40000(8 字节应答)
LOB_SETDATA  lob=0 flags=3 id=… grp=4 file=0 page=… cur=(0,page) total=0
             tab=… col=1 row=… pos=1 dlen=4 data='XYZW'   (62 字节,无扩展尾)
ACK          written=4 新 id … 游标重置(-1)(34 字节)
LOB_TRUNCATE newLen=30000(i64)(39 字节)
ACK          newLen + 新 id(16 字节)
COMMIT (trx)
```

Rust(同序列):帧形状完全相同;position 同为 0-based(`offset` 直接下发)。

**position 语义定论**:帧内 position 是 **0-based**。
- go-dm `dm_build_217` 发送 `pos-1`;
- JDBC 两次独立抓包均为 `setBytes(2)` → position=1;
- 写入落点核验:`SUBSTR(B,20,1)` 输出首字节为原 0x00(不可见)后跟 XYZW,即落在 0-based 1 ✓。

(曾有一次"position=2/1-based"的记录,系人工誊抄参考帧时的笔误,已由两次独立实抓纠正。)

## 遗留问题

两侧协议字节无可区分差异,但服务器只对 Java 会话真正应用写入;对 Rust 会话"确认不应用"且具有破坏性(LOB 清空、行消失,disql 证实)。登录应答保留区两侧逐字节相同,说明分歧不在已对比的字段内。候选未排查项:凭据加密密钥材料、STARTUP 密钥块长度(Java 70 vs Rust 64 字节的有效负载)、以及服务器侧按客户端指纹(而非报文)分支的逻辑。

因此驱动默认拒绝就地写(见 `write_lob`/`ConnectOptions::lob_inplace_write`),乐观流程保留在 `#[ignore]` 测试中。
