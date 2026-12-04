# OpenAI 参数兼容策略

本文件是 v0.2.4 §5 的交付物：把每一个 OpenAI Chat Completions 请求参数归入四类，说明插件实际怎么处理它、调用方会感知到什么、以及为什么这样处理。
分类判据只有一条：**调用方自己的代码是否会读到一个 OpenAI 保证、而本插件缺失或不同形状的字段**。只影响风格的参数不为此拒绝请求。

四类：

| 类别 | 含义 | 调用方感知方式 |
| --- | --- | --- |
| A 完全支持 | 参数真正改变插件行为 | 行为符合 OpenAI 语义 |
| B 部分支持 | 参数生效，但有一处能力边界 | 首帧 `notice` + 诊断记录 `unsupportedParams` |
| C 不支持但允许降级 | 无法转发，忽略它不改变任务能否完成 | 仅诊断记录，不发 `notice` |
| D 不支持且影响任务正确性 | 忽略它会让调用方读到与承诺不同的结果 | D1 明确 400 拒绝；D2 首帧 `notice` 显式告知 |

## A 完全支持

| 参数 | 处理 | 说明 |
| --- | --- | --- |
| `model` | 目录映射后用上游真实 slug | 未知模型返回 400，**不做静默替换**；`*-max` 等变体按目录解析 |
| `messages` | 翻译为上游 conversation blob | 支持 `system`/`developer`/`user`/`assistant`/`tool`、多轮工具结果、`tool_call_id` 一一对应、`content` 数组（`text`/`reasoning`）、`reasoning_content` 折回 |
| `tools` | 函数目录 → 上游 MCP 桥 | 工具名/描述/JSON Schema 原样传出，调用结果按 `tool_call_id` 回填 |
| `tool_choice: "none"` | 不注册任何工具 | 上游看不到工具目录，模型不可能发起调用 |
| `tool_choice: "auto"` 或省略 | 注册工具目录 | 是否调用由模型决定 |
| `stream` | `true` 出 SSE；`false` 由宿主把 SSE 聚合成 `chat.completion` | 2026-12-04 真实宿主实测：`stream:false` 返回 `content-type: application/json` 与完整 JSON body |
| `stream_options.include_usage` | 真正生效 | 显式 `false` 时不再附加 usage 块；未设置时保持历史行为（附加在末帧） |
| `reasoning_effort` / `reasoning.effort` | 映射为上游推理强度 | 插件设置里另有默认值，请求级设置优先 |
| `prompt_cache_key` | 作为上游 conversation id | 决定续接/缓存会话归属，空串或缺失时按消息内容派生 |

## B 部分支持

| 参数 | 已做到 | 边界（每条都写进 `notice` 与诊断） |
| --- | --- | --- |
| `stop` | 输出侧真实截断：按**最早停止位置**语义命中任一停止序列后不再向调用方发送正文，该帧 `finish_reason: "stop"`；停止标记跨增量、跨续接连接仍被识别 | 上游没有停止序列字段，无法让上游在命中处停止生成，因此 **token 用量与费用不在截断处停止**；受下面的列表上限约束 |
| `response_format`（`json_object` 或非 strict 的 `json_schema`） | 请求可以正常跑；同时关闭生成级续接，避免把被截断的 JSON 拼接后交给调用方 | 上游不按 schema 校验或纠正输出，插件也不校验、不修补 |

停止序列的边界（0.2.5 起为显式拒绝，不静默裁剪）：

| 约束 | 上限 | 超出时的行为 |
| --- | --- | --- |
| 标记数量 | 16 个 | 400 `cursor_request_invalid` |
| 单个标记长度 | 256 字节 | 400 |
| 全部标记累计长度 | 1024 字节 | 400 |
| 元素类型 | 字符串，或字符串数组 | 400 |

裁剪而不是拒绝会让回复停在调用方没有指定的位置，与直接忽略 `stop` 是同一种静默违约，因此越界一律拒绝。上限本身比 OpenAI 的 4 条宽松，常见客户端不会因此被拒。

## C 不支持但允许降级

这些参数无法转发到上游（RunSSE 请求体里没有对应字段），忽略它们只影响风格或附加信息，不改变任务能否完成，所以不打断请求、不发 `notice`，只写进诊断的 `unsupportedParams`，便于事后解释「为什么输出和参数不符」。

| 参数 | 实际行为 |
| --- | --- |
| `temperature`、`top_p` | 采样由上游固定策略决定 |
| `presence_penalty`、`frequency_penalty` | 同上，无法调整 |
| `seed` | 无法保证可复现 |
| `user` | 不透传（没有可写的位置）；调用方如需区分用户请用 `prompt_cache_key` 或 `metadata` 自行记账 |
| `metadata`、`store`、`service_tier` | 不透传；本插件不落库、无服务档位 |
| `tools[].function.strict` | 不校验、不纠正工具参数；参数非法时按工具错误回传（见 D2 的 `tool_choice` 一行） |
| `logprobs: false`、`top_logprobs: 0` | 等价于未请求，正常放行 |

## D 不支持且影响任务正确性

### D1 明确拒绝（400 `cursor_request_invalid`）

只有在**拒绝比降级更安全**时才拒绝：调用方按 OpenAI 契约去读一个必然不存在或形状不同的字段，静默降级会让它拿到错误数据却以为成功。这些都不影响现有客户端与仓库内集成测试的既有契约（`tests/forward-wasm.mjs` 里 `max_tokens` 仍走 200+notice，`stop` 走输出侧截断）。

| 参数 | 拒绝理由 |
| --- | --- |
| `n > 1` | 一次生成只产生 1 个 choice。真实宿主实测 `n:2` 只回 1 个 choice，调用方索引 `choices[1]` 会读到空；插件无法把一次生成扇出成 n 份而不编造内容 |
| `logprobs: true` 或 `top_logprobs > 0` | 上游不返回 token 概率，响应里不会有 `logprobs` 字段 |
| `response_format.json_schema.strict: true` | 这是唯一由调用方**显式声明必须校验**的字段；插件既不校验也不修补 schema，接受它等于默认违约。非 strict 的 `json_schema` 与 `json_object` 不受影响 |

### D2 接受但必须显式告知（首帧 `notice` + 诊断）

拒绝这些参数会破坏大量既有客户端（多数 agent 框架默认就带 `max_tokens` 或 `tool_choice: "required"`），而且降级后任务仍可完成；因此选择**接受 + 显式告知**，关键约束不靠调用方猜。

| 参数 | 告知内容 |
| --- | --- |
| `max_tokens` / `max_completion_tokens` | 上游无输出长度上限，回复不会被截断在该值上（按调用方实际写的字段名上报，两者分别记录） |
| `tool_choice: "required"` 或指定具体工具的对象形式 | 上游不保证一定调用工具、也不支持指定具体工具，插件只传工具目录 |
| `parallel_tool_calls: false` | 上游可能在一个回合返回多个调用，插件不会丢弃其中任何一个 |
| `response_format`（任意形式） | 上游不保证按 schema 输出；插件只据此禁止续接 |

## 为什么不用「全部 400」或响应头

- **全量 400 破坏面最大**：`max_tokens`、`stop` 是绝大多数客户端无条件携带的参数，全量拒绝会让插件在真实客户端里直接不可用。
- **响应头不可行**：SDK 只把 HTTP 状态码交给插件（`sdk::stream_head(status)`），响应头由第三方网络栈硬编码 `content-type`，要加自定义头必须改 Agent2API 宿主/SDK——本任务禁止。
- **notice 不能单独承担强约束**：D1 的三项因此改为真实 400，而不是只发 `notice`。

## 相关代码位置

- 参数分类表：`src/protocol.rs`（`unsupported()`、`include_usage()`）
- D1 拒绝：`src/chat.rs`（体积检查之后、取凭据之前）
- `stop` 截断：`src/stop.rs` + `src/chat.rs`（`trim_stop`/`settle_stop`）
- 诊断记录：`src/diagnostics.rs`（`unsupportedParams`，回读时的闭合名单 `SUPPORTED_NAMES`）
- 回归测试：`src/protocol.rs` 单测、`tests/forward-wasm.mjs` 的 `a constraint the plugin cannot keep is refused instead of quietly narrowed` 与 `a stop sequence truncates the reply instead of being ignored`
