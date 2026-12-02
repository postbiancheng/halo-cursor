# 阶段三：生成级续接与工具调用

> 基线 `0.1.13` / `04e8fbb`；本阶段完成后为 `9335d33` + 阶段三改动。对应需求 4.1–4.6、5.1–5.4。

## 一、本阶段处理的四个问题

| 编号 | 问题 | 严重度 | 结果 |
| --- | --- | --- | --- |
| P0-11 | 工具批靠静默时间推断结束 | P0 | FIXED |
| P1-09 | 续接回填丢失 reasoning | P1 | FIXED |
| P1-12 | 工具调用 ID 不保证一一对应 | P1 | FIXED |
| P1-08 / P0-10 / P2-13 / P0-06 / P0-07 | 续接体积校验、参数解析回退、续接上限、工具后禁续 | P0/P1 | 阶段二已完成，本阶段复核 |

## 二、P0-11：工具批不得靠静默结束

### 原来的行为

`run_attempt` 里有两处会在“没有协议信号”的情况下主动收尾：

```rust
// src/chat.rs（0.1.13）
let batch_ready = !decoder.has_partial_frame()
    && (batch.ready()
        || (batch.settled_without_count()
            && now.saturating_sub(tool_count_since) >= timeouts.tool_count_wait_ms));
```

`settled_without_count()` 的含义是“上游没声明要发几个工具，但已经发出来的都答完了”。配合 30 秒静默，它会：

1. 在模型只是思考慢（尚未决定要不要发下一个工具）时，判定批次结束；
2. 调用 `out.finish(true, ...)`，以 `finish_reason="tool_calls"` 结束整个回合；
3. 上游随后发来的剩余内容被丢弃，用户看到的是半截回复，且 `finish_reason` 声称“工具调用已完成”。

这是“用时间冒充协议信号”，也是需求 5.2 明令禁止的模式。

### 现在的行为

```rust
// Requirement 5.2: the end of a tool batch is a protocol signal, never a
// guess from silence. Only the declared count (field 27) can close a
// batch; an undeclared batch keeps waiting for the end frame, and a
// stream that goes quiet is reported as an error rather than finished
// early with half a reply missing.
let batch_ready = !decoder.has_partial_frame() && batch.ready();
```

`ToolCallState::settled_without_count()` 整体删除，`tool_count_since` 变量及其赋值一并删除。

### 行为变化

| 场景 | 0.1.13 | 现在 |
| --- | --- | --- |
| 上游声明 3 个工具，已答完 3 个 | 收尾 | 收尾（不变） |
| 上游声明 3 个工具，只答完 1 个后静默 30 s | 收尾（丢 2 个） | 等结束帧；流空闲 90 s 报 `cursor_stream_idle` |
| 上游未声明计数，答完 1 个后静默 30 s | 收尾 | 等结束帧 |
| 上游未声明计数，答完 1 个后正常发结束帧 | 收尾 | 收尾（走 `StreamEnd::EndFrame`） |

**代价**：如果上游确实存在“不发结束帧、也不声明计数”的路径，以前靠 30 秒兜底能结束，现在会等到 90 秒流空闲超时并报错。这是有意的取舍 —— 报错比静默丢数据好，而且错误信息会指出是流空闲而非工具批异常。

## 三、P1-09：续接回填携带 reasoning

续接时注入的 assistant 消息原本只有 text：

```rust
// 0.1.13
context.push_message(json!({
    "role": "assistant",
    "content": [{"type": "text", "text": partial}]
}))?;
```

推理模型在续写时需要看到“我上次想到哪儿了”。只回填可见文本会让续写模型面对一个没有思考过程的半截答案。

现在 `ConversationState` 同时跟踪两条游标：

```rust
pub struct ConversationState {
    pub text: String,
    pub reasoning: String,
    pub continued_from: usize,
    pub reasoning_from: usize,
    pub tools_started: bool,
}
```

`pending()` 与 `pending_reasoning()` 各自返回未回填的增量，`checkpoint()` 同时推进两条边界。回填时按 reasoning → text 顺序构造 content 数组，与 `build_run` 解析历史消息的顺序一致。

## 四、P1-12：工具调用 ID 确定性化

上游 exec 消息缺少调用 ID 时，原实现生成随机 ID：

```rust
format!("call_{}", hex::encode(client::random_bytes(12)?))
```

同一个请求里若有两次缺失 ID 的调用，两者都是随机值，用户回传 `tool_call_id` 时无法区分是哪一个。改为用 exec 消息 field 1 的请求内唯一序号：

```rust
format!("call_{id}")
```

该序号在单次请求内单调递增且唯一，因此自造 ID 与调用一一对应，且同样的上游帧会得到同样的 ID，便于复现与对账。

## 五、复核项（阶段二已完成，本阶段确认无回归）

| 项 | 位置 | 结论 |
| --- | --- | --- |
| 续接前查请求体 | `src/chat.rs:709` `recovery.body_allows(next.len(), &timeouts)` | 先比 4 MiB 硬上限，再比首次请求体 + 256 KiB |
| 参数解析不回退 `{}` | `src/chat.rs` `parse_args` 返回 `Result` | 非法 JSON 报 400 `cursor_invalid_tool_args` |
| 续接上限 | `src/config.rs` | 默认 2，硬上限 5 |
| 工具后禁续接 | `src/stream.rs` `can_recover` | `conv.tools_started || batch.touched()` 即拒绝 |

## 六、新增测试

| 测试 | 覆盖点 |
| --- | --- |
| `stream::tests::conversation_checkpoint_advances_reasoning_too` | 检查点同时推进 text 与 reasoning 游标 |
| `stream::tests::an_undeclared_tool_batch_is_never_closed_by_silence` | 无计数批次永不 `ready()`；有计数时按计数收尾 |
| `stream::tests::a_touched_but_unanswered_batch_blocks_continuation` | 上游进入工具语义即禁止续接 |

测试总数：32 → **35 passed, 0 failed**。`cargo clippy --locked --all-targets` 无告警。

## 七、仍未处理

- `Timeouts::tool_count_wait_ms` 保留但已不参与任何判定，仅作为超时表的完整记录（字段注释已注明 “Diagnostic only”）。
- `src/proto.rs` 仍无单测（P0-22 保持 PARTIAL），帧解码回归保护留到阶段六。
- 错误码仍散落在各模块字符串字面量中（P1-21），阶段四集中。
