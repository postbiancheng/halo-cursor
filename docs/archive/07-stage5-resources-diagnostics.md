# 阶段五：资源上限与请求级诊断

## 一、为什么做

需求 7.2 / 十二要求“解压炸弹防护 + 128 MiB 资源上限”，需求十三要求“请求级诊断日志”。

0.1.13 的实际情况：

| 项 | 0.1.13 | 问题 |
| --- | --- | --- |
| 帧上限 | `MAX_FRAME_BYTES = 4 MiB`、`MAX_BATCH_BYTES = 8 MiB` | 相对 128 MiB / 8 并发偏松，三重占用（原帧 + 解压副本 + 解码批次）可达 16 MiB 以上 |
| 诊断 | 只在错误路径拼接字符串 | 正常请求零痕迹，用户报“慢/卡”时无法回溯 |

## 二、内存上限（P2-15）

`src/proto.rs` 顶部现在是一组有依据的常量：

```rust
pub const MEMORY_BUDGET_MIB: usize = 128;
pub const MAX_CONCURRENCY: usize = 8;
pub const PER_INSTANCE_BYTES: usize = MEMORY_BUDGET_MIB / MAX_CONCURRENCY * 1024 * 1024; // 16 MiB
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_BATCH_FRAMES: usize = 16_384;

const _: () = assert!(MAX_FRAME_BYTES * 2 + MAX_BATCH_BYTES <= PER_INSTANCE_BYTES);
```

依据：`wasm.json` 声明 `memory_mib: 128`、`concurrency: 8`。单实例份额 16 MiB；一次解帧的峰值占用是“缓冲里的原帧 + gzip 解压副本 + 本批解码结果”，2 + 2 + 4 = 8 MiB，留出一半余量给转录文本与工具负载。

**这是编译期断言，不是注释**：改大任何一个上限而不改预算，`cargo build` 直接失败。

`MAX_BATCH_FRAMES` 把原来的裸数字 `16_384` 提为具名常量，语义是“单次 `push` 最多吐出多少帧”，与字节上限并列。

## 三、请求级诊断（P2-23）

### 能力限制

SDK 没有日志类 host 方法（`docs/01-baseline-audit.md` 的 C-02）。因此**不能**声称实现了“日志”。

### 实际做法

新增 `src/diagnostics.rs`：把每次请求的**计数与结果**写入宿主 session 存储里的一个有界环形缓冲（容量 20，TTL 24 小时），通过 `admin.action: diagnostics.recent` 读回。

记录字段（`diagnostics::Record`）：

| 字段 | 含义 |
| --- | --- |
| `requestId` | 本次 RunSSE 的请求 id |
| `model` | 调用方请求的模型名 |
| `attempts` / `continues` | 开了几次上游 attempt / 生成级续接了几次 |
| `receivedBytes` / `heartbeats` | 下行字节数 / 成功上行心跳次数 |
| `elapsedMs` | 整代耗时 |
| `outcome` | `finished` / `rejected` / `partial` |
| `code` | 失败时的错误码（成功为空） |
| `headSent` | 是否有字节已送达调用方 |

**不记录**：凭证、提示词、工具参数、回复正文。集成测试 `a completed request leaves one diagnostic record without credentials or prompts` 断言 ring 的 JSON 里不含 `test-token` 与 `fixture`。

### 三条设计约束

1. **写诊断不能失败请求**。`diagnostics::record` 里的 `let _ = sdk::session_put(...)` 是唯一被允许吞错的地方，注释写明理由（需求十三：诊断不得影响被诊断的请求）。
2. **有界**。容量 20、TTL 24 h，避免在 128 MiB 实例里变成内存泄漏。
3. **如实反映阶段**。`outcome_for(head_sent)` 用“有没有字节送达”区分 `rejected` 与 `partial`，不靠 attempt 计数猜。

## 四、行为变化

| 场景 | 0.1.13 | 现在 |
| --- | --- | --- |
| 单帧 3 MiB | 接受 | 拒绝（`Cursor Connect 帧超出大小限制`） |
| 单批解码 6 MiB | 接受 | 拒绝（`Cursor Connect 帧批次超出大小限制`） |
| 正常请求结束后 | 无痕迹 | session 里多一条记录 |
| `admin.action: diagnostics.recent` | `unsupported` | 返回最近 20 条 |
| 宿主拒绝 session 写入 | — | 请求照常成功，只是没有记录 |

## 五、新增测试

| 层 | 用例 |
| --- | --- |
| 单测 `proto::tests` | 帧长越界、批次越界、wire 标志无效、半帧保留、结束帧零长、字段号越界、变长整数截断、非 UTF-8 替换（8 个） |
| 单测 `diagnostics::tests` | 记录 JSON 往返、缺 outcome 的记录被丢弃、outcome 标签取决于是否已发字节（3 个） |
| 集成 | 完成请求留下一条不含凭证的记录、被拒请求记为 `rejected`、ring 有界（3 个） |

合计：单测 **59 passed**，集成 **42 passed**。

## 六、仍未处理

- `recovery_budget_ms`（总体恢复预算）仍未启用，当前只有续接次数上限。
- 诊断 ring 只在请求结束时写一次，长流中途崩溃（进程被杀）不会留下记录。
- 需求十三的“结构化日志”只能做到这个程度，除非宿主新增日志接口（已记入 C-02）。