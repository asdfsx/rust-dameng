# rust-dameng 功能支持矩阵

状态日期:2026-12-16。行为验证基于 **DM8 8.1.2.128**(单节点容器实例);其他版本未经测试,服务器版本差异可能影响行为(见"已知问题")。

图例:✅ 支持且已验证 · 🟡 部分/受条件限制 · ❌ 不支持 · ⛔ 按决策放弃

---

## ✅ 支持的功能

### 连接与会话(sync `dameng` / async `tokio-dameng` 双 crate)

- TCP 连接、TLS(`connect_ssl`,客户端证书 `ssl_path`/`ssl_pwd`,PKCS#12/PEM)
- DES 加密登录(`loginEncrypt=1`,DH 握手 + DES-CFB 凭据,已在 8.1.2.128 验证可用)
- 连接选项:`charset`/`schema`/`timezone`/`auto_commit`/`isolation_level`/`compress`(zlib 协商)/`lobMode`/`max_row_size`/`connect_timeout`/`read_timeout`/`appName`/`osName`/`sessionTimeout`(登录头 @35..39)/`columnNameCase`(natural/upper/lower)/`compatibleMode`/`maxRows`/`clobToBytes`/`loginEncrypt`/`loginMode`
- **EP 多主机 DSN + 连接级故障转移**:`dm://user:pwd@host1:port1,host2:port2,...`,按序尝试,首个登录成功者胜出(实测:首端点不可达 → 自动切换)
- **连接池**(tokio):`ConnectOptions` 全量透传、空闲探测(`validate_after`)、取消安全、事务状态复位
- 语句池/预编译缓存(sync `pstmt_cache`,go-dm stmtPool 模型)
- 结构化错误(`ServerError{code, message}`,服务器负错误码 + 驱动正错误码)

### SQL 执行

- 静态 SQL / 参数化 SQL(EXEC 直接流 + prepare/BIND_EXEC2 双路径)
- 参数化 SELECT 分页(实测 20000 行全量取回)
- DML 影响行数、语句释放(避免 -2002 "unprepared" 语句表耗尽)
- 多结果集(存储过程隐式结果集,`next_result_set` 驱散)
- CURSOR 输出参数、OUT/INOUT 参数(含复合类型)
- 批量绑定执行(`execute_batch`)
- 语句缓存复用

### 事务

- begin/commit/rollback(显式)、auto_commit、隔离级别(read_uncommitted/read_committed/repeatable_read/serializable,SET ISOLATION)
- 事务内 DML 错误不回滚用户已做工作(已验证)

### 数据类型(dameng-types,对齐 go-dm `zzn.go` 线上类型表)

- 整型(INT/BIGINT/BIT/BOOL)、DECIMAL(精度/刻度保持)、浮点、二进制族
- 字符族(VARCHAR/CHAR,CLOB)、日期时间族(DATE/TIME/TIME_TZ/DATETIME/DATETIME_TZ/TIMESTAMP,打包格式解码)
- INTERVAL(DT/YM)、NULL 语义(空串 ≠ NULL)
- **复合类型**:ARRAY/VARRAY/嵌套表、CLASS/RECORD(含嵌套、空集合、NULL 字段、行外大值)、双向(入参打包/出参解码)

### LOB

- 读:`lob_length`、分块读(BLOB 32000 字节 / CLOB 16000 字符)、`lob_reader`/`lob_chunks` 流式迭代
- 流式入参(BLOB/CLOB > 2048 字节,PUT_DATA 分块)
- 定位符作参数绑定(行外读出内容绑定,go-dm `offRowBlobBinder`)
- `lobMode=1`(locator)/`2`(FetchAll,事务内读出内容)
- 就地写/截断:**默认拒绝**(见已知问题 #1),`lob_inplace_write=true` 实验开启

### 流式结果集(gap #9)

- tokio:`query_stream`/`query_stream_with_params` → `QueryStream`(async `next()`)
- sync:`query_rows`/`query_rows_with_params` → `QueryRows`(Iterator)
- 首批(~100 行)零往返,批耗尽才 FETCH;`max_rows` 截断;未读完 Drop → 延迟放弃

### 传输层

- 帧校验:XOR(默认)/ **CRC-32**(登录应答 @48 协商;标准 IEEE CRC-32,4 字节尾;本测试实例未启用,离线单测覆盖)
- 消息压缩(zlib,STARTUP 协商,大消息分块)

---

## 🟡 部分 / 受条件限制

| 功能 | 状态 | 说明 |
|---|---|---|
| 就地 LOB 写 | 🟡 | 帧(LOBSETDATA/LOBTRUNCATE)与官方 JDBC 逐字节一致、服务器接受,但 Rust 会话下**不落盘且有破坏性**(见已知问题 #1)。默认拒绝;`lob_inplace_write=true` 实验开启;乐观流程保留在 `#[ignore]` 测试 |
| CRC-32 实机验证 | 🟡 | 实现 + 离线单测完整;测试实例未启用 CRC(登录应答 @48 ≠ 1),实机验证不可行 |
| EP mode-based 排序 | 🟡 | `loginMode` 选项已接入;按模式排序端点需要先连后知的服务器角色,暂按 DSN 顺序连接 |
| 读写分离(rwSeparate) | 🟡 | 登录体字段位存在;主备路由需要主备环境验证 |
| 流式多结果集 | 🟡 | `call()` 的多结果集仍全量物化;`query_stream` 覆盖单结果集 |
| CLOB 分块大小 | 🟡 | 16000 vs 官方 32000 字节/块(纯外观,行为一致) |

---

## ❌ 不支持

| 功能 | 说明 |
|---|---|
| BDTA 行集格式 | 从不请求(`isBdtaRS` off);仅在做 BDTA 性能优化时才需要 |
| Kerberos 认证 | ⛔ 按决策放弃(需 KDC 环境;go-dm 也仅声明 DSN 键) |
| UKey / 第三方密码卡 | ⛔ 按决策放弃(需硬件/外接库,无法本地测试) |
| 读写分离完整语义 | 见上表 🟡 |
| sqlx/deadpool/bb8 生态适配 | ⛔ 按决策忽略(`sqlx/` 目录仅为辅助类型) |

---

## ⚠️ 已知问题

### #1 就地 LOB 写:服务器"确认不应用"(有破坏性)——已设门禁

- 帧与官方 JDBC 逐字节一致(长 LOB 变体、position 0-based、应答解析),JDBC 实跑落盘正常;
- 但 Rust 会话下服务器**接受而不应用**且具破坏性:LOB 被清空、行可能整个消失(disql 证实);
- 已穷尽排查:登录头/体逐项对齐(clientType、TLV、osUser)、DES 加密会话、STARTUP 6 字节尾、真随机密钥块、全 autoCommit、会话句柄 0/无 FETCH、INSERT 阶段逐字节——三种会话类别行为各异且全部破坏性;登录应答保留区两侧逐字节相同,分歧在服务器内部判定;
- **处置**:`write_lob`/`truncate_lob` 默认拒绝并给出明确错误;`lob_inplace_write=true` 实验开启;替代方案 = 读出 + UPDATE 流式参数(已验证);
- 后续:需官方协议文档或 dmPython 闭源 DPI 层逆向。

### #2 服务器版本兼容面窄

全部验证仅覆盖 DM 8.1.2.128 单实例。协议协商(msgVersion、CRC/压缩/lobMode)按该版本行为实现;其他版本(8.1.3.x 等)的登录应答字段偏移与分支行为可能不同,部署前需回归(离线套件 + `DM_TEST=1` 在线双套件)。

### #3 并行测试的共享 fixture 竞争(仅测试基建)

在线套件默认并行时,多个测试共用 `DM_RT_*` fixture 表(DROP/CREATE)会互相干扰——单线程(`-- --test-threads=1`)全绿。新增测试已改用独立表(DM_RT_OPTX/DM_RT_STRM),遗留测试共享表的历史结构未重构。

### #4 dameng-protocol 存在一个 pre-existing clippy lint

`LOG10_2` 近似值断言(decimal 模块)触发 clippy 拒绝,`cargo test` 不受影响。与本轮改动无关,未修。

### #5 sync crate 无连接池

连接池仅在 tokio-dameng;sync 需要池时需外部封装(或后续移植 pool.rs)。

### #6 语句表耗尽的缓解依赖释放路径

服务器按会话维护语句表;不释放会耗尽(-2002)。驱动在物化完成后释放/归池、流式未读完走延迟放弃——若进程直接退出连接由服务器会话回收兜底。
