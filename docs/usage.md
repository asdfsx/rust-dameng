# rust-dameng 使用说明

达梦数据库（DM8）的 Rust 驱动，纯 Rust 实现 DM 通信协议，无外部客户端依赖。

## crate 结构

| crate | 用途 |
|---|---|
| `tokio-dameng` | **异步驱动**（tokio），推荐。含连接池、sqlx 风格辅助 |
| `dameng` | **同步驱动**，API 形状与异步版一致 |
| `dameng-protocol` | DM 通信协议实现（帧、消息、加解密、压缩、CRC-32） |
| `dameng-types` | 数据类型与编解码（`DmValue`、`Row`、`LobLocator`） |
| `dameng-macros` | 过程宏 |

功能支持与已知问题清单见 [feature-matrix.md](feature-matrix.md)；协议格式见 [dameng-protocol.md](dameng-protocol.md)。

## 安装

```toml
[dependencies]
tokio-dameng = { path = "../tokio-dameng" }   # 异步（内部依赖 dameng-protocol / dameng-types）
# 或
dameng = { path = "../dameng" }               # 同步
tokio = { version = "1", features = ["full"] }
```

## 连接

### DSN

```
dm://用户名:密码@host:port[/schema]?参数=值&...
```

- 路径段 `/schema` 指定会话默认 schema（登录后执行一次 `SET SCHEMA`，与官方 JDBC `setSchema` 行为一致；连接级隔离，已验证同名表跨 schema 解析）。
- 多机 EP 写法：`dm://user:pass@host1:5236,host2:5236/schema?loginMode=0`。

支持的查询参数（`from_dsn`）：

| 参数 | 默认 | 说明 |
|---|---|---|
| `charset` | — | 字符集（utf8 / gb18030） |
| `auto_commit` | `true` | 自动提交；false 时用 `begin/commit/rollback` |
| `readTimeout` | `30`（秒） | 每帧读超时：服务器在窗口内未交付完整帧则销毁连接（挂起保护） |
| `lobMode` | `1` | `1`=LOB 单元格为定位符；`2`=读取时预取内容 |
| `loginMode` | `0` | EP 组登录模式：0 主库优先 / 1 仅主库 / 2 仅备库 / 3 备库优先 / 4 按 DSN 顺序 |
| `session_timeout` | `0` | 会话超时（传给服务器） |
| `ssl` | `false` | TLS 登录（`sslPath`/`sslPwd` 见 ConnectOptions） |
| `isolation_level` | `read_committed` | `read_uncommitted` / `repeatable_read` / `serializable` |
| `connect_timeout` | `10s` | TCP 连接超时 |

示例：

```rust
let mut c = tokio_dameng::Client::connect_from_dsn(
    "dm://SYSDBA:SYSDBA001@127.0.0.1:5236/SYSDBA?charset=utf8&auto_commit=true",
).await?;
```

### ConnectOptions（builder）

DSN 能表达的都能用 builder 表达，另有进阶项：

```rust
use tokio_dameng::config::ConnectOptions;

let opts = ConnectOptions::new("127.0.0.1", 5236, "SYSDBA", "SYSDBA001")
    .auto_commit(true)
    .schema("SYSDBA")              // 会话默认 schema
    .charset("utf8")
    .login_encrypt(true)           // DES 加密登录（默认 true；服务器拒绝时回退）
    .read_timeout(std::time::Duration::from_secs(30))
    .max_rows(1000)                // 单语句最大行数（0 = 不限）
    .column_name_case(tokio_dameng::config::ColumnNameCase::Upper)
    .clob_to_bytes(false)          // true 时 CLOB 单元格按字节返回
    .lob_inplace_write(false)      // 就地 LOB 写（LOBSETDATA/LOBTRUNCATE，需服务器支持）
    .hosts(vec![("h1".into(), 5236), ("h2".into(), 5236)])  // EP 组
    .login_mode(0);
let mut c = tokio_dameng::Client::connect_with(&opts).await?;
```

## 基本 CRUD（tokio-dameng）

```rust
// DML：返回受影响行数（auto_commit=true 时服务器在语句末提交）
let n = c.execute("DELETE FROM T WHERE ID = 1").await?;

// 带参数执行（参数走 BIND_EXEC2，语句池自动复用）
let n = c.execute_with_params(
    "INSERT INTO T (ID, NAME) VALUES (?, ?)",
    &[&1i32, &"张三".to_string()],
).await?;

// 查询
let rs = c.query("SELECT ID, NAME FROM T ORDER BY ID").await?;
println!("columns: {:?}", rs.columns());
for row in rs.iter_rows() {                    // 借用迭代
    let id: i32 = row.get(0)?;
    let name: Option<String> = row.get(1)?;    // NULL -> None
}
// 或消费迭代：for row in rs { ... }

// 带参数查询
let rs = c.query_with_params("SELECT NAME FROM T WHERE ID > ?", &[&10i32]).await?;
```

## 流式查询（大结果集，不整包物化）

```rust
let mut stream = c.query_stream("SELECT * FROM BIG_TABLE").await?;
while let Some(row) = stream.next().await? {
    // 逐行处理；内部按批 FETCH，可配合 fetch_more 控制
}
```

`query_stream_with_params` 同样支持参数。流耗尽后语句自动归还语句池。

## 事务

```rust
let mut tx = c.transaction().await?;                     // 或 transaction_with_isolation(level)
tx.execute_with_params("UPDATE T SET A = ? WHERE ID = ?", &[&1i32, &7i32]).await?;
tx.commit().await?;                                      // 或 tx.rollback().await?;
```

`auto_commit=false` 时也可直接 `c.begin()` / `c.commit()` / `c.rollback()`。
隔离级别：`c.set_isolation(IsolationLevel::RepeatableRead).await?`（类型来自 `dameng_protocol::message::isolation::IsolationLevel`）。

## 批量执行

```rust
use dameng_protocol::message::bind::bind_param_from_value;
use dameng_types::DmValue;

let rows = vec![
    vec![bind_param_from_value(&DmValue::Int(1)), bind_param_from_value(&DmValue::Text("a".into()))],
    vec![bind_param_from_value(&DmValue::Int(2)), bind_param_from_value(&DmValue::Text("b".into()))],
];
let affected: Vec<i64> = c.execute_batch("INSERT INTO T VALUES (?, ?)", rows).await?;
```

一次往返携带多行值块；逐行受影响数从应答解析（不支持 off-row 值，如超长 LOB——请用单条执行）。

## 存储过程与多结果集

```rust
// 过程调用：返回全部结果集（含输出参数填充后的元数据）
let results: Vec<ResultSet> = c.call("CALL MY_PROC(?, ?)",
                                     &[&1i32, &"x".to_string()]).await?;
for rs in &results { /* 处理每个结果集 */ }

// 输出参数值（call 后有效）
let outs = c.output_values()?;   // Vec<Option<DmValue>>
```

语句报告 `more_results` 时（如多语句批），用 `next_result_set` 逐个推进：

```rust
let mut rs = c.query("SELECT 1; SELECT 2").await?;
while c.next_result_set(&mut rs).await? {
    // rs 已替换为下一个结果集；Ok(false) 表示没有更多
}
```

## LOB

LOB 单元格默认以定位符返回（`DmValue::LobLocator`），按定位符读取：

```rust
use dameng_types::DmValue;

let rs = c.query("SELECT CONTENT FROM DOCS WHERE ID = 1").await?;
let locator = match &rs.rows[0].values[0] {
    Some(DmValue::LobLocator(loc)) => loc.clone(),
    other => panic!("not a lob: {other:?}"),
};

let bytes = c.read_lob(&locator).await?;        // 整读（分块拉取）
let mut reader = c.lob_reader(&locator);        // LobReader（std::io::Read，流式）
let len = c.lob_length(&locator).await?;
```

写入 LOB 用流式参数（UPDATE 带绑定值，参数超长自动走 LOB 通道）：

```rust
c.execute_with_params("UPDATE DOCS SET CONTENT = ? WHERE ID = 1",
                      &[&"新内容".to_string()]).await?;
```

**就地写门禁**：`write_lob`/`truncate_lob`（LOBSETDATA/LOBTRUNCATE）默认返回错误——服务器 ACK 但实际不生效（LOB 被清空、行可能消失，已在 DM 8.1.2.128 实测）。确要实验需 `ConnectOptions::lob_inplace_write(true)`，见 feature-matrix 的已知问题节。`lobMode=2` 让查询直接内联 LOB 内容；`clob_to_bytes=true` 让 CLOB 按 `Vec<u8>` 返回。

## 连接池

```rust
use tokio_dameng::pool::{Pool, PoolConfig};
use std::time::Duration;

let opts = tokio_dameng::ConnectOptions::from_dsn(
    "dm://SYSDBA:SYSDBA001@127.0.0.1:5236/SYSDBA?auto_commit=true",
)?;
let pool = Pool::new(opts, PoolConfig {
    max_size: 10,
    max_lifetime: Some(Duration::from_secs(300)),   // 超龄连接不再分发
    wait_timeout: Duration::from_secs(30),          // 等待空闲连接超时
    validate_after: Some(Duration::from_secs(60)),  // 空闲超 60s 取出前先 ping
});

let mut conn = pool.get().await?;                    // PooledConnection，Drop 归还
let rs = conn.query("SELECT 1 FROM DUAL").await?;    // 透传 Client 的全套方法
let alive = conn.ping().await;                       // 探活
```

## sqlx 风格

```rust
use tokio_dameng::{sqlx::QueryAs, FromRow};

#[derive(FromRow)]        // dameng-macros 提供；也可手动 impl FromRow
struct User { id: i32, name: String }

let users: Vec<User> = QueryAs::new("SELECT ID, NAME FROM T WHERE ID > ?")
    .bind(0i32)
    .fetch_all(&mut c)
    .await?;

let user: Option<User> = QueryAs::new("SELECT ID, NAME FROM T WHERE ID = ?")
    .bind(7i32)
    .fetch_one(&mut c)   // fetch_one 返回 R（非 Option；空集报错）
    .await
    .ok();
```

`Query::new(...)` 亦可直接执行（`execute`/`fetch_all` 返回 `ResultSet`）；`QueryScalar::new` 用于单值。所有方法都接收 `&mut Client`。

## 同步驱动（dameng crate）

API 与异步版一一对应（去掉 `.await` / `#[tokio::main]`）：

```rust
let mut c = dameng::Client::connect_from_dsn("dm://SYSDBA:SYSDBA001@127.0.0.1:5236")?;
let n = c.execute_with_params("INSERT INTO T VALUES (?, ?)", &[&1i32, &"a".to_string()])?;
let rs = c.query_with_params("SELECT * FROM T WHERE ID > ?", &[&0i32])?;
for row in rs.iter_rows() {
    let id: i32 = row.get(0)?;
}
```

`dameng::Client` 同样支持事务、批量、LOB、EP 多机与连接选项 builder。

## 错误处理

```rust
use tokio_dameng::Error;

match result {
    Err(Error::ServerError(e))        => { /* e.code / e.message：服务器错误（如 -2106 对象不存在），
                                            驱动侧错误码为正值（6001、6038…） */ }
    Err(Error::ConnectionFailed(msg)) => { /* 连接建立失败 / 读超时销毁 */ }
    Err(Error::Protocol(e))           => { /* 协议层错误 */ }
    Err(e) => { /* 其它：Config / Io / Decode / Timeout */ }
    Ok(v) => {}
}
```

`read_timeout` 超时后连接被销毁，后续操作立即返回 `ConnectionFailed`（快速失败，不悬挂）。

## 行为要点（与官方驱动对齐）

- **语句池**：同 SQL 复用服务器语句句柄，单条 SELECT 仅 2 次往返（EXEC + FETCH），无参查询走直接执行路径；
- **auto_commit**：由 BIND_EXEC2 标志位实现，服务器在语句末提交（与 go-dm 一致，不发送额外 COMMIT 报文）；
- **登录加密**：`login_encrypt=true` 默认开启（DES 会话密钥），服务器不支持时自动回退明文；加密会话对单行小查询有明显吞吐开销（服务器逐帧加解密），基准与压测建议明文；
- **EP 故障转移**：多 host 按登录模式排序依次尝试，CRC-32 帧校验在登录应答协商后启用。
