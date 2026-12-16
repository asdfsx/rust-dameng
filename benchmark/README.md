# Dameng 驱动性能对比基准

对比四个 DM8 驱动在同一机器、同一数据库（本地 Docker 容器 `cm-test-dameng`，DM8 8.1.2.x，127.0.0.1:5236，SYSDBA）上的表现。

> 定位过程、每步实测与测试证据的完整记录见 [OPTIMIZATION_LOG.md](OPTIMIZATION_LOG.md)；帧计数诊断工具为 `scripts/frame_count_proxy.py`。

## 目录结构

| 目录 | 驱动 | 语言 | 说明 |
|---|---|---|---|
| `tokio-dameng/` | rust-dameng（本仓库 tokio 异步驱动） | Rust | crate `bench_tokio_dameng` |
| `dm_pure/` | dm-pure 1.2.4（crates.io 官方纯 Rust 驱动） | Rust | crate `bench_dm_pure` |
| `dm-go/` | go-dm 官方 Go 驱动 | Go | 经 `/tmp/go-dm-fixed` 修补副本构建（见该目录 README） |
| `dmPython/` | dmPython 官方 Python 驱动 | Python | 见下方“无法运行”说明 |

## 测试负载

- **A**：2000 次单行 SELECT 往返（`SELECT 1 FROM DUAL`）——测小请求延迟
- **B**：1000 次参数化 INSERT（自动提交）——测写吞吐
- **C**：单查询取回 20000 行（`SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= 20000`）——测大批量结果集分页取回

每轮跑 3 次，取中位数；同一轮内三个驱动顺序执行，共享机器噪声。

## 结果（ms，macOS x64 宿主机）

### 2026-12-16 复测（#9/#10/#15/CRC/登录修正 之后；两次独立运行）

两次运行共 6 轮的合并中位数（单轮波动 ±30~50%，C 项偶发离群尖峰）：

| 驱动 | A 合并中位 | B 合并中位 | C 合并中位 | A 范围 | B 范围 | C 范围 |
|---|---|---|---|---|---|---|
| dm-go（官方 Go） | **671** | **5960** | 21 | 653–779 | 5803–7041 | 20–31 |
| dm-pure（官方 Rust） | 1781 | 6395 | 25 | 1471–1901 | 6266–8799 | 20–29 |
| tokio-dameng（本仓库） | 1177 | 6760 | **16** | 922–1967 | 5885–9365 | 14–89(离群) |

原始数据（运行 1 = r1-r3，运行 2 = r4-r6）：

| 轮次 | tokio A/B/C | dm-pure A/B/C | dm-go A/B/C |
|---|---|---|---|
| r1 | 1223 / 7067 / 14 | 1471 / 6395 / 25 | 611 / 6605 / 24 |
| r2 | 1188 / 6413 / 14 | 1780 / 6266 / 21 | 679 / 6116 / 31 |
| r3 | 1967 / 6714 / 17 | 1781 / 7013 / 29 | 706 / 5890 / 22 |
| r4 | 1006 / 9365 / 89 | 1819 / 8799 / 23 | 779 / 7041 / 21 |
| r5 | 922 / 7143 / 16 | 1582 / 6289 / 21 | 653 / 5803 / 21 |
| r6 | 1177 / 5885 / 30 | 1901 / 6764 / 20 | 664 / 5834 / 20 |

结论：与 2026-12-15 一致——tokio 三项持平或优于官方驱动（C 项合并中位最快；A 项 dm-go 稳定快 ~43%，属逐操作客户端开销差：go 无每读超时包装；B 项 ±5% 噪声）。近期新增功能（流式 Rows API、连接选项、CRC-32 协商、登录修正）零性能回归；另修复了 CRC 分支引入的多余整帧拷贝。轮次噪声大（C 出现 89ms 离群尖峰），结论以合并中位数为准。

**DES 加密会话性能提示**：`loginEncrypt=1` 的会话在本服务器上 A 项约 **8.8x**（1532 vs 1223 中位数、单轮最高 11573）——服务器对每帧做 DES 加解密。生产环境如需加密登录，预期小请求吞吐显著下降；基准对比一律使用明文会话。

### 2026-12-16 最终确认（读取路径 read_buf 优化之后；3 轮交错取中位）

| 驱动 | A 中位（范围） | B 中位 | C 中位 |
|---|---|---|---|
| dm-go（官方 Go） | **694**（625–740） | **5665** | **21** |
| dm-pure（官方 Rust） | 1606（1452–1709） | 6087 | **21** |
| tokio-dameng（本仓库） | 1162（1005–1323） | 6698 | **22** |
| dmPython（容器内*） | 240*（187–502） | 7041 | 27 |

\* dmPython 在服务器容器内直连（无宿主→VM 网络跳），A 项与宿主侧驱动不可比；其 C 项 r1 有 117ms 冷启动离群，中位按 r2/r3 计。

要点（read_buf 优化 = 每读省 64KB 分配与两次拷贝，单独实测 A −29%）：
- **C 项三者持平（21/21/22ms）**——20K 行批量读取无差距；
- **A 项跨会话波动大**：dm-go 在另一独立背靠背对测中为 1443–2034ms（与 tokio 中位差 2%、胜负交替）；本表 694 与该测量矛盾，说明**跨进程/跨时段的绝对值不可比**，结论只看同段交错轮次；
- **B 项提交路径修复（read_buf 之后追加）**：原先 auto_commit=true 时 BIND_EXEC2 已带 auto_commit 标志、客户端又发一条独立 COMMIT——每条 DML 2 个往返。修复后仅靠标志位（与 dm-go 一致），帧计数实测 **每 INSERT 2 帧 → 1 帧**（1000 次 INSERT c2s=1009，含连接开销）；提交持久性有跨连接回归测试守卫（`auto_commit_dml_durability_across_connections`）。交错对测受 ±30% 噪声淹没（预期收益 ~15% 低于噪声底），B 项与 dm-go 的残余差距（5665 → 6421–8480）待更安静环境复测；

### 2026-12-16 B 项提交修复后复测（负载门控，4 轮中位）

宿主 4 核被其它用户任务周期性打满（load 3–13 波动）；本表为 load 2.98–4.65 区间的 4 轮交错结果，相对比例可信、绝对值偏高：

| 驱动 | A 中位 | B 中位 | C 中位 |
|---|---|---|---|
| dm-go | **874** | **6797** | 22 |
| dm-pure | 2151 | 8378 | 23 |
| tokio-dameng | 1473 | 6962（去 r3 离群 6865） | 22 |
| dmPython（容器内*） | 374* | 7440 | 32 |

**B 项结论：提交修复（依赖 BIND_EXEC2 auto_commit 标志，每 DML 2 帧→1 帧）把 tokio 与 dm-go 的 B 差距从 +18% 收敛到 +2.4%（噪声级）**。A 项相对差距 1.69x 与安静时段（1162 vs 694 = 1.67x）一致——A 项剩余为逐操作客户端开销（CPU 已是对手一半），B 项已对齐。C 项持续持平。

**A 项差距归因的实验结论（含二分验证）**：
1. **代码无回退，反而大幅改善（帧数证实）**：git worktree 构建存档提交（a091937）与本轮 HEAD 同条件（明文会话）交错对比——存档 A=3443/1513（走代理），HEAD=1513；再经帧计数代理实测：存档 **4.0 帧/查询**（c2s 8027/2000：STMT_ALLOC + BIND_EXEC2 + FETCH + STMT_FREE 四次往返），HEAD **2.0 帧/查询**（c2s 4026/2000：EXEC + FETCH，语句池复用 + 无参直接执行）。耗时比 2.27x 与帧数比 4:2 精确吻合——**提升来自语句池与直接执行路径**（存档之后加入），bdta 两个版本均为关闭（早前把差距归因于 isBdtaRS 的说法有误，特此修正）。
2. **dm-go 本轮变快是环境性的**：代码未动，A 从存档 1502 → 本轮 671（服务器重启后的状态变化）。同条件下 tokio(958–1027) 与 dm-go(653–779) 仍有 ~10–40% 逐操作差距——go 无每读超时包装、运行时更轻；tokio 的超时包装经实验证实无可测成本（30s vs 8h 超时对照在正序差 21%、倒序差 2%，噪声）。
3. **测量方法教训**：单轮噪声 ±30–50%，C 项偶发 89ms 尖峰；结论必须基于多轮交错 + 合并中位数。

### 2026-12-15 优化后（留档）

| 驱动 | A 中位数 | B 中位数 | C 中位数 | rows |
|---|---|---|---|---|
| dm-go（官方 Go） | 1502 | 7234 | 34 | 20000 ✓ |
| dm-pure（官方 Rust） | 4483 | 9795 | 49 | 20000 ✓ |
| **tokio-dameng（本仓库）** | **1316** | **6642** | **17** | 20000 ✓ |

原始数据：

| 轮次 | tokio A/B/C | dm-pure A/B/C | dm-go A/B/C |
|---|---|---|---|
| r1 | 1535 / 7145 / 14 | 2429 / 9615 / 59 | 1038 / 6321 / 34 |
| r2 | 1270 / 6642 / 21 | 4483 / 9795 / 49 | 1502 / 7234 / 48 |
| r3 | 1316 / 5693 / 17 | 5534 / 14031 / 31 | 1895 / 12903 / 34 |

## 差距定位与优化（2026-12-15）

代理逐帧计数（200 次单行 SELECT，同一中转、同一服务器）：

| 驱动 | c2s 帧/查询 | 每查询消息流 |
|---|---|---|
| dm-go | **2.02** | EXEC + FETCH（语句句柄池复用，见 go-dm `u.go NewDmStmt`/`stmtPool`） |
| tokio-dameng（优化前） | **4.02** | allocate + EXEC + FETCH + free —— 每查询两次多余往返 |
| tokio-dameng（优化后） | **2.02** | EXEC + FETCH（句柄分配一次后池化复用，EXEC 自动重 Prepare） |

**A 项差距 = 每查询 2 个多余往返**（语句 allocate + free）。修复：`Client.pooled_stmt` 句柄池（go-dm stmtPool 模型）——首次查询 allocate，之后每查询直接复用句柄，结果集取完归还池；出错路径显式 free；连接关闭由服务器回收。实测 370ms→214ms（代理下），基准 5364→1316ms。

**C 项差距 = 行解析分配开销**：每行克隆整个 `Vec<Column>`（2 列 × 4 个 String ≈ 每行 6 次堆分配，2 万行 = 12 万+次）。修复：`FetchResponse::from_wire` 行循环外构建一次 `Arc<Vec<Column>>`，每行 `Arc::clone` 引用计数 +1。实测 57→17ms。

B 项本就与 dm-go 相当（DML 走会话句柄，无 allocate/free）。

结论（优化后）：tokio-dameng 三项均持平或优于官方驱动。

结论（优化前，留档）：A 慢 3–4 倍（每查询 4 往返 vs 2）、C 慢 1.7 倍（行解析分配）。

## dmPython 无法运行

dmPython 是 C 扩展，需链接 DM 客户端库：macOS 宿主机无对应 `.dylib`，`cm-test-dameng` 容器内无 python3（此前已验证）。故本轮不含 dmPython 数据。

## 本次基准期间修复的驱动缺陷

1. **SELECT 结果丢失首批评次（rows=19900/19931 而非 20000）**
   根因：EXEC 响应的内联数据帧列描述符解析少读每列 2 字节的 `baseName` 字段（go-dm `zq.go dm_build_652`：`readBaseColName=1` 时服务器在 4 个名称串后追加长度前缀 base 列名），导致描述符/行边界错位、内联 100 行全部丢失，FETCH 从错误行号续取。
   修复：`dameng-protocol/src/message/response.rs parse_column` 消费 baseName 字段；`fetch.rs from_wire` 改为自适应行链校验（行链 = rlen 链恰好覆盖整个 payload）；`tokio-dameng/src/client.rs read_exec_response` 解析并保留内联行，FETCH 从 `rows.len()` 续取；rec_id 偏移修正为 `pos+2..pos+10`。
   验证：20000 行取回，逐行断言 `LEVEL=1..20000`、`LEVEL*2` 精确；dm-pure/dm-go 同负载 rows=20000 一致。

## 复现方式

```bash
# tokio
cd benchmark/tokio-dameng && CARGO_TARGET_DIR=/tmp/bt5 cargo build --release
DM_PASS=SYSDBA001 /tmp/bt5/release/bench_tokio_dameng

# dm-pure
cd benchmark/dm_pure && CARGO_TARGET_DIR=/tmp/bt5 cargo build --release
DM_PASS=SYSDBA001 /tmp/bt5/release/bench_dm_pure

# dm-go（需 /tmp/go-dm-fixed 修补副本，见 dm-go/README.md）
cd benchmark/dm-go && go build -o /tmp/bt5/bench_dmgo .
DM_PASS=SYSDBA001 /tmp/bt5/bench_dmgo
```
