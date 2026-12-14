# CHANGELOG

本文件记录 Halo Cursor 插件的版本变更。格式参考 Keep a Changelog，版本号遵循语义化版本。

> **历史口径说明（2026-12-08）**：0.2.5 及更早的条目里凡出现「上游约 30 秒断流 / 每连接寿命约 30 s」，
> 其真实原因是**当时本机网络出口的故障**（C-11），已于 2026-12-07 随网络出口修复消失，
> **不是 Cursor 上游的固有行为**。这些条目保留原样作为历史记录，结论以 `## [0.2.6]` 与 `docs/13` 的 C-11 为准。

## [0.2.10] - 2026-12-14

- 默认 `clientVersion` 跟到当前主流 `cursor-agent`：`2026.11.22-e9042b2`。设置里仍可手动覆盖。

## [0.2.9] - 2026-12-14

- 断流续写上限 `maxStreamContinues` 默认从 2 次调整为 5 次。已有显式配置继续生效，设为 0 可关闭续写。多次续写可能增加耗时和用量。

## [0.2.8] - 2026-12-14

- 浏览器授权按 JWT 的 `exp` 记录到期时间，上限从 24 小时调整为 90 天。无法读取时仍按 60 天估算。API Key 的自动续期策略不变。
- 浏览器凭据过期或被上游拒绝时提示重新授权，避免重复使用被拒绝的凭据。感谢 @kiwh77 提交 [PR #1](https://github.com/postbiancheng/halo-cursor/pull/1)。
- 升级保留已有账号的到期时间。此前被限制为 24 小时的账号，重新授权一次即可应用新规则。

## [0.2.7] - 2026-12-08

措辞修正版：**没有代码行为变化**，只改一处用户可见的错误提示文案与 7 处源码注释，把已经失效的
「上游每条约 30 秒断一次连接」说法换成事实描述。

### 修复

- **用户可见提示仍在宣称固定的上游连接寿命（P2，纯文案）**：续接预算用尽时，错误提示原本写
  「；上游每条约 30 秒结束一次连接，长回复需要更多续接，可在插件设置中把 maxStreamContinues 调到上限 {} 后重试」。
  这句话在 2026-12-07 网络出口修复（C-11）之后已经不成立，会误导用户以为 30 秒断流是 Cursor 的固有行为。
  现在改为「；长回复可能需要的续接次数超过当前上限，可在插件设置中把 maxStreamContinues 调到上限 {} 后重试」，
  不再声明任何时长。触发条件、上限数值与建议动作完全不变。

### 改进

- `src/stream.rs` 的 7 处注释同步修订（`MAX_ATTEMPTS_CEILING`、`NO_PROGRESS_LIMIT`、`decide_end` 的
  三个切断分支、`silent_restart`，以及三个单测的注释）。措辞统一为「上游可能在生成完成前结束连接，
  但这不是固定寿命；历史『约 30 秒』来自本机出口故障 C-11，已于 2026-12-07 解决」。历史测量数据本身
  一个字未改，只补上它属于故障网络的归属。
- 顺带核实 `src/models.rs:525` 与 `src/errors.rs:488` 的 `30_000` 分别是 TLS 探测窗口与重试等待阈值，
  与断流无关，未改动。

### 测试与验证

- 单元测试 148 项全部通过；WASM 集成测试 87 项全部通过。
- `cargo fmt --all -- --check`、`cargo clippy --locked --all-targets -- -D warnings`（宿主与
  `wasm32-unknown-unknown` 双目标）全绿。
- 真实宿主回归：`bash scripts/smoke-local.sh` `SMOKE PASS`——插件 0.2.7 ready、52 个模型、用量可用、
  短请求 `attempts=1` 且无宿主重试、续接段 81.1 s / 4 816 字符 / `end_frame`、结束后
  `maxStreamContinues` 自动恢复为 2。
- 无任何与传输、恢复、工具调用、用量、认证相关的逻辑改动，故未重跑原生 40/60/120/300 s 长流验收；
  0.2.6 的 15/15 PASS 结论继续有效。

## [0.2.6] - 2026-12-07

单点修复版：只修一个由真实网络验收发现的工具批次误判，不做任何其他改动。

### 修复

- **N-16（P1）上游已放弃的工具调用被判成「批次未收全」**：上游在模型「先发起调用、随后放弃」时发的是
  `UPDATE_TOOL_STARTED`（字段 2）→ `UPDATE_TOOL_COUNT`（字段 27）→ `UPDATE_TOOL_COMPLETED`（字段 3），
  **没有 exec**。而 `ToolCallState::update` 里 `3` 的守卫要求「已 writing 且未 started」，把这种先 started
  再 completed 的序列整条丢掉，`satisfied()` 少算一个 → `incomplete()` 为真 → 正文已完整交付却被判
  `partial=true` + `cursor_tool_batch_incomplete`、`finish_reason` 为 null。
  实测对照（claude-sonnet-4-5，12 个真实调用样本）：真实调用路径的事件序列是 `7→2→exec`、**从不发 3**；
  放弃路径是 `7→2→27→3`、**从不发 exec**。因此 `3` 是上游对「该调用已结束、不会有 exec」的显式声明，
  与「靠静默时间推断批次结束」（需求 5.2 明令禁止）性质不同。
  修法：守卫改为「已 writing **或** 已 started 且未 emitted」，并给 `satisfied()` 加去重（已 emitted 的 id
  不再从 completed 里重复计数），避免乱序重复计数掩盖真正缺帧。新增 `closes_turn()`（`settled() && (has_tools() || answered > 0)`）
  作为提前结束回合的条件，纯被放弃的批次不再提前收尾，必须读到上游结束帧。真正缺帧仍照旧报错。

### 测试与验证

- 单元测试 148 项（+5）：放弃调用可结算批次、放弃调用按正常回复收尾、未知 id 的 completed 不给批次凑数、
  completed 与 emitted 重叠只计一次、真正缺帧仍然失败。
- WASM 集成测试 87 项，全部通过。
- 真实宿主回归：工具调用套件 11 passed / 0 failed / 1 skipped（此前稳定失败的
  `an undeclared tool is never invented` 现为 `finish=stop`）；输出完整性 6/6；模型矩阵 9 模型 × 4 任务 = 36/36。
- 原生单连接长流回归（`scripts/native-acceptance.sh`，`maxStreamContinues=0`）：40/60/120/300 s 各 3 次 +
  4500 字任务 3 次 = **15/15 PASS**，每次均插件 `attempts=1`、`continues=0`、宿主 `attempts=1`、`end_frame`、`partial=false`。
- `bash scripts/smoke-local.sh` `SMOKE PASS`；148 单测、87 项 WASM 集成测试与 `cargo fmt` / `clippy`（宿主 + wasm32）全绿。

## [0.2.5] - 2026-12-04

边界修复版：不新增功能、不做架构重构。修复 0.2.4 遗留的五类边界缺陷——停止序列的最早位置语义、
两个输出过滤器在四种结束形态下的生命周期、取消路径的两套判定、无进展检测的措辞边界、以及 stop
参数与推理缓冲的资源上限。

### 修复

- **停止序列最早位置（P1）**：`StopFilter` 原先只认「已经完整出现」的标记。当短标记在偏移 5 处完整命中、
  而长标记从偏移 2 开始却还差几个字节时，它会在 5 处截断，长标记永远等不到完成，回复被停在调用方
  没有指定的位置。现在候选位置同时包含「未完成但仍是 pending 后缀前缀」的起点，取最小者；若最小候选
  尚未完成，则既不放行该位置之后的字节，也不提前截断。
- **失败时丢掉缓冲正文（P1）**：停止过滤器为判定会扣住最长标记长度减一的真实文本。异常结束时这条路径
  直接返回错误，被扣住的字节既不 emit 也不进上下文，调用方拿到的正文比上游实际写出的少一截。新增
  `StreamOut::deliver_held_tail()`，在「续接预算耗尽」「无法续接」「续写超体积」「attempt 以失败结束」
  四条失败出口统一释放；取消、已命中标记、尚未发过首帧三种情况不释放。
- **取消两条路径不一致（P1）**：取消有两个形态——宿主写 499，和上游读 499 被恢复层归为 `Fail(CANCELLED)`。
  原先只有前者跳过缓冲结算，后者仍会把扣住的正文 flush 出去并补一帧 `finish_reason`。现在统一由
  `is_cancelled()` 在 attempt 结束后判定，`StreamOut::cancelled` 一旦置位，任何后续写入（结算、收尾、
  结束帧）都不再产生字节。
- **结束帧可能重复或缺失（P2）**：`finish()` 加了幂等标记。命中停止序列会在读循环里直接收尾、随后外层
  又走一遍 `Finished` 分支，两条路径都可能写结束帧；同时 `Finished` 分支若不再补写，未命中停止序列的
  正常结束就没有 `finish_reason`。现在恰好一帧。
- **结算绕过输出上限（P2）**：`settle_resume()` 与 `settle_stop()` 把扣住的正文写回 `conversation.text`
  时没有复查 `max_output_bytes`，是资源上限的一个旁路。现在两个结算点与增量写入共用
  `charge_output()`，并且**推理内容也计入累计缓冲**（原先只统计正文，纯推理循环可以跑到上限之外）。
- **stop 参数无上限（P2）**：`stop` 原先只过滤空串，数量、单项长度、累计长度都不设限，非字符串元素被
  静默忽略。现在数量 >16、单项 >256 字节、累计 >1024 字节，或数组里出现非字符串/整体不是字符串或
  数组，一律 400 `cursor_request_invalid`。不做静默裁剪：被缩短的标记列表会让回复停在调用方没有指定的
  位置，与直接忽略 `stop` 是同一种静默违约。

### 改进

- **无进展检测的措辞（§4）**：机制不变（`NO_PROGRESS_LIMIT = 2`，只判断「连续两次续写是否交付了新字节」），
  但错误消息不再暗示插件能识别重复生成或语义无进展，改为如实列出它涵盖的情形：上游反复输出已交付过的
  内容、上游返回空回复、上游连接在写出任何内容前中断。

### 测试与验证

- 单元测试 143 项（+7）：停止序列新增 6 个（短标记不切断更早开始的长标记、候选被后续增量证伪、
  前缀标记后完成者胜出、重叠标记、Unicode 标记在字符中间被拆开、Unicode 候选在 flush 时按字节释放）；
  `stop_sequences` 新增 1 个上限用例，并修正 2 个既有期望。
- WASM 集成测试 87 项（+4）：两种取消形态都不交付扣留正文与结束帧、失败时交付扣留的尾字节、
  命中停止序列只收尾一次且不续接、停止标记跨续接仍被识别。

## [0.2.4] - 2026-12-04

收尾审计版：不新增功能。复核 v0.2.3 的四个机制（工具 ID 编解码、纯推理续接、ResumeFilter、传输异常分类），
修掉复核中发现的 2 个真实缺陷与 2 处统计不准，补上「无有效进展」终止策略，并把 OpenAI 参数兼容策略按四类写死、逐项落到代码与测试。

### 修复

- **N-10 补漏（P1）**：`upstream_call_id("halo_id_")` 原先 hex 解码空串成功，把调用方编造的 id 静默改写成空 id。现在裸标记原样返回（`expose_call_id` 永不产出裸标记，因此不会与真实转义冲突）。
- **ResumeFilter 结算（P2）**：续接与异常失败路径直接丢弃旧 filter，未判定的字节既不 emit 也不进上下文，`resumeDroppedBytes` 少记。新增 `StreamOut::settle_resume()`，`finish()` 与 `run_attempt` 返回后统一结算；用户取消（499）不结算。**已确认原实现不丢真实正文**（pending 必然是已发 tail 的前缀），损失只是诊断数字。
- **诊断回读丢字段（P2）**：`SUPPORTED_NAMES` 闭合名单缺 `response_format`，导致按 JSON 回读时该参数被丢弃；同时补入 `max_completion_tokens`。
- **参数名上报错误（P2）**：`max_completion_tokens` 此前被报成 `max_tokens`，调用方在自己的请求里找不到这个字段。现在按实际字段名分别记录。

### 改进

- **无有效进展终止（`NO_PROGRESS_LIMIT = 2`）**：只看「本次 attempt 结算后是否向调用方交付了新字节」这一个布尔事实，连续 2 次零交付即停止续接，并在错误消息里说明与 `maxStreamContinues` 无关。判据不是固定字符数——正常但缓慢的输出不会被误杀。`maxStreamContinues` 默认值保持 2（对照实验见 `docs/15-stability-report.md`）。
- **`stop` 从「忽略」改为「输出侧真实截断」**：命中停止序列后不再发送正文，该帧 `finish_reason: "stop"`；同时如实说明上游仍会生成到结束、用量不在截断处停止。
- **强约束参数显式拒绝（400 `cursor_request_invalid`）**：`n > 1`（一次生成只有一个 choice）、`logprobs: true` / `top_logprobs > 0`（上游无 token 概率）、`response_format.json_schema.strict: true`（无法保证结构合法）。其余降级项继续走首帧 `notice` + 诊断，完整四类分类见新增 `docs/17-openai-parameters.md`。

### 复核结论（未改动，机制已正确）

- 工具 ID 编解码（`src/tools.rs:74-122`）：前缀不碰撞、非法/奇数 hex 原样返回、中文与控制字符可还原、重复编解码幂等、超长 id 可还原，另补 6 个边界测试。
- 纯推理续接（`src/stream.rs:139-151`、`648-664`）：正文与推理分别缓冲、检查点同时推进两个游标、不冷重放、不绕过工具调用与结构化输出的恢复限制。
- C-14 TLS 握手失败（`src/chat.rs:39-81`）：SDK 不提供足以证明「请求未送达」的证据，BidiAppend 继续保持不重放，如实返回 partial。

### 测试与验证

- 单元测试 136 项（+13）、WASM 集成测试 83 项（+1），`cargo fmt` 与双目标 clippy 干净。

## [0.2.3] - 2026-12-03

输出正确性、请求成本与模型兼容版：不新增功能，修掉两个此前未知的 P0（GPT 家族的工具结果回传、纯推理回合被冷重放），
把续接去重做成跨增量的有界过滤，把诊断补到 attempt 级，并对恢复上限做对照实验后确认默认值。

### 修复

- **N-10（P0）GPT 系列的工具结果回传失败**：上游给的工具调用 id 里含换行，插件自 0.1.0 起把换行替换成 `__` 再交给调用方，调用方回传后 id 已不是原始字节，上游匹配不到结果，GPT 家族的多轮工具调用一律 `invalid_argument`。现改为可逆编码（安全 id 原样透传，含控制字符的显示为 `halo_id_<hex>`，回传时还原原始字节）。Claude/Gemini/Kimi/auto 看到对外 id 不变。
- **N-11（P0）纯推理回合被冷重放**：只发过 `reasoning_content`、还没产出正文的回合被切断时，原实现当作「什么都没发出去」重放同一请求，已产生的思考被丢弃，慢推理模型（例如需要 40 秒思考的计数类任务）因此永远完不成且每次都重复计费。现在这类回合走续接：把已发的思考折回上下文继续想，受续接预算约束；只有真正零产出才重放。
- **跨增量重复**：`resume_tail` 只在首个正文增量比较一次，重复段跨多个 delta 到达时整段被输出两遍。新的 `ResumeFilter` 在 400 字节窗口内跟踪所有可能的重复起点，要求匹配长度同时满足 8 字节与 3 字符两个下限（避免把「两字中文」当成重启），持有最长 1.5 秒，流结束时强制裁决，宁可多输出也不删真实内容；`resumeDroppedBytes` 上报实际删除的字节。
- **结构化输出**：带 `response_format` 的请求不再续接，避免把截断的 JSON 拼起来交给调用方。

### 改进

- **OpenAI 参数支持边界显式化**：`max_tokens`/`max_completion_tokens`/`stop`/`temperature`/`top_p`/`parallel_tool_calls=false`/`tool_choice=required|对象`/`response_format` 逐项声明「本插件无法兑现」，影响正确性的项随首帧 `notice` 告知调用方；`stream_options.include_usage` 真正生效。
- **诊断到 attempt 级**：新增 `attemptDetails`（每次上游请求的结束原因、耗时、token、是否断流、是否有用量）、`upstreamCuts`、`replays`、`usageMissing`、`resumeDroppedBytes`、`tokenRefreshes`、`maxModeSwitches`、`unsupportedParams`、`extraInputTokens`/`extraOutputTokens`。断流统计由「最终失败的请求数」改为「上游实际切断次数」。
- **结构拆分**：`chat.rs` 按职责拆出 `request.rs`（请求翻译）、`tools.rs`（工具协议）、`recovery.rs`（恢复裁决）、`resume.rs`（输出去重），函数体原样搬移、测试未改。
- **恢复预算**：预算到期后不再发起新的上游请求；重放与续接共用 attempt 预算（`max_continues + 1`，上限 8）；认证刷新与 Max Mode 切换各最多一次且单独记账。

### 实测（真实宿主、真实账号）

- 输出完整性 6/6（编号、标记长文、可执行代码、Markdown、多语言、Python），其中 Markdown 用例经 2 次续接仍通过。
- 多模型矩阵 74/74：auto、Claude、GPT、Gemini、Grok、GLM、Kimi，含 4 种推理强度与 2 个 Max Mode 模型。
- 真实工具调用 11 通过 / 0 失败 / 1 跳过；OpenCode v2.1.4 编程任务 10/10。
- 长期稳定性 32 请求：31/32（96.9%），断流 9 次、续接修复 88%，唯一失败是上游新建连接 TLS 握手失败（不重放，如实报 partial）。
- 续接上限阶梯：2 600 字任务在 cap 0/1 上 0/3、cap 2 上 3/3、cap 3 上 3/3 但多 2 次上游请求 → 默认值保持 2 有数据依据。
- 客户端版本对照：三个 `x-cursor-client-version` 都在 30.07–30.12 秒被切断，证明连接寿命与插件声明版本无关。（当时本机出口故障 C-11，非上游固有行为）

### 已知限制

- 4 500 字任务在 `maxStreamContinues` 0/1/2/3/5 下都完不成：单条连接被本机出口约 30 秒回收（C-11，已于 2026-12-07 消失），提高上限只让失败更晚更贵。
- 原生 40 秒以上单连接长流无法验证，冒烟以退出码 3 如实报告未达成。
- 官方客户端对照不可行（宿主凭据加密 C-12、`cursor-agent` 非交互认证不可用 C-13）；续接时的 append 若新建连接握手失败属模糊失败，不重放（C-14）。

## [0.2.2] - 2026-12-02

生产稳定性完善版：复核 0.1.13 基线以来的 25 项整改，修掉复核中发现的 8 个新缺陷（4 个 P0）与 2 处错误分类问题，并把真实环境验证补齐到工具调用、真实客户端任务、并发与长期稳定性。**不新增功能**。

### 修复

- **N-02（P0）宿主分类枚举越界**：`classify` 的 `kind` 只有 11 个内部取值，而宿主只接受 `quota_limited`/`token_expired`/`content_blocked`/`fatal` 四个变体，越界时宿主丢弃整份分类并显示「插件返回的错误分类无法解析」。现由 `host_kind()` 映射、`host_view()` 只输出宿主反序列化的 5 个字段，精确 kind 另以 `detailKind` 携带。
- **N-03（P0）工具批状态被重置**：`ToolCallState::ready()` 在「上游声明了计数、插件全部拒绝」时清空状态，使 `touched()` 转假并重新打开续接闸门（与 0.2.0 的 P0-07 相反）。删除该副作用方法，改为不改状态的 `settled()`；无工具可发时返回 `cursor_tool_calls_unavailable`，不再用 `finish_reason=tool_calls` 撒谎。
- **N-04（P0）零产出断流直接失败**：调用方什么都还没收到时，原实现直接 502。当时本机出口每条连接只有约 30 秒寿命（C-11），这让「思考时间长于 30 秒」的请求必然失败。新增 `EndDecision::Restart`：重放同一请求（不折叠上下文、不加续写提示、`continues` 不加），受 attempt 预算约束。
- **N-09（P0）MCP 握手被当成被拒工具调用**：`handle_exec` 的 `Option<Value>` 把「插件自己应答的 MCP 目录握手」和「无法执行的工具」混为 `None`，调用点据此给 `answered` 加一，使模型还没来得及给出调用就被判「整批被拒」。改为三态 `ExecOutcome::Call / Served / Refused`。
- **N-05（P1）`max_attempts` 死配置**：恒为 3，设置 5 实际只给 3 次。现由续接预算派生：`min(max_continues + 1, 8)`。
- **N-06（P1）真实宿主读不到诊断**：宿主 session 存储不跨 dispatch 共享（C-09），`usage.query` 透传只在桩宿主成立。诊断改为随调用方自己的流以 SSE 注释 `: halo-cursor-diagnostics {json}` 下发，成功与失败两条路径都发。
- **N-07（P1）结构化输出被续接**：带 `response_format` 的请求现在明确禁止续接，切断按 `cursor_partial_stream` 失败，不会把 JSON 拼坏。
- **N-08（P1）续接正文重复**：`stream::trim_overlap` 按最长重叠前缀（≥8 字节、UTF-8 边界对齐）裁掉重发段。
- **资源上限错误码**：请求体超限（413）与 Connect 帧/批次超限（502）此前分别是裸 413 和 `cursor_connect_protocol`，现在统一为 `cursor_plugin_resource_limit` 并在消息里给出真实上限。
- **故意中止被改名**：首字节之后任何错误都被重写成 `cursor_partial_stream`，资源上限与非法工具参数的真实原因被抹掉；现在这三类保留自己的错误码。
- **续接预算提示**：预算耗尽导致的截断，错误消息直接给出「把 `maxStreamContinues` 调到上限 5 后重试」的建议——实测一次 6 779 字符的真实回复需要 4 次续接。

### 测试与验证

- 单元测试 83 项（+21）、WASM 集成测试 64 项（+19），格式与双目标 clippy 干净。
- 新增 `scripts/tool-call-test.mjs`（真实工具调用，12 用例）、`scripts/client-check.sh`（OpenCode v2.1.4 真实任务，10 项）、`scripts/concurrency-test.mjs`（1/2/4/8 并发）、`scripts/stability-test.mjs`（可配置规模的长期稳定性）。
- `scripts/smoke-local.sh` 拆成「原生单连接长流」与「生成级续接」两段：前者在 `maxStreamContinues=0` 下断言 `attempts==1`、`continues==0`、宿主 `attempts==1`，实测四个目标全部在 30.0 s 被上游切断，脚本以退出码 3 如实报告未达成，而不是打印通过；后者在真实切断下由 4 次续接修复（`attempts=5`，`end_frame`）。

### 文档

- 新增 `docs/archive/14-production-review.md`（25 项整改逐项复核 + N-02…N-09）、`docs/16-resource-limits.md`（内存语义与资源上限实测）、`docs/15-stability-report.md`（长期稳定性报告）。
- `docs/02-issue-register.md` 汇总更新为 33 项（P0 13 / P1 16 / P2 4）；`docs/13-open-issues.md` 增至 A 类 11 项、B 类 8 项、C 类 7 项。

### 已知限制

- 本机出口每条约 30 秒回收连接（C-11，已于 2026-12-07 消失）：当时 40/60/120/300 秒的原生单连接长流**无法验证**，长任务依赖生成级续接；默认续接上限 2 只能覆盖约 3 次上游请求。网络恢复后 40/60/120/300 秒与 4500 字任务已各 3 次单连接 PASS（见 0.2.6 条目）。
- 真实上游的批内断流无法注入；DSH 桌面端没有可脚本化 CLI，桌面任务验收未做。两项均在 `docs/13` 标注。
## [0.2.1] - 2026-12-02

修复一个宿主契约违例，并追平 0.2.0 遗留的两项跟进。仍不新增功能。

### 修复

- **宿主契约违例（P0）**：`classify` 把 gRPC 状态**名字**写进 `upstream_code`，而宿主按 `Option<i64>` 反序列化，收到空串 `""` 时报 `插件返回的错误分类无法解析：invalid type: string "", expected i64`，整条分类被丢弃、真实错误被宿主文案覆盖，并触发 3 次重试。宿主 `requests` 表 `row_id=8059`（`2026-12-02 18:16:01`，`cursor/auto`）即此错：502、135 552 ms、`first_response_ms` 为 NULL。现在 `upstream_code` 一律输出 gRPC 数字码或 `null`（未识别的名字如实输出 `null`，不臆造数字），并补上 `reset_at` 透传。同一缺陷在 0.1.13 已存在，非本轮引入。
- 单次生成的总体时间预算此前是恒为 `None` 的死配置。现设为 10 分钟，**只作为续接闸门**，绝不用作流下载超时（需求 3.4）：预算耗尽后不再续写，但进行中的下载不会被截断。真实长流实测最长 60.8 s，不会被误杀。
- 删除 `Timeouts.tool_count_wait_ms`：静默兜底移除后已无读取点。

### 工程

- `scripts/pack.sh` 产出可复现 zip：以 `git log -1 --pretty=%ct` 固定入口 mtime、显式有序入口清单、`zip -X`。同一提交连续打包两次 SHA256 完全一致；跨平台仍会因 wasm 字节差异而不同，校验仍以 `.build-info` 的 `git_commit` 与 `.sha256` 为准。
- 测试：`cargo test` 62 项（+3）、WASM 集成测试 45 项（+1，含 `classify` 契约测试）。

## [0.2.0] - 2026-12-02

稳定性与工程质量整改版。**不新增功能**，目标是把 0.1.13 中已确认的 24 个缺陷（8 个 P0、12 个 P1、4 个 P2）全部修复，并为每项修复配对测试。详见 `docs/02-issue-register.md`。

### 破坏性变更

- `maxStreamContinues` 默认值 32 → **2**，允许范围 0–256 → **0–5**。旧配置中超过 5 的值会被忽略并回退到默认 2。理由是原默认值会把一次断流放大成最多 32 次上游请求，既放大上下文膨胀也放大计费。
- Max Mode 不再自动重试。新增设置项 `autoMaxMode`（默认 `false`）；关闭时遇到「需要 Max Mode」会把上游错误原样上抛并说明未切换计费档位。
- Grok Bot 用量查询不再默认执行。新增设置项 `sandUsageLookup`（默认 `false`）；关闭时不向 `cursor.com` 发送带凭证 Cookie 的请求，该来源在报告中标记为 `skippedSources`。
- 工具批不再在 30 秒静默后结束。上游若不声明工具计数也不发结束帧，现在会在流空闲 90 秒后报 `cursor_stream_idle`，而不是把半截回复当作成功收尾。
- 插件可访问域名由 4 项收紧为 2 项（`api2.cursor.sh`、`cursor.com`）。

### 新增

- 设置项 `autoMaxMode`、`sandUsageLookup`。
- `admin.action: diagnostics.recent`：读取最近 20 次请求的计数与结果（不含凭证、提示词、工具参数、回复正文）。
- 用量报告新增 `partial`、`failedSources`、`skippedSources` 三个字段，区分「未查询」与「查询失败」。
- 未知模型的响应首帧带 `notice` 字段说明该模型不在当前目录中。
- `docs/` 目录：基线审查、问题清单、各阶段实施记录、架构说明。

### 修复

**流式状态与超时**

- 首包超时此前在整次生成内共享，续写后的新请求从不重新计时；现在下沉到单次尝试，每次上游请求独立判定。
- 心跳失败此前用 `?` 直接终止整个尝试；现在独立记账，连续失败超过阈值（默认 1 次）才判流死。
- 六类期限此前混用，建连超时是硬编码的 15000；现在收拢为 `Timeouts` 结构体，各自独立。
- 结束原因此前在三处分支里各判一次且条件不一致；现在收敛为 `StreamEnd` 十一变体 + 单一 `decide_end` 决策函数，且不再补发 `[DONE]` 掩盖异常。
- 无法区分正常 EOF 与异常 EOF 的可重试性；现在 `can_recover` 综合工具状态、输出状态与续接预算判定，仅推理的断流默认不续接。

**生成级续接**

- 续接上限默认 32、最大 256，远超安全区；改为默认 2、上限 5。
- 工具调用后仍可续接；现在任何 exec 消息（含被拒绝的）都会阻止续接。
- 续接前不检查请求体大小；现在先比 4 MiB 硬上限，再比「首次请求体 + 256 KiB 余量」，超限报 `cursor_partial_stream` 并写明两个字节数。
- 续接上下文把整段 partial 重复写回；现在按 reasoning→text 顺序只回填增量，两条游标分别推进。

**工具调用**

- 参数解析失败静默回退 `{}`；现在报 400 `cursor_invalid_tool_args`。
- 工具批靠 30 秒静默推断结束；现在只认上游声明的计数。
- 工具调用 ID 缺失时随机生成；现在用 exec 序号确定性生成 `call_{id}`。

**协议与资源**

- proto 字段号全为魔法数字；现在集中到 `src/proto_fields.rs`。
- 单实例内存上界未与 128 MiB / 8 并发对齐；现在 `MAX_FRAME_BYTES` 4→2 MiB、`MAX_BATCH_BYTES` 8→4 MiB，并用编译期断言保证「原帧 + 解压副本 + 解码批次」三重占用不超过单实例份额（16 MiB）。

**模型、认证与用量**

- 不存在的模型被静默替换；现在原样转发但标记 `unlisted` 并在首帧附 `notice`。
- Max Mode 静默自动开启；现在由 `autoMaxMode` 设置控制，开启时只切换一次并在错误消息中注明计费档位提高。
- JWT 未验签即用于判断过期；现在降级为「提示，永不作为证据」，返回值钳制到 24 小时上限，并以首次请求的上游 401 为权威信号强制刷新一次。
- 用量查询把 access token 拼入 Cookie 发往 `cursor.com`；现在由 `sandUsageLookup` 控制，默认关闭。
- 用量查询失败与额度耗尽未区分；现在逐来源记账，报告区分 `failedSources` 与 `skippedSources`。
- 13 类错误码未建立统一映射；新增 `src/codes.rs`（13 类分类 + 21 个错误码 + 三个映射函数），代码内不再有 `"cursor_*"` 字面量。

**工程**

- `chat.rs` 与 `proto.rs` 此前零单测；现在全仓库 59 个单测。
- 无请求级诊断；受限于宿主无日志通道（能力限制 C-02），改为有界环形缓冲的降级实现。
- 死代码 `client::agent_url` 与 `AGENT_FALLBACK` 已删除，origins 同步收紧。
- WASM 集成测试此前只能跑一次请求；现在支持同实例连续请求，并新增两个回归测试验证状态不串味。

### 测试

| 层级 | 数量 | 命令 |
| --- | --- | --- |
| Rust 单元测试 | 59 | `cargo test --locked --all-targets` |
| WASM 集成测试 | 44 | `node --test tests/forward-wasm.mjs` |
| 静态检查 | fmt + clippy（host 与 wasm32 双目标，`-D warnings`） | 见 `.github/workflows/check.yml` |

## [0.1.13]

- 断流续写上限改为可配置设置（`maxStreamContinues`，默认 32，范围 0–256，0 表示不续写），续写判定纳入宿主流空闲超时，断流错误附带 request_id、耗时、字节数与心跳诊断。

## [0.1.12]

- 统一 Rust 1.100.0 和锁定构建，改用 `time` 解析用量与限流时间，CI 增加 WASM、安装包校验及标签触发的发布。

## [0.1.11]

- 修复流式响应状态、工具批次收尾、BidiAppend 退避、EOF 续写及用量合并；修复登录轮询卡住、空模型目录覆盖缓存及上下文变体选择。

## [0.1.10]

- 断线续写复用历史消息哈希和工具定义，区分宿主计算额度与账号用量；冒烟测试走独立路由，移除账号开关操作。

## [0.1.9]

- 长思考空读采用指数退避并限制为每秒一次，收到上游数据后恢复短间隔，避免长流耗尽 WASM fuel。

## [0.1.8]

- 移除额度展示中的 Free usage 和 Total 冗余条目，保留免费额度可用性判断。

## [0.1.7]

- 整理共享代码与额度参数结构，修复冒烟账号恢复窗口，并加强格式、静态检查及版本一致性 CI。

## [0.1.6]

- RunSSE 空块读取增加短暂退避，避免忙等耗尽 WASM 燃料窗口。

## [0.1.5]

- 模型目录明确声明不支持图片，与文本请求校验保持一致，避免图片请求被错误路由到 Cursor。

## [0.1.4]

- 目录顶层声明 `supportsToolCall` 与 token 上限，避免路由组因「工具调用能力缺失」剔空成员。

## [0.1.3]

- 修复流结束判定和 Max Mode 重试，支持跨帧工具批次与 gzip，移出对话中的网络目录刷新；增加 RunSSE 中途断开后的生成级续接；并加强重试、冒烟和构建校验。

## [0.1.2]

- 对话按 `legacySlug` / GetUsableModels 选稳定 variant；`cli-` 客户端版本；早发响应头与 Max Mode 重试；错误 details 解析；`auto` 冒烟脚本。

## [0.1.1]

- 用量补齐 On-demand、活动赠金 grants、Grok Bot（`get-sand-usage-status`，aside）。

## [0.1.0]

- 首版：Deep Control / API Key 登录、模型目录、用量、RunSSE 对话转发与错误分类。
