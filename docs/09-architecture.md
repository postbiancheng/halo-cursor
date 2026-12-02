# Halo Cursor 架构说明

面向维护者。描述 0.2.0 之后的模块边界、数据流与关键不变量；改代码前先读这里，能避免把已经分开的关注点重新搅在一起。

## 一、分层

```
宿主 (Agent2API)
  │  a2a_call / host(method, params)
  ▼
src/lib.rs          方法表与入口，唯一与 ABI 对接的层
  ├── auth.rs       登录、令牌、账号规范化
  ├── models.rs     模型目录与解析
  ├── usage.rs      用量聚合
  └── chat.rs       对话转发（最大的一块）
        ├── stream.rs        纯逻辑状态层（无 I/O）
        ├── proto.rs         Connect 帧与 protobuf 编解码
        ├── proto_fields.rs  字段号常量
        ├── codes.rs         错误码常量与分类
        ├── diagnostics.rs   请求级诊断环
        ├── errors.rs        错误分类、重试策略
        ├── client.rs        HTTP 与 JWT 辅助
        └── config.rs        设置项与默认值
```

依赖方向严格单向：`stream.rs` 与 `proto.rs` 不引用 `chat.rs`，`codes.rs` 不引用任何业务模块。`stream.rs` 不触碰 `sdk`，因此可以在普通 `cargo test` 下全速运行——这是它存在的理由之一。

## 二、一次对话转发的数据流

```
POST conversation(body)
  │
  ├─ 1. 解析与校验：messages / tools / max_request_bytes(4 MiB)
  ├─ 2. 账号与令牌：auth::credentials → 必要时 401 强制刷新一次
  ├─ 3. 模型解析：models::resolve → Resolved { run, max_mode, unlisted }
  ├─ 4. 构造 RunContext：会话 blobs、工具定义、env
  └─ 5. 循环（最多 1 + max_continues 次）：
        run_attempt()
          ├─ 打开 RunSSE（不传 timeout_ms，避免给上游加总期限）
          ├─ 逐块 read() → FrameDecoder::push → protobuf 字段
          ├─ 心跳：每 5 秒 BidiAppend 空帧，独立记账
          ├─ 文本/推理/工具事件 → StreamOut 增量输出
          └─ 结束判定：StreamEnd → decide_end() → EndDecision
                Finish / FinishTools → 收尾
                Continue           → 回填增量，再来一次
                Fail(code)         → 结构化错误
```

## 三、五个状态类型（`src/stream.rs`）

| 类型 | 生命周期 | 关键不变量 |
| --- | --- | --- |
| `ConversationState` | 整次生成（跨尝试） | `text`/`reasoning` 累积全文，`continued_from`/`reasoning_from` 是已回填边界；`pending()` 只返回增量 |
| `AttemptState` | 单次上游请求 | 首包计时、流空闲计时、心跳计数、`seq`、`received_bytes` 全部随尝试重建；`responded` 记录「上游有非心跳消息」，防止工具事件流被首包超时误杀 |
| `RecoveryState` | 整次生成 | `continues` 与 `attempts` 分别受 `max_continues`、`max_attempts` 约束；`body_allows` 防止续接撑爆请求体 |
| `ToolCallState` | 整次生成 | `expected` 来自上游声明；只有 `expected > 0 && satisfied == expected` 才算就绪，静默永不收尾 |
| `UsageState` | 整次生成 | 各段用量累加；`prompt = input.max(cache_read + cache_write)` |

**为什么必须分开**：0.1.13 把首包计时放在跨尝试共享的 `StreamOut.started` 上，导致续写后的新请求永远不会触发首包超时（P0-01）。把「整次生成」与「单次尝试」分开后，这类错误在类型层面就写不出来。

## 四、结束判定（`decide_end`）

十一个 `StreamEnd` 变体，四个 `EndDecision` 结果，**唯一**决策点：

| StreamEnd | 含义 | 典型决策 |
| --- | --- | --- |
| `EndFrame` | 收到 Connect 结束帧 | 工具不全→Fail；有工具→FinishTools；有输出但本次无→Continue 或 Fail；全空→Fail(EMPTY_REPLY) |
| `ToolBatchReady` | 工具计数收满 | FinishTools |
| `TurnEndedNoFrame` | 上游报回合结束但没发结束帧 | Fail(PARTIAL_STREAM) 或 Fail(STREAM_EOF) |
| `EofCompleteFrames` | 帧边界 EOF | 可续接则 Continue，否则 Fail |
| `EofPartialFrame` | 半帧 EOF | 未产出且未达上限→Continue；否则 Fail |
| `TransportCut` | 可识别的传输中断 | 同上 |
| `HostIdleTimeout` | 宿主判定流空闲 | 同上 |
| `TransportError` | 其他读错误 | Fail(STREAM_ERROR) |
| `FirstOutputTimeout` | 首包超时 | Fail，504 |
| `StreamIdle` | 插件自身流空闲 | 有输出且可续→Continue，否则 Fail，504 |
| `Cancelled` | 调用方取消（499） | Fail(CANCELLED)，绝不变成成功 |

硬规则：**任何异常路径都不补发 `[DONE]`**。补发会让调用方以为流正常结束，从而把半截回复当成完整回复。

## 五、续接的边界

续接是「把已输出内容放回上下文再发一次请求」，不是服务端断点恢复。因此：

- 已有工具调用 → 不续接（重放会让上游再要一次已完成的结果）。
- 只有推理没有正文 → 默认不续接（重放通常只会再推理一遍）。
- 续接前必须过 `body_allows`：先比 4 MiB 硬上限，再比「首次请求体 + 256 KiB」。
- 回填只取增量（`pending()` / `pending_reasoning()`），不重发全文。
- 默认 2 次、上限 5 次，防止多层重试放大。

## 六、错误码（`src/codes.rs`）

13 个分类（protocol / transport / timeout / cancel / auth / quota / rate_limit / capacity / content / request / client_version / resource / model），21 个错误码常量。字符串保持与 0.1.13 兼容，便于已有监控继续工作。`category()` 给分类，`for_kind()` 把 `errors::classify` 的 kind 映射到码。

## 七、资源约束

`wasm.json`：`memory_mib = 128`，`concurrency = 8`。**不要据此推导单实例真实上限**：宿主与 SDK 都没有给出 `memory_mib` 与并发的精确语义（C-10），本插件只把它当声明预算。真实做法是每个入口都有显式上限，并在测试里实测线性内存（`docs/16`）。`proto.rs` 的编译期断言只是防止常量被改坏的护栏：

```rust
const _: () = assert!(MAX_FRAME_BYTES * 2 + MAX_BATCH_BYTES <= PER_INSTANCE_BYTES);
```

即「原始帧 + 解压副本 + 解码批次」三重占用不超过声明的单实例预算。改动任一上限都会在编译期失败，必须同时复核另外两个。这不是内存占用测试：3 MiB 请求后实测线性内存为 28.6 MiB，且重复请求不增长。

## 八、诊断

宿主没有日志通道（能力限制 C-02），且 session 存储不跨 dispatch 共享（C-09），所以诊断有两条通道：

1. **随调用方的流下发**（权威通道）：每次请求结束时把 `Record` 作为 SSE 注释 `: halo-cursor-diagnostics {json}` 写进响应流，成功与失败都写。真实客户端会忽略注释，测试与脚本可以解析，因此「这次请求用了几次上游请求、续接几次、为什么结束」对调用方可见。
2. **session 环形缓冲**（同实例内可读）：容量 20、TTL 24 小时，通过 `admin.action: diagnostics.recent` 读回；`usage.query` 的快照在桩宿主里可用，在真实宿主里读不到（C-09），不作为证据来源。

`Record` 字段：`request_id`、`model`、`attempts`（上游实际请求次数）、`continues`、`received_bytes`、`heartbeats`/`heartbeat_failures`、`tool_calls`、`token_refreshes`、`max_mode_switches`、`head_ms`/`first_text_ms`/`last_text_ms`（`output_ms` 派生）、`elapsed_ms`、`outcome`、`code`、`end_reason`、`head_sent`、`recovery_waits_ms`、`partial`。不含凭证、提示词、工具参数、回复正文。写失败被显式吞掉——这是全仓库唯一允许吞错的地方，因为诊断不能影响请求本身。

## 九、修改指南

| 想改什么 | 改哪里 | 注意 |
| --- | --- | --- |
| 新增一个超时 | `stream.rs::Timeouts` | 同步 README 与本文档的期限表 |
| 新增一种流结束方式 | `stream.rs::StreamEnd` + `decide_end` | 编译器会强制你处理所有分支 |
| 新增错误码 | `codes.rs` | 必须归入已有 13 类之一，否则加分类 |
| 调整帧/批次上限 | `proto.rs` | 编译期断言会拦住不自洽的改动 |
| 新增设置项 | `config.rs::schema` + 读取函数 | 默认值必须是最保守的那个 |
| 新增 host 调用 | 先查 SDK 与 `wasm.json.requires` | 不要依赖未声明的能力 |

## 十、0.2.2 结构复核

按生产计划 §11，先量职责再决定是否拆分。当前 `src/` 共 7 300 行左右：

| 文件 | 行数量级 | 职责 | 是否可独立拆分 |
| --- | --- | --- | --- |
| `src/chat.rs` | 1 630 | 转发状态机：请求体转换、上游请求编排、帧处理、工具批、续接决策落地 | 否：这四件事共享同一份会话/尝试/批次状态，拆开只能靠大量参数传递 |
| `src/stream.rs` | 1 000 | 纯状态类型与结束判定（不碰 SDK） | 已独立 |
| `src/usage.rs` | 870 | 用量查询与解析 | 已独立 |
| `src/models.rs` | 720 | 模型目录与解析 | 已独立 |
| `src/errors.rs` | 650 | 分类、错误信封、重试策略 | 已独立 |
| `src/proto.rs` | 450 | Connect 帧与 protobuf 编解码 | 已独立 |
| `src/auth.rs` | 390 | 认证与账号视图 | 已独立 |
| `src/client.rs` | 310 | 上游 URL、头部、读取退避 | 已独立 |
| `src/codes.rs` / `proto_fields.rs` / `diagnostics.rs` / `config.rs` / `lib.rs` | 260 / 150 / 285 / 160 / 180 | 错误码、字段号、诊断、设置、方法表 | 已独立 |

本轮只做「清理」不做「为拆分而拆分」：

- 删除 `proto::Field.wire`（只写不读）与 `usage::OnDemand::{Disabled,Unavailable}` 里的 `used_dollars`（这两个状态下没有诚实的金额可报，改成类单元变体）。
- 删除 `ToolCallState::ready()` 这个「调用只为副作用」的方法，改为不改状态的 `settled()`（N-03）。
- 删除 `Timeouts.tool_count_wait_ms`、`client::agent_url`/`AGENT_FALLBACK` 等无读点代码（0.2.0/0.2.1 已清理）。
- `chat.rs` 内部已按「请求转换 / 传输 / 帧处理 / 工具批 / 落地决策」分段并附注释；进一步拆文件需要先引入一个显式的 `Generation` 结构，属于下一轮的重构，不在本轮「不加功能、不冒险」的边界内。
