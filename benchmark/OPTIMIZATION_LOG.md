# 驱动修复与性能优化过程记录

记录 2026-12-14 ~ 12-15 两轮工作的完整定位过程、每步实测数据与测试证据。结果汇总见 [README.md](README.md)。

## 第一轮：SELECT 丢行 bug（rows=19900/19931 ≠ 20000）

### 现象

`SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= 20000` 取回 19900 或 19931 行，且多次运行结果不稳定（19900/19901/19931 随机波动），始终缺 ~69~100 行。

### 定位手段

1. **tcpdump 抓包**（`-i lo0 port 5236`）分别捕获 dm-pure（`/tmp/cap_d22_s2c.bin`，1.5MB）与本驱动（`/tmp/cap_s21_c2s.bin`）的完整会话。抓包文件体积大，不入库；用 64B 帧头（`body_len @6..10`）顺序切割即可复现。
2. **Python 逐帧解剖内联数据帧**（EXEC 响应里随首批行一起到达的帧，body=2694B）：
   - 服务器帧头保留区 `@22..24` = col_count = 2（真实列数）；
   - 列描述符实测 **46B（"LEVEL"）与 48B（"LEVEL*2"）**，行数据从 **offset 94** 开始；
   - 行结构实测 26B：`rlen(2) + rec_id(8) + offsets(2×n) + 值(len 2 + data)`，尾行 `LEVEL=100`、`LEVEL*2=200` 与 `CONNECT BY` 语义吻合。
3. **与 go-dm 源码对照**（`zq.go dm_build_652`）：`readBaseColName=1` 时（本驱动 `StatementAllocate` 固定发送 1），服务器在 4 个名称串之后追加一个**长度前缀 base 列名**字段——即每描述符末尾多 2 字节（len=0）。而 `parse_column` 漏读这 2 字节 → 第 2 个描述符起点偏移 → 整帧行边界错位 → 内联首批 100 行全部解析失败。

### 中间失败状态（调试插桩观察）

| 状态 | 表现 | 原因 |
|---|---|---|
| 内联帧整体丢弃 + FETCH(0) 续取 | 19900 行 | 服务器游标已消耗首批，FETCH(0) 被忽略从游标续取，首 100 行丢失 |
| 按帧头 col_field 跳描述符 | col_field=1 少跳一个，31 行乱码 | 帧头字段对 EXEC 内联帧不可靠 |
| 自适应行链首版 | `cols=1 rows=1` | `row_chain_valid` 在描述符字节区误判成行链（描述符 colType=26 恰好等于行 rlen 值域） |
| `parse_column` 消费 baseName + 全链校验 | 内联 100 行正确解析（FETCHDBG `start=100`） | ✓ 最终方案 |

### 修复内容（提交 `1c26219`、`a091937`）

- `response.rs parse_column`：4 个名称串后消费长度前缀 baseName（go-dm `dm_build_652` 对齐）；
- `fetch.rs from_wire`：自适应行链检测——payload 开头即有效 rlen 行链则直接走行，否则逐个解析描述符直到行链**恰好覆盖整个 payload**（全链校验防误判）；
- 行内 `rec_id` 偏移修正为 `pos+2..pos+10`（go-dm `dm_build_662` 对齐）；
- `tokio client.rs read_exec_response`：解析并保留 EXEC 内联数据帧（列+首批行），FETCH 从 `rs.rows.len()` 续取。

### 测试证据

- 逐行断言脚本（临时 example，验证后已删）：3×20000 行，`LEVEL=1..20000`、`LEVEL*2` 精确；参数化路径 5000 行断言；
- 三驱动同负载 rows=20000 一致（tokio ×3 / dm-pure ×3 / dm-go ×3）；
- `cargo test -p dameng-protocol`：**129 通过**（含按真实抓包布局重构的 4 个 wire_conformance fixture 与修正 rlen=18 的 fetch 单测）；
- sync `dameng` crate CRUD + 事务回归通过。

## 第二轮：A/C 性能差距定位与优化

### 定位手段：代理逐帧计数

自建转发代理（已入库 `scripts/frame_count_proxy.py`，用法 `python3 scripts/frame_count_proxy.py <listen_port> <log_file>`）：原样转发 5236↔客户端并按 64B 帧头统计每个方向的完整 DM 帧数。两个驱动跑同一探针（200 次单行 SELECT，各一个独立连接，登录帧固定 4 帧）：

| 驱动 | c2s 帧 | ÷200 | 帧/查询 |
|---|---|---|---|
| dm-go | 404 | 200 查询 | **2.02** |
| tokio-dameng（优化前） | 804 | 200 查询 | **4.02** |

同一代理下耗时：go 198~248ms，tokio 370ms——排除了网络/代理差异，差距全部来自协议往返数。

### 根因（与 go-dm `u.go NewDmStmt` 对照）

- **A 项**：tokio 每条 SELECT 走 `allocate → EXEC → FETCH → free` 四步（2 个纯开销往返）；go-dm `stmtPool` 句柄只分配一次，每查询复用、Close 归还池、无 free 帧 → `EXEC + FETCH` 两步。
- **C 项**（代码审查发现）：`from_wire` 行循环内每行克隆整个 `Vec<Column>`（2 列 × 4 个 String ≈ 每行 6 次堆分配，2 万行 = 12 万+ 次）；go-dm 直接在接收缓冲上按偏移切片。

### 修复内容（提交 `9db72cf`）

1. `tokio client.rs`：`Client.pooled_stmt` 句柄池——首次查询 allocate，之后复用（EXEC 对已有句柄自动重 Prepare），结果集取完归还池；EXEC/FETCH 出错路径显式 free 防泄漏；连接关闭由服务器回收语句。
2. `fetch.rs`：行循环外构建一次 `Arc<Vec<Column>>`，每行 `Arc::clone`（确认全仓库无 `Arc::get_mut` 使用后实施）。

### 每步实测

| 阶段 | A200（代理下） | 帧数 |
|---|---|---|
| 优化前 tokio | 370ms | 804 |
| 优化后 tokio | 214ms | **405**（2.02/查询） |
| 参照 dm-go | 198~248ms | 404 |

### 优化后基准（×3 轮，rows=20000 全部一致）

| 轮次 | tokio A/B/C (ms) |
|---|---|
| r1 | 1535 / 7145 / 14 |
| r2 | 1270 / 6642 / 21 |
| r3 | 1316 / 5693 / 17 |

中位数：A 5364→**1316**，B 7365→**6642**，C 57→**17**（dm-go 1502/7234/34，dm-pure 4483/9795/49）。

### 测试证据

- 3×20000 行逐行值精确断言（池化句柄跨查询复用下运行）；
- 小结果（1 行）→ 大结果（5000 行）在同一池化句柄上交替查询——覆盖 go-dm 模型的边界情况（服务器对全内联结果可能自动释放语句）；
- `cargo test --workspace`：dameng 31 ✓ / tokio 12 ✓ / dameng-protocol 129 ✓；dameng-types 4 个失败为 HEAD 上预存在问题（该文件本轮未改动）；
- sync `dameng` CRUD 回归通过。

## 复现清单

```bash
# 帧计数
python3 scripts/frame_count_proxy.py 5238 /tmp/count.log
# 探针连 127.0.0.1:5238 跑 200 次 SELECT 1 FROM DUAL，读 /tmp/count.log

# 抓包（需 root；文件大，不入库）
sudo tcpdump -i lo0 -p port 5236 -w /tmp/cap.pcap
# 解析：按 64B 帧头 body_len @6..10 (i32 LE) 顺序切割
```

基准构建与运行命令见 [README.md](README.md)。
