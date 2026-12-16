# 与 go-dm 的差距清单（改进项）

对照官方 Go 驱动 go-dm 8.1.5.88（`/Users/sunxia/git-project/go-dm/dm`）盘点本仓库驱动的可改进项。
证据来源：go-dm 源码盘点（混淆代码，文件为单字母命名）、本仓库代码审查、以及 DM 8.1.2.128 容器上的实测。
状态随修复进度更新；每项修复后在“状态”列标注，细节见文末“已修复项的细节”。

## P0 正确性

| # | 差距 | go-dm 的做法 | 本驱动原状 | 证据 | 状态 |
|---|---|---|---|---|---|
| 1 | 参数化 SELECT 只返回内联批（tokio 1 行 / sync 0 行） | 参数化查询完整分页，20000 行全回 | tokio：`BIND_EXEC2` 帧用 `build_message + encode_payload` 发出，帧头 opts 全零 → 线上 `maxRows=0` → 服务器发完内联批即结束语句，FETCH 报 -2002 被静默吞掉。sync：响应帧为纯行帧（`col_count=0`），被当成 DML ACK 解析 | 实测：go `rows=20000 first=1 last=20000`；rust tokio `left: 1 right: 5000`、sync `rows=0` | **已修复** |
| 2 | 取消安全无显式保障 | ctx 取消 → 标记 canceled 并关闭连接 | 无“操作进行中”标记；`PooledConnection::drop` 无条件归还连接；`Pool::get` 在连接途中被取消会泄漏信号量许可 | 实测 `select!` 中途取消大查询：后续行为不确定（有时正常、有时 `connection closed`）；池内仅靠借用时的 `SELECT 1` 探测碰巧兜底 | **已修复** |

## P1 健壮性 / 易用性

| # | 差距 | 本驱动原状 | go-dm | 状态 |
|---|---|---|---|---|
| 3 | 连接池不接受 `ConnectOptions` | `Pool::new(host, port, user, pass, cfg)` 内部走 `Client::new().connect()`，TLS/压缩/时区/schema/charset/login_encrypt 全部丢失 | connector 持有全部 DSN 选项 | **已修复** |
| 4 | 每次借用都跑 `SELECT 1 FROM DUAL` 健康探测 | `Pool::get`，每次借用 2 个往返 | database/sql：不在借用时探测；通信错误返回 `ErrBadConn` 由池丢弃连接并在新连接上重试 | **已修复** |
| 5 | 错误码非结构化 | 查询错误塞进 `QueryFailed(String)`，边界逻辑用 `msg.contains("-2002")` 字符串匹配；`ServerError(i32, String)` 变体闲置 | `DmError{ErrCode, ErrText}`，`Error %d: %s` | **已修复** |
| 6 | BDTA 行集格式不支持 | `from_wire` 直接返回 Err | 需客户端登录时请求 `isBdtaRS`（默认 false）服务器才发 | **非当前缺口**：本驱动从不请求，该分支不可达；仅在开启 BDTA 做性能优化时才需要 |
| 7 | 类型覆盖窄 | 无 INTERVAL、ARRAY/CLASS/CURSOR、多结果集（TIME_TZ/DATETIME_TZ 原本已支持） | 全覆盖（`zzn.go:346-433`、`u.go:807-981`） | **第一批已修复**（INTERVAL、`get_bool`、`get_time`）；**第二批已修复**（ARRAY/VARRAY/嵌套表、CLASS/RECORD，含嵌套、空集合、NULL 字段、行外大值）；**第三批已修复**（多结果集、CURSOR 输出参数）；**第三批已修复**（多结果集、CURSOR 输出参数、复合参数绑定） |
| 8 | LOB 能力 | ~~仅 `read_lob` 一次读全；无分块流式、无 lobMode、无写/截断~~ | `lobMode 1/2`、`DmBlob` Read/Write/Truncate | **已修复**（读/流式/lobMode/绑定全覆盖；in-place 写见 #8 详情：官方驱动不发、本服务器不落盘） |
| 9 | 结果集全量物化 | `query()` 内部 fetch 到底；`fetch_more` 公开但无流式 Rows API | `Rows.Next` 按需分批取 | **已修复**（tokio `query_stream[_with_params]` + sync `query_rows[_with_params]`：借用式 `Rows`/`QueryStream`，首批判零往返、批耗尽才 FETCH；max_rows/columnNameCase/clobToBytes/lobMode 全部生效；Drop 未读完走 multi_stmt 延迟放弃，读完归还池/释放语句） |

## P2 功能面

| # | 差距 | go-dm | 状态 |
|---|---|---|---|
| 10 | 连接选项缺：`appName/osName`、`sessionTimeout`（服务端超时）、`columnNameCase`、`compatibleMode`、`maxRows`、`clobToBytes`、`continueBatchOnError/batchType` | 全部 DSN 可配 | **已修复**（appName/osName/sessionTimeout/columnNameCase/compatibleMode/maxRows/clobToBytes 全部接入：登录体第三串即 appName——此前的"分隔符"就是空 appName；sessionTimeout 走登录头 @35..39；maxRows 进 EXEC opts @27..35 + FETCH 截断；columnNameCase/clobToBytes 为客户端后处理。`continueBatchOnError/batchType` 随 executeBatch 功能将来一并做） |
| 11 | 高可用：EP 组、`loginMode` 主备排序、故障转移、`driverReconnect`、读写分离 | 完整（`x.go`/`y.go`/`zf.go`/`zg.go`） | **部分已修复**（多主机 DSN（EP 组，`host1:port1,host2:port2,...`）+ 连接级故障转移按序尝试 + `loginMode` 选项；mode-based 排序与读写分离需要主备环境/登录应答中的模式字段，暂缓；中途自动重连暂缓） |
| 12 | 安全：Kerberos、UKey、第三方密码卡插件、通信加密 + CRC-32 登录 | 支持 | **部分完成**（TLS 通信加密已有 connect_ssl；CRC-32 帧校验已实现：算法 = 标准 IEEE CRC-32、4 字节尾、覆盖 [0,64+body]，协商位 = 登录应答 @48==1（go-dm Dm_build_933）——需服务器启用，本测试实例未启用故离线单测覆盖；Kerberos/UKey/密码卡按决策放弃——需 KDC/硬件，无法本地测试） |
| 13 | 生态：无真正的 sqlx/deadpool/bb8 适配（`sqlx/` 目录只是辅助类型）；无 ORM 集成 | 自带 gorm dialect | 待讨论 |

## P3 小项

| # | 差距 | 状态 |
|---|---|---|
| 14 | `log` 仅 3 处调用点，无 SQL 日志/慢 SQL 统计；无 i18n | 待讨论 |
| 15 | 列 `baseName` 已请求但在 `Column` 中丢弃；`fetch_more` 的 prefetch 字节参数被忽略 | **已修复**（`Column.base_name` 存储并公开；fetch_more 的 prefetch 以 i32 写入 FETCH 头 @18..22，clamp [32,65536]，≤0 时保持已验证帧形） |
| 16 | **dameng-types 4 个测试陈旧**：断言用旧类型码（INT=4），实现已按 `zzn.go` 线上表（INT=7）修正 | **已修复**（断言已对齐线上类型码） |
| 17 | **sync crate 预存在失败**：`blob_roundtrip_returns_inserted_bytes`（BLOB 回读全 0）、`stmt_cache_reuses_prepared_statements`（相同 SQL 缓存条目数 ≠ 1） | **已修复**（根因见下） |
| 18 | **空结果集伪造出一行全 NULL 的垃圾行**（表现为 `get::<T>` 报 `column is NULL`，`async_query` 示例因此失败）；参数化空结果还会卡满 30s 读超时 | **已修复** |

## 已修复项的细节

### #1 参数化 SELECT 分页

根因有三层，均已修复：

1. **帧头缺执行选项**：`do_query_with_params` 改用 `BindExec2Message::encode_frame`，`maxRows=INT64_MAX` 随帧头上线路。
2. **PREPARE 响应未解析结果列**：绑定路由的数据帧只含行、不含列描述符（列在 PREPARE 响应里）。新增 `PrepareMeta::from_frame`，按 go-dm `zq.go dm_build_480/857` 的布局解析：帧头 `@22 paramCount`、`@24 colCount`；payload = 参数描述符（32B 定长 + 名称串）在前，结果列描述符在后。原 `from_bytes` 把类型名当参数名、把 nullable 当 io，且遇到无名参数（如 `?`）就停止解析——已替换。
3. **sync crate 语句分配方式不一致**：`acquire_prepared` 原用 `READY` 帧充当语句分配（不带 `readBaseColName=1`），返回的列描述符不带 baseName，与 `parse_column` 的格式假设不符。统一改用 `allocate_statement()`（msg 3 + flag 1），与 tokio 一致。

回归测试：`tokio-dameng/tests/async_residual.rs::parameterized_select_is_paginated`、`dameng/tests/server_roundtrip.rs::parameterized_select_is_paginated`（5000 行逐行断言）。

### #2 取消安全

- `Client` 新增 `in_flight` 标志 + `wire_op!` 宏，包住全部 17 个走网络的公开方法。future 被中途丢弃时标志保持为 set；下一次公开调用 `check_abandoned` 检测到后关闭连接并返回明确错误（`previous operation was cancelled mid-flight; connection discarded`），绝不读取残留帧。内部代码一律调用未包装的 `*_inner`，因此公开入口处标志为 set 只可能是“被中断”。
- `PooledConnection::drop`：`in_flight` 为 true 时直接丢弃连接（不归还池）。
- `Pool::get`：用 `PermitReservation` 守卫取代裸 `mem::forget(permit)`，`get()` 中途被取消时归还信号量许可（原先会永久损失一个池槽位）。

回归测试：`tokio-dameng/tests/async_residual.rs::cancelled_query_discards_connection`（裸 Client `select!` 取消后快速失败；池内 abort 任务后下一个借用者拿到健全连接，循环 3 次）。

### #17 sync crate 两个预存在失败

- **BLOB/CLOB 行内值读成全 0**：服务器对 `NewLobFlag=1` 会话（本驱动登录固定发 1）使用 43 字节扩展 LOB 头，`lob_in_row` 却按 13 字节旧头取数据。两种头部 `len` 都在偏移 9，用 cell 长度（`13+len` vs `43+len`）即可精确区分。两个 crate 共用该代码，均受影响。
- **无参 `execute()` 把每条语句都 prepare**：sync 的 `execute()` 走 `do_prepare_execute(&[], …)`，连 DDL 都进预编译缓存（多 3 个往返，挤占 LRU）。改为与 tokio/go-dm 一致的 OPE 直发。

### #5 结构化错误

`dameng_protocol::error::ServerError { code, message }`（对应 go-dm `DmError{ErrCode, ErrText}`），`ServerError::from_frame` 按会话编码解码错误文本（长度 u32 @12、文本 @16）。两个 crate 的 `Error::ServerError(ServerError)` 取代原元组变体；`QueryFailed(String)` 删除，所有携带服务器错误码的站点（prepare/exec/fetch/LOB/allocate/free/commit/rollback/set_isolation/login）统一返回 `ServerError`；“no rows returned” 改为 `Error::RowNotFound`。`code` 模块对齐 go-dm 客户端错误码（`za.go:20-87`），`server_code` 列出驱动依赖的服务器码。API：`err.code()`、`err.is_code(-2002)`；分页边界判断改为码比较。顺带删除 7 个从未被构造的变体。

实际输出：`server error -2106: 第1 行附近出现错误:\n无效的表或视图名[DM_RT_NO_SUCH_TABLE]`，`err.code() == Some(-2106)`。

### #4 池存活探测（database/sql 语义）

- 借用时不再对每条空闲连接跑 `SELECT 1`；仅当连接空闲时长 ≥ `PoolConfig::validate_after`（默认 30s，`None` = 不探测）才探测；超过 `max_lifetime` 的连接不再借出（该字段原先从未生效）。
- 死连接必被丢弃：Client 在写失败/读错误/EOF 时置 `Closed`，`PooledConnection::drop` 不归还已关闭或操作中被中断的连接。
- `ErrBadConn` 语义：借出后的**第一次**操作遇网络失败，说明连接借出时已死——替换连接并重试一次；之后的失败原样返回（语句可能已到达服务器）。
- 删除 `PoolConfig::min_idle` / `idle_check_interval`（接受但从未实现）。
- 实测：池化 checkout + `SELECT 1` 往返 1.36~1.53ms → 0.64~0.74ms。

### #7 第一批：INTERVAL / TIME / BOOL

- 新增 `dameng_types::interval`：`IntervalYm`（线上 12B：years/months i32、scale 字节、kind 字节）、`IntervalDs`（24B：days/hours/minutes/seconds/micros i32、scale、kind）。负区间各字段分别取补码。`Display` 移植 go-dm `DmIntervalYM/DmIntervalDT.String()`，输出即合法 DM 字面量，如 `INTERVAL '02 03:04:05.678901' DAY(2) TO SECOND(6)`。
- `Row::get_str` 支持 INTERVAL（原先 `DecodeError`）；新增 `get_interval_ym` / `get_interval_ds` / `get_bool` / `get_time`；TIME 列的 `get_str` 不再带 `1900-01-01` 占位日期。
- `DmValue::IntervalYm / IntervalDs` + `decode_value` 分支；sqlx 辅助路径可按文本绑定区间参数。

### #18 空结果集

- 根因不在类型化取值：空结果的数据帧只有列描述符、没有行，`from_wire` 的自适应解析在这种情况下把 `walk_from` 落回 0，把描述符字节当成行解析出 1 行全 NULL。这是首轮修 SELECT 丢行时引入的回归。修复：行起点始终取最后一个成功解析的描述符之后，即使其后没有字节。
- 参数化空结果：BIND_EXEC2 的应答是一个 body=0 的纯行帧，两个 crate 都把它当“通知帧”（≤30B）跳过后等下一帧，直到 30s 读超时。tokio：绑定路由上的空帧即应答；sync：绑定路由分支提到跳过循环之前。
- 验证：`async_query` 示例（含 NULL 地址行）输出 `2 Bob None`。

### #7 第二批：ARRAY / CLASS / RECORD

- 复合列在列描述符里是 `BLOB + scale 5`（go-dm `isComplexType`），列描述符数组之后紧跟每个复合列的 **TypeDescriptor**。此前驱动完全不知道该结构，任何查询一旦选中复合列，行起点就错位、整行解析成垃圾。
- 新增 `dameng_types::complex`：`TypeDescriptor::unpack`（移植 go-dm `zzp.go:366-488`：ARRAY/SARRAY、CLASS 集合（objId=4：VARRAY/嵌套表）、CLASS/PLTYPE_RECORD 记录、标量），`decode_object_blob`（移植 `zzo.go` `bytesToObj/bytesToNestTab/bytesToTypeData`），`complex_text` 输出 `TYPE(v1,v2,…)`（与 disql 渲染一致，NULL 元素写作 `NULL`；类型名不带 schema）。
- `Column.type_desc` 承载描述符；`FetchResponse::from_wire` 优先按帧头列数确定性解析，再按自适应回退；`Row::get_str` / `Row::get` 自动解码行内值（`DmValue::Array` / `DmValue::Struct`）；行外大值返回 `LobLocator`，用 `Client::read_composite(locator, &desc)` 一步读取并解码。
- 未覆盖：复合类型作为**参数绑定**（go-dm `DmArray`/`DmStruct` 入参）、SARRAY 的独立布局（按 go-dm 移植但本服务器无样本可验证）。

### #7 第三批：多结果集 / CURSOR 输出参数

- **-7036 不是错误**：行取完后的 FETCH 返回 `-7036`（body=0）表示“行结束，可询问是否有下一个结果集”；原先被当成服务器错误，`CALL` 多结果集过程直接失败。现在记为 `ResultSet::more_results`。
- **消息 44（FETCH_RESULT_SET，go-dm `Dm_build_122`）**：帧头 `@20` 写 i16 结果集编号，对一个语句取第 n 个结果集；应答是普通结果帧（列 + 首批行）。“没有了”的应答是 `type=0 code=111` 加一段提示文本。`Client::next_result_set(&mut rs) -> bool` 逐个推进；未消费完的结果集在下一条语句执行前自动释放（缓存的预编译语句除外，其下一次 EXEC 自然取代）。
- **CURSOR 输出参数**（`Client::call(sql, &params)`，游标位置传 `None`）：按服务器在 prepare 元数据里报告的方向处理——
  - `OUT`（本服务器 8.1.2.128 的行为）：不带值绑定，游标的结果集**直接作为 CALL 的应答**返回，格式 `[OUT 参数值][列描述符][首批行]`（帧头 `@32` = OUT 参数个数）。这修正了 `ExecResponse::from_wire` 里 OUT 参数值的解析位置（在列之前，而非之后）；多个游标按参数顺序经 `more_results` 依次取回；行数超过首批的继续 FETCH。
  - `INOUT`（go-dm 抓包所见行为，本服务器未出现，未能实测）：为游标参数单独分配语句，绑定值为 `4 保留字节 + i32 语句号`（无长度前缀），CALL 后对该语句发消息 44（编号 1）取游标。
  - 服务器拒绝不匹配的绑定并直接断连（服务器日志 `cmd 13 validate error!`）——错误组合（OUT 带值、INOUT 不带值、INOUT 带值）均已实测排除。
- 自动提交的 COMMIT 推迟到所有游标取完之后（提前提交会关闭待取的结果集）。
- 连接池补上 `call` / `next_result_set` / `read_composite` 委托（`read_composite` 在第二批提交说明中声称已加，实际遗漏）。
- 测试：`procedure_with_multiple_result_sets`、`cursor_out_parameters`（单游标 300 行跨批、双游标、无游标过程），两个 crate 各一份。

### #8 第三批：LOB 流式参数、lobMode 与写路径

- **流式绑定**：BLOB/CLOB 参数超过 2048 字节（go-dm `Dm_build_463`）不再内联，而是先以 PUT_DATA（msg 14）按 16000 字节分块发送，绑定值占位为 0 长度（go-dm `dm_build_244`）。帧格式逐字节核对过 go-dm 抓包：参数下标在**帧头 @20**（u16），body 为 `i32 长度` + `i32 -1`（扩展 LOB 格式标记）+ 数据。此前实现把下标写进 body、且无声明步骤，服务器一律断连。
- **参数声明（msg 90）**：流式之前必须发一条"参数描述符"帧（无值，帧头 @20 = 参数个数，go-dm `Dm_build_378`）——抓包对比发现 go-dm 在有行外参数时先发它，否则服务器断连。
- **扩展 LOB 格式**：会话一律按官方驱动 `NewLobFlag=true` 登录（此前为 false）——msg 14/29/30/31/32 的帧随之使用扩展布局。此前 OFF-ROW 判定还用错类型码（13/14 → 应为 12/19）。
- **LOB 定位符作参数**：行外定位符先读出内容再按普通数据绑定（go-dm `offRowBlobBinder`）；行内定位符直接取内联数据。
- **lobMode**：`ConnectOptions::lob_mode` / DSN `lobMode=1|2`（go-dm 同名参数）。`FetchAll`(2) 在取完结果集、事务仍打开时读出全部 LOB 并把单元格改写为内联值——BLOB 为字节、CLOB 为文本、复合列直接解码——事务结束后仍可用。默认 `Locator`(1) 行为不变。
- **读写 API**：`lob_length`（msg 29）、`read_lob_chunk`（msg 32 单次往返，BLOB 按字节/CLOB 按字符）、`lob_chunks`（sync 迭代器）/`lob_reader`（tokio，32000 字节/16000 字符每块）、`write_lob`（msg 30，16000 字节分块，首/尾块标志）、`truncate_lob`（msg 31）、连接池全部代理。
- **写入的真相（2026-12-15 用官方 JDBC 驱动彻底查明）**：
  - go-dm 的就地 LOB 写**静默不持久化**（全程帧代理抓包证实：`DmBlob.Write(3,"XYZW")` + `DmClob.Truncate(6)` 成功返回，但线上一帧 msg 30/31 都没有——行内走 `setLocalData`，行外内容在 Scan 时已整体读入本地，写入只落本地副本）。
  - **DmJdbcDriver8（官方 Java 驱动）能真正落盘**：帧代理实跑 `Blob.setBytes(2,"XYZW")` + `truncate(30000)` + CLOB 同类操作，msg 30/31 真实发出、应答 written/新 id 正确、提交后 `DBMS_LOB.SUBSTR` 可见。据此把 msg 30/31 布局修正并逐字节核对：**长 LOB 变体**——`totalOffset i64`、`position i64`、`newLen i64`、无扩展尾；msg 30 应答 34 字节（written + 新 id + group/file/page + curFile/curPage/curOffset/totalOffset = -1 游标重置），msg 31 应答 16 字节（newLen i64 + 新 id i64）；**帧内 position 是 1-based**（JDBC `setBytes(2)` 发 2）。msg 29 用 31 字节精确布局（tab/col/rowid、无 ex 尾）——39 字节变体会走到不同服务分支（应答 4 字节）。
  - **但 Rust 会话下服务器不真正应用**：登录头逐项对齐 JDBC（clientType=2、@43/@44=1、登录体 5 字符串 + 客户端信息 TLV、STARTUP 真随机密钥块、DES 加密凭据登录修复可用）后，msg 30 被接受（无 -2201/-7112）却**不落盘**——LOB 被清空、行可能整个消失（disql 证实行 904 消失）。clientType=5 会话则 -2201 或"确认写入但全零"。两侧登录应答的保留区逐字节相同，无法从线级报文区分差异，剩余会话协商细节未知。
  - **驱动策略**：`write_lob`/`truncate_lob` 默认**拒绝**并给出明确错误（帧已验证但服务器会破坏数据），`ConnectOptions::lob_inplace_write = true` 可实验性开启；要持久化整个值用 读出 + UPDATE 流式参数（已验证）。乐观流程保留在 `#[ignore]` 测试里（`lob_inplace_write_jdbc_shape_persists`，sync+tokio）供未来继续排查。
  - **排查实验矩阵（2026-12-16，全部穷尽）**：逐字节对齐登录/流程后仍不落盘。已排除：STARTUT 6 字节尾部（补齐后 STARTUP body = 87 字节与 JDBC 等长，但 228 仍 29 字节无 challenge——真正请求密钥交换的是头部 @28 loginEncrypt=1/@29 cryptoMode=2）；DES 加密登录（ct2 头部 + 会话密钥派生正确、登录成功）→ 写 -2201；全 autoCommit=false 会话 → -2201；EXEC 会话句柄 0/无 FETCH → 不变；INSERT 阶段（PARAM_DESC(90)/PUT_DATA(14)/BIND(13)）逐字节一致（仅分块 16000 vs 32000，无影响）。三种会话类别行为各异且全部破坏性：ct5+短帧=全零、ct2 明文+长帧=LOB 清空/行消失、ct2+DES+长帧=-2201。登录应答保留区两侧逐字节相同——分歧不在任何已对比的线级字段内，剩余判定在服务器内部（疑似按客户端指纹/密钥派生方式的会话类别）。后续排查需官方协议文档或 dmPython 的 DPI 层逆向。
- **新发现的读侧 bug（已修）**：in-row 单元格解码把数据偏移硬编码为 13 字节头；扩展 LOB 格式的头是 43 字节，导致读出全零。现统一走 `lob_in_row_data`（自适应 13/43）。另修正 4 个陈旧的类型码断言（#16 遗留）。
- **复合参数绑定**（go-dm `DmArray`/`DmStruct` 入参）：参数描述符带打包的类型描述符（CLASS/RECORD/ARRAY 精度 = 打包大小；复合 BLOB 精度 = 对象 id）；值序列化与 go-dm `fromArray`/`fromStruct` 一致（集合 `ctlnToBytes`、ARRAY 5×i32、SARRAY 2×i32、对象 `[0][i32][字段]`、记录 `[i32][字段]`；列形式再包 magic+检查描述符）。OUT 复合参数按服务器描述符解码。服务器对不匹配绑定的反应是断连（一次把测试服务器打崩，重启恢复）——绑定形状已逐字节核对 go-dm。
- 测试：两个 crate 各 6 个（列绑定、过程调用、错误路径、流式读、定位符绑定、lobMode），`composite_parameters_bind_*` 与 `lob_*` 全绿。

### #3 连接池接受 ConnectOptions

`Pool::new(opts: ConnectOptions, config)`，所有连接经 `Client::connect_with(&opts)` 创建；重置路径恢复 `opts.auto_commit`。全部调用方已迁移（示例 2 处、测试 1 处、池单测）。

回归测试：`tokio-dameng/tests/async_residual.rs::pool_honours_connect_options`（`auto_commit(false)` 的池连接 INSERT 不提交，另一会话看不到）。

## 验证记录（2026-12-15，#7 第三批 + #8 完成后）

- `cargo test --workspace`：dameng 31 ✓ / tokio 20 ✓ / dameng-protocol 126+9 ✓ / dameng-types 43 ✓（#16 的 4 个陈旧断言已修正）。
- `DM_TEST=1 cargo test -p tokio-dameng --test async_residual`：24/24 ✓（1 个 ignore：msg 30/31 未验证）。
- `DM_TEST=1 cargo test -p dameng --test server_roundtrip`：26/26 ✓（同上 1 个 ignore）。
- `stress_test` 示例（池并发 4 组）通过；`data_types`、`crud` 示例通过；`async_query` 示例失败为 #18。
