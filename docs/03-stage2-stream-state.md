# 阶段二：流式状态、超时与结束原因分类

> 对应需求 3.1–3.5、4.2、4.4、8.2、5.3。基线 `0.1.13` / `04e8fbb`。

## 一、为什么要做

0.1.13 的流式状态是"扁平 + 共享"的：`StreamOut` 同时持有展示状态（`head_sent`、`created`）、
会话状态（`text`、`tools_started`）和 attempt 状态（`started`）。三者混在一起带来三个具体后果：

1. `started` 是**整代共享**的，于是"首包超时"只对第一次尝试生效（P0-01）。
2. 心跳与数据读取在同一个循环里串行，心跳失败直接用 `?` 抛出，等于把保活信号当业务失败（P0-02）。
3. "这次流为什么结束、能不能续"的判定散落在结束帧、EOF、读错误三个分支里，条件互不一致（P1-04/05）。

这三条都不是"写法难看"，而是会**改变对外行为**的错误：一次瞬时心跳抖动会让整次生成失败；
一次续写阶段的静默会拖到 90 s 才报错；同一类断流在两个分支里一个续一个不续。

## 二、改了什么

### 2.1 新增 `src/stream.rs`（纯逻辑，无 I/O）

把状态按生命周期拆成五个类型，全部可单测：

| 类型 | 生命周期 | 职责 |
| --- | --- | --- |
| `ConversationState` | 整代 | 已输出文本、续写检查点、是否已发出工具调用 |
| `AttemptState` | 单次上游请求 | 首包计时、空闲计时、心跳计数、帧序号 |
| `RecoveryState` | 整代 | 续接次数、尝试次数、最近断流诊断、首包请求体大小 |
| `ToolCallState` | 单次上游请求 | 工具批次状态机（声明数、已发、已答、写入中） |
| `UsageState` | 整代累加 | input/output/cache_read/cache_write/reasoning |

关键点是 `AttemptState::produced_output()` 只读 attempt 自己的 `wrote`/`reasoned`，
源码注释直接写明"不得查 generation 级状态，这就是 P0-01 的 bug"。

### 2.2 六类超时收拢为 `Timeouts`

`connect_ms`(15 s)、`first_output_ms`(60 s)、`stream_idle_ms`(90 s)、`heartbeat_ms`(5 s)、
`tool_count_wait_ms`(30 s)、`append_timeout_ms`(60 s)，另加 `recovery_budget_ms`（默认 `None`，不启用）
与 `max_attempts`(3)、`max_continues`(2)。建连超时不再是调用处的魔法数字 `15_000`。

**明确不做的事**：没有把总体预算当 `timeout_ms` 传给 `http::open_raw`。源码注释保留了原因——
Agent2API 会把它当作上游下载的硬总时限，长流会被无差别掐断。

### 2.3 结束原因分类为 `StreamEnd` + 唯一决策函数 `decide_end`

十二个变体覆盖：结束帧、回合结束但无结束帧、完整帧 EOF、不完整帧 EOF、可续传输切断、
不可续传输错误、宿主空闲超时、首包超时、流空闲、工具批就绪、取消。

`decide_end` 返回 `Finish` / `FinishTools` / `Continue` / `Fail(code)`。
现在结束帧、EOF、读错误、首包超时、流空闲、工具批就绪**全部**走这一个函数，
不再有"这个分支判得宽、那个分支判得严"的问题。

**没有补发 `[DONE]` 掩盖异常**：只有 `Finish`/`FinishTools` 会调用 `StreamOut::finish`，
`Fail` 一律返回错误。空结束帧报 `cursor_empty_reply`，不再合成一个"成功"。

### 2.4 心跳独立记账（P0-02）

- 成功：推进 `seq`、刷新 `last_beat`、`heartbeats += 1`、失败计数清零。
- 失败：只累加 `heartbeat_failures` 并刷新 `last_beat`（避免每轮都重试打满），
  连续超过 `heartbeat_retries`（默认 1）才判 `cursor_stream_error`，消息里写明失败次数。

### 2.5 生成级续接的边界（需求 4）

- 默认上限 2、硬上限 5（`DEFAULT_MAX_STREAM_CONTINUES = 2`、`MAX_STREAM_CONTINUES_LIMIT = 5`），
  设置里填超限值会回退默认。
- 只回填**增量**文本（`conversation.pending()`），不是整段重发，避免续接导致上下文平方膨胀。
- 续接前用 `recovery.body_allows` 校验请求体：先比 4 MiB 绝对上限，再比"首次 + 256 KiB 余量"。
- 工具调用后禁止续接：`ToolCallState` 新增 `observed`，**任何** exec 消息（包括本插件拒绝执行的）
  都会置位，`can_recover` 用 `batch.touched()` 判定（P0-07）。
- 仅推理的断流默认不续接（需求 4.4）。

### 2.6 Max Mode 改为用户设置控制（P0-17）

新增设置项 `autoMaxMode`，默认关闭：

- 关闭时：把"需要 Max Mode"原样上抛，消息注明"未自动切换计费档位"。
- 开启时：只切换一次，并在最终错误消息中追加"本次生成已按设置自动切换为 Max Mode 重试一次（计费档位提高）"。

### 2.7 工具参数不再静默回退 `{}`（需求 5.3）

`parse_args` 从 `-> Value`（内部 `unwrap_or_else(|_| json!({}))`）改为 `-> Result<Value>`：
空/空白输入仍返回 `{}`（合法：无参工具），非法 JSON 返回 400 `cursor_invalid_tool_args`。

## 三、测试

`cargo test --locked --all-targets`：**32 passed / 0 failed**（基线 14）。

新增 18 个用例，全部为纯逻辑，不依赖网络：

- `stream.rs`（14）：首包超时按 attempt 计、断流后可续、工具调用后不续、拒绝执行的工具也不续、
  仅推理不续、不完整帧 EOF 是协议错误、空结束帧不是成功、工具批未收全要报错、
  流空闲可续、取消不能变成功、请求体超限拒绝、用量 prompt 下限、续写检查点推进。
- `chat.rs`（4）：`parse_args` 合法/空/非法三态、六类超时互不相等、`Continue` 不得被降级为失败。

`cargo clippy --locked --all-targets`：无 warning。

## 四、行为变化（对调用方可见）

| 场景 | 0.1.13 | 现在 |
| --- | --- | --- |
| 续写阶段上游不发首包 | 拖到 90 s 流空闲才报错 | 60 s 报 `cursor_first_output_timeout`（504） |
| 单次心跳失败 | 整次 attempt 失败 | 重试，连续 2 次才失败 |
| 空结束帧 | 可能被当成正常结束 | `cursor_empty_reply` |
| 需要 Max Mode | 静默开启并重试 | 默认原样上抛；用户开启后才重试并注明 |
| 工具参数非法 | 当成 `{}` 执行 | 400 `cursor_invalid_tool_args` |
| 续接上限 | 默认 32 / 最大 256 | 默认 2 / 最大 5 |

## 五、仍未处理（留待后续阶段）

- `proto.rs` 仍无单测（P0-22 部分完成）。
- 错误码字符串仍散落在各模块，未集中定义（P1-21，阶段四）。
- 续接的"恢复超时"字段已定义但未启用（`recovery_budget_ms = None`），需在阶段三结合真实长流数据决定取值。
