# DM8（达梦）私有通信协议格式说明

本文档描述 DM8 数据库客户端/服务器之间的 TCP 私有协议格式，基于对本仓库驱动与
官方 go-dm 8.1.5.88 驱动的**真实流量逐字节抓包对比**（DM 8.1.2.128 服务器，明文
与 `loginEncrypt=1` 加密登录两种模式）整理，并已在 8.1.2.128 上实测验证。

验证方法：字节透明 TCP 中继记录双向原始字节；rust 与 go-dm 抓包逐字节 diff；
tshark + Wireshark Lua 插件（见附件）实装解析核对。

## 1. 总体结构

- 传输层：TCP（默认端口 5236）。
- 每条协议消息 = **64 字节帧头 + payload（body）**。
- 多字节整数一律**小端**（LE）；仅 DH 公钥为 64 字节大端（BE）。
- 一个 TCP 段内可包含多条连续帧；一帧也可能被 TCP 拆分（需按 `body_len` 重组）。

## 2. 帧头（64 字节）

| 偏移 | 长度 | 类型 | 字段 | 说明 |
|---:|---:|---|---|---|
| 0 | 4 | u32 LE | handle | 会话/语句句柄；登录前为 0，登录后取 LOGIN_RESPONSE 的 session_id |
| 4 | 1 | u8 | msg_type | 消息类型（见 §3） |
| 5 | 1 | u8 | reserved | 观察值为 0 |
| 6 | 4 | i32 LE | body_len | payload 长度（不含 64 字节帧头） |
| 10 | 4 | i32 LE | response_code | 0=成功；**负数=服务器错误**（如 -2501 用户名或密码错误、-6506 试图在只读事务中修改数据） |
| 14 | 4 | — | （未完整映射） | 观察为 0 |
| 18 | 1 | u8 | compress_flag | 0=不压缩；见 §8 |
| 19 | 1 | u8 | checksum | 帧头字节 [0..18] 的异或（XOR）校验 |
| 20 | 4 | — | header area | 随消息类型使用 |
| 24 | 8 | u64 LE | affected_rows | ACK / EXEC 响应：DML 影响行数 |
| 40 | 2 | i16 LE | db_timezone | LOGIN_RESPONSE：数据库时区（分钟） |
| 44 | 1 | u8 | crc_flag | 响应中观察为 0（CRC 关闭） |
| 46 | 1 | u8 | new_client_type | 响应中观察为 0x01 |

校验和算法（实测验证）：`checksum = XOR(header[0..18])`，即帧头前 19 个字节逐字节异或。

## 3. 消息类型（msg_type）

| 值 | 十六进制 | 名称 | 方向 | 备注 |
|---:|---|---|---|---|
| 0 | 0x00 | EXEC_RESPONSE / CLOSE | S→C | 连接关闭 |
| 1 | 0x01 | LOGIN | C→S | 登录 |
| 3 | 0x03 | STATEMENT_PREPARE / READY | 双向 | 分配语句句柄；payload 1 字节 readBaseColName；响应 payload @20 起为语句 id（u32 LE） |
| 4 | 0x04 | STATEMENT_FREE | C→S | 释放语句句柄；payload = 语句 id u32 LE |
| 5 | 0x05 | EXEC | C→S | SQL 执行（简单格式 / V2 格式，见 §4.3） |
| 7 | 0x07 | FETCH | C→S | 拉取结果集 |
| 8 | 0x08 | COMMIT | C→S | 提交 |
| 9 | 0x09 | ROLLBACK | C→S | 回滚 |
| 13 | 0x0d | BIND | C→S | 旧版参数绑定 |
| 20 | 0x14 | CLOSE | C→S | 断开 |
| 27 | 0x1b | STATEMENT_SET_CURSOR | C→S | 游标定位 |
| 29 | 0x1d | LOB_GETLEN | C→S | 取 LOB 长度（17 字节旧格式 / 31 字节扩展格式：lobFlag+id+group+file+page+tab+col+rowid；应答为长度 i64，或仅 4 字节） |
| 30 | 0x1e | LOB_SETDATA | C→S | 就地写 LOB 分块（首块 0x01 / 尾块 0x02）。长 LOB 变体（JDBC）：lobFlag+flags+id(8)+group(2)+file(2)+page(4)+curFile(2)+curPage(4)+totalOffset(8)+tab(4)+col(2)+rowId(8)+position(8，**1-based**)+length(4)+data，无扩展尾；应答 34 字节。短变体（go-dm）：totalOffset/position 为 i32 + 扩展尾 |
| 31 | 0x1f | LOB_TRUNCATE | C→S | 截断 LOB 到指定长度。长变体 newLen i64、无扩展尾；短变体 i32 + 扩展尾；应答 16 字节（newLen i64 + 新 id i64） |
| 32 | 0x20 | LOB_READ | C→S | 分块读 LOB（BLOB 32000 字节 / CLOB 16000 字符） |
| 14 | 0x0e | PUT_DATA | C→S | 行外参数数据流（参数下标在帧头 @20；body = 长度 + -1 + 数据，每块 ≤16000 字节） |
| 90 | 0x5a | BIND_EXEC2（参数声明） | C→S | 流式参数前声明参数描述符（无值，帧头 @20 = 参数个数） |
| 44 | 0x2c | FETCH_RESULT_SET | S→C | 结果集数据 |
| 52 | 0x34 | SET_ISOLATION | C→S | 事务隔离级别 |
| 90 | 0x5a | BIND_EXEC2 | C→S | 预处理后带参执行 |
| 91 | 0x5b | OPTIMIZED_PREPARE_EXEC (OPE) | C→S | 优化执行；DML 时响应为空 ACK，影响行数在帧头 @24 |
| 163 | 0xa3 | LOGIN_RESPONSE | S→C | 登录应答（见 §4.4） |
| 187 | 0xbb | ACK | S→C | 通用应答 |
| 200 | 0xc8 | STARTUP | C→S | 版本协商（见 §4.1） |
| 228 | 0xe4 | STARTUP_RESPONSE | S→C | 版本协商应答（见 §4.2） |

## 4. 消息 payload 布局

### 4.1 STARTUP（0xc8，实测 body=81）

| 偏移 | 长度 | 字段 | 实测值 |
|---:|---:|---|---|
| 0 | 4 | u32 LE ver_len | 8 |
| 4 | ver_len | 客户端驱动版本（ASCII） | `8.1.5.88` |
| 12 | 1 | reserved | 0 |
| 13 | 4 | u32 LE key_len | 64 |
| 17 | 64 | 客户端 DH 公钥 Y = g^x mod p（大端） | 明文登录也携带 |

说明：无论是否加密登录，客户端 STARTUP 都携带 64 字节 DH 公钥；是否加密凭据由
LOGIN 阶段决定（见 §5）。

### 4.2 STARTUP_RESPONSE（0xe4，实测 body=105）

| 偏移 | 长度 | 字段 | 实测值 |
|---:|---:|---|---|
| 0 | 16 | 全零 | |
| 16 | 4 | u32 LE ver_len | 9 |
| 20 | 9 | 服务器版本（ASCII） | `8.1.2.128` |
| 29 | 4 | sentinel | FF FF FF FF |
| 33 | 4 | u32 LE key_len | 64 |
| 37 | 64 | 服务器 DH 公钥（大端） | |
| 101 | 4 | sentinel | FF FF FF FF |

### 4.3 EXEC（0x05）

**简单格式**（直接执行，无参数）：payload = SQL 文本（ASCII/本地编码）+ NUL 结尾。

**V2 格式**（预处理/带参执行）：

| 偏移 | 长度 | 字段 |
|---:|---:|---|
| 0 | 1 | auto_commit (0/1) |
| 1 | 1 | is_prepare (0=prepare, 1=exec) |
| 2 | 1 | reserved |
| 3 | 1 | exec_flag |
| 4 | 1 | reserved |
| 5 | 2 | exec_type (u16 LE) |
| 7 | 8 | max_rows (i64 LE) |
| 15 | 1 | bdta_flag |
| 16 | 4 | timeout (i32 LE) |
| 20 | 2 | bind_options (u16 LE) |
| 22 | 2 | sql_len (u16 LE，UTF-16 字符数) |
| 24 | 2×sql_len | SQL 文本（UTF-16LE） |

### 4.4 LOGIN（0x01）与 LOGIN_RESPONSE（0xa3）

LOGIN payload 为 5 个「u32 LE 长度 + 内容」字段依次排列（实测 body=44，
SYSDBA/SYSDBA001/darwin）：

1. username
2. password
3. client_name（应用名，常为空）
4. system_name（操作系统名，如 `darwin`/`linux`）
5. host_name（主机名，常为空）

凭据内容按登录模式不同（见 §5）：
- 明文模式（`loginEncrypt=0`）：固定密钥 DES 混淆（非明文 ASCII，抓包显示为乱码字节）。
- 加密模式（`loginEncrypt=1`）：username、password 分别用会话密钥 DES-CFB 加密，
  密文长度 = 明文长度（流密码，无填充）。

LOGIN_RESPONSE payload（实测 body=136 明文 / 152 加密，长度差 = 客户端地址串长度差）：

| 偏移 | 字段 | 说明 |
|---:|---|---|
| 0 | 16 字节全零 | |
| 2 | u32 LE session_id | 会话句柄，后续消息的帧头 handle |
| 0x0A | u8 encoding | 字符集：0=GB18030, 1=UTF-8, 2=EUC-KR |
| 0x0E | u8 server_status | |
| 16 | len+str server_name | 实测 `DMSERVER` |
| 28 | len+str username 回显 | **明文登录回显用户名；加密登录为 0 长度（不回显）**——据此判断登录成败会误判，应以帧头 response_code 为准 |
| .. | len+str client_ip | 实测 `::1` / `::ffff:192.168.97.1` |
| .. | len+str login_time | `yyyy-MM-dd HH:mm:ss` |
| .. | 12 字节零 + u32 LE=32 + 32 字节会话 blob | 同一实例的多连接中观察值恒定 |
| .. | len+str db_name | `DAMENG` |
| 尾部 | 数字节 | 观察为 `60 13 01 xx 45 7f` + 零 |

ACK（0xbb）：payload 很短（实测 28/60 字节），主要信息在帧头（affected_rows @24）。

## 5. 登录流程与加密（loginEncrypt=1）

```
C -> S  STARTUP(0xc8)          驱动版本 + 64B 客户端 DH 公钥
C <- S  STARTUP_RESPONSE(0xe4) 服务器版本 + 64B 服务器 DH 公钥
C -> S  LOGIN(0x01)           凭据（按模式混淆/加密）
C <- S  LOGIN_RESPONSE(0xa3)  会话信息（session_id、字符集、时区）
```

加密模式（与官方 go-dm security/zzd.go、zze.go、a.go 一致，实测 8.1.2.128
`ENABLE_ENCRYPT=0` 下同样可用——登录握手与 SSL 隧道配置相互独立）：

- DH 参数（512 位）：
  - `g = 5`
  - `p = C009D877BAF5FAF416B7F778E6115DCB90D65217DCC2F08A9DFCB5A192C593EB`
    `AB02929266B8DBFC2021039FDBD4B7FDE2B996E00008F57AE6EFB4ED3F17B6D3`
  - 客户端取随机 `x ∈ [1, p)`，公钥 `Y = g^x mod p`，64 字节大端传输
- 会话密钥：`sessionKey = serverY^x mod p`（取最小大端字节形式）
- 凭据加密：**DES-CFB**，密钥 = `sessionKey 前 8 字节`，固定 IV =
  `{0x20,0x21,0x23,0x24,0x25,0x26,0x27,0x28}`（注意：无 0x22），每个字符串
  重置 IV，无填充
- 明文模式：凭据用固定密钥（由 challenge 派生）DES 混淆，抓包中为乱码字节而非
  明文 ASCII

## 6. 错误处理

- 帧级：`response_code < 0` 即服务器错误；**登录成败的唯一可靠判据**（加密登录的
  LOGIN_RESPONSE 不回显用户名，勿以回显判断）。
- 错误消息体：payload 偏移 12 起 u32 LE 长度 + 服务器字符集编码的错误文本
  （如 `-2501: 用户名或密码错误`、`-6506: 试图在只读事务中修改数据`）。

## 7. 字符集

LOGIN_RESPONSE payload @0x0A：`0=GB18030`、`1=UTF-8`、`2=EUC-KR`。
错误文本与变长字符串按该编码解码（V2 EXEC 的 SQL 为 UTF-16LE）。

## 8. 压缩

帧头 @18 = 压缩标志。压缩体格式：`[u32 LE 未压缩长度][压缩数据]`。
`compressID 0 = zlib`；`compressID 1 = snappy`。智能压缩阈值实测常量 8192 字节。

## 9. 服务器加密算法清单（V$CIPHERS 实测）

CYT_ID 编码 = 算法基数 + 模式位（ECB=1、CBC=2、CFB=4、OFB=8）：

| CYT_ID | 名称 | | CYT_ID | 名称 |
|---:|---|---|---:|---|
| 129 | DES_ECB | | 2049 | AES256_ECB |
| 130 | DES_CBC | | 2050 | AES256_CBC |
| 132 | DES_CFB | | 2052 | AES256_CFB |
| 136 | DES_OFB | | 2056 | AES256_OFB |
| 257-264 | DESEDE_{ECB,CBC,CFB,OFB} | | 4096 | RC4 |
| 513-520 | AES128_{ECB,CBC,CFB,OFB} | | 4352 | MD5 |
| 1025-1032 | AES192_{ECB,CBC,CFB,OFB} | | 4608/2176/2304/2432/2560 | SHA1/224/256/384/512 |

登录凭据加密（loginEncrypt=1）实测使用 **DES_CFB（CYT_ID 132）**，密钥为 DH
会话密钥前 8 字节——并非默认配置项 AES256_CFB。

## 10. 附件：Wireshark/tshark 解析插件

文件：[`dameng_wireshark.lua`](dameng_wireshark.lua)

原始脚本来源：CSDN 博主「高晓伟_Steven」
（https://blog.csdn.net/superbfly/article/details/125517677 ，CC 4.0 BY-SA），
本仓库在其基础上改进。改进点：

- 完整 64 字节帧头字段（handle、body_len i32、response_code、压缩标志、校验和、
  affected_rows），负 response_code 标注 ERROR
- 一包多帧循环解析 + TCP 分段重组（desegment）
- LOGIN_RESPONSE 字段链修正（server_name → username 回显槽 → client_ip →
  login_time → 会话 blob → db_name）
- STARTUP 双向 DH 公钥展示（调试加密登录）
- 边界保护（长度越界不再产生错误输出）

使用：拷贝到 Wireshark 插件目录（帮助→关于→文件夹），或
`tshark -X lua_script:dameng_wireshark.lua -r capture.pcap`。
已在真实 8.1.2.128 流量上核对全部字段。

已知限制：加密登录的 username/password 显示为密文（协议层无法解密）；V2 格式
EXEC（UTF-16 SQL）显示为乱码，需按 §4.3 布局解读。
