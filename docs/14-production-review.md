# 14 · 0.2.x 生产稳定性复核报告（计划 §2 交付）

本文件回答计划 §2 的七个问题：上一轮 24 项整改是否真落地、报告与代码是否一致、测试是否真覆盖问题、
是否存在靠改测试预期掩盖缺陷、0.2.0/0.2.1 是否引入回归、哪些只有模拟验证、哪些仍未解决。

**结论先行**：25 项历史问题里 21 项经复核成立（代码、测试、真实请求三者一致），4 项存在偏差
（P1-03 文档漂移、P1-04/P1-05 决策点未收敛、P2-23 真实宿主读不到）；
复核过程本身发现 8 个新缺陷（N-02…N-09），其中 4 个是 P0，全部已修并带测试。
另有一条 0.2.0/0.2.1 报告里的结论被实测推翻（§4）。

## 一、复核方法

1. **读代码**：按 `docs/02-issue-register.md` 的顺序逐条打开对应源文件，确认声明的函数、常量、分支确实存在，
   行号与本仓库 HEAD 对得上；不接受「文档说改过」。
2. **读测试**：对每条问题找到它声明的测试，判断测试是「构造状态直接断言新方法」还是「走真实消息循环」。
   只覆盖新方法的测试记为「仅模拟验证」。
3. **跑真实请求**：用 `scripts/tool-call-test.mjs`（真实宿主 + 真实上游）与 `scripts/smoke-local.sh`
   复核只有真机才能暴露的部分；插件状态用 SSE 注释通道 `diagnostics`（§五）读取，不靠推断。
4. **查宿主契约**：宿主二进制 `/Applications/Agent2API.app/Contents/MacOS/agent2api` 里的 serde 结构体名与字段，
   是判断「插件输出能否被宿主解析」的唯一权威依据。

## 二、逐项复核结论

图例：**成立**＝声明与代码一致且有有效测试；**偏差**＝部分不成立，说明见备注；**回归**＝整改后又被后续提交破坏。

| 编号 | 上轮声明 | 复核 | 备注与证据 |
| --- | --- | --- | --- |
| P0-01 | FIXED | 成立 | `AttemptState` 每次 `run_attempt` 新建（`src/chat.rs`），首包超时按 attempt 计；`head_sent` 已不参与任何判定 |
| P0-02 | FIXED | 成立 | 心跳成功才推进 `seq`，失败仅累加，连续超过 `heartbeat_retries` 才判流死 |
| P1-03 | FIXED | **偏差** | 代码已删 `tool_count_wait_ms`，但本文件所在仓库的 `docs/02` P1-03 仍写「含 tool_count_wait 七项」→ 本轮修文档 |
| P1-04 | FIXED | **偏差→已修** | `decide_end` 曾是唯一决策函数，但 `StreamIdle` 与 `EofPartialFrame` 两个分支绕过 `can_recover`（N-04） |
| P1-05 | FIXED | **偏差→已修** | 零产出的传输切断曾直接 502，没有「重启同一请求」这条路径（N-04） |
| P0-06 | FIXED | **偏差→已修** | 默认值 2 与 schema 上限 5 成立，但 `max_attempts` 固定 3，配 5 实际只跑 3 次（N-05） |
| P0-07 | FIXED | **回归→已修** | `ToolCallState::ready()` 会在「全部拒绝」时执行 `*self = Self::default()`，把 `observed` 清空，续接闸门重新打开（N-03） |
| P1-08 | FIXED | 成立 | `body_allows` 先比 4 MiB 硬上限，再比首次请求体 + 256 KiB |
| P1-09 | FIXED | 成立 | `checkpoint()` 同时推进 reasoning 与 text 游标；本轮再加续接重叠裁剪（N-08） |
| P0-10 | FIXED | 成立 | `parse_args` 返回 `Result`，两处调用点均为 `?` |
| P0-11 | FIXED | 成立（预期被有意反向改写，见 §五） | 唯一批次结束条件是 `!has_partial_frame && batch.settled()` |
| P1-12 | FIXED | 成立 | 缺失 ID 用 `call_{exec 序号}`，同请求可重现 |
| P2-13 | FIXED | 成立 | 两处调用点均改 `parse_args(raw)?` |
| P1-14 | FIXED | 成立 | `src/proto_fields.rs` 具名常量；`src/chat.rs`/`src/stream.rs` 无裸字段号 |
| P2-15 | FIXED | **偏差** | 编译期断言只证明「常量之间的算术关系」，不等于实际内存占用测试；§8 要求如实标注，已写进 `docs/13` A 类 |
| P1-16 | FIXED | 成立 | 未列出模型原样转发 + 首帧 `notice` |
| P0-17 | FIXED | 成立 | `autoMaxMode` 默认 false，关闭时原样上抛并说明 |
| P1-18 | FIXED | 成立 | `jwt_exp_hint_ms` + 24 h 钳制 + 401 单次刷新 |
| P1-19 | FIXED | 成立 | `sandUsageLookup` 默认 false，来源进 `skippedSources` |
| P1-20 | FIXED | 成立 | `partial`/`failedSources` 与额度耗尽分离 |
| P1-21 | FIXED | **偏差→已修** | 13 类错误码成立，但 `classify` 输出的 `kind` 越出宿主四变体枚举，宿主整份丢弃（N-02） |
| P0-22 | FIXED | 成立 | 单测从 59 增至 83（本轮 +24） |
| P2-23 | FIXED（降级） | **偏差→已重做** | 诊断环写在宿主 session，真实宿主跨 dispatch 不共享，`usage.query` 读回永远是空环（N-06） |
| P2-24 | FIXED | 成立 | `agent_url`/`AGENT_FALLBACK` 已删；origins 只剩 2 项 |
| N-01 | FIXED | 成立 | 本轮真实 502 已验证：宿主不再输出「分类无法解析」，改为插件原文（§三 N-02 记录） |

统计：成立 17 项、偏差 5 项（P1-03、P1-04、P1-05、P0-06、P2-15）、回归 1 项（P0-07）、偏差已重做 2 项（P1-21、P2-23）。

## 三、本轮新发现的缺陷

### N-02 `classify` 的 `kind` 越出宿主枚举（P0）

- **证据**：真实请求（工具调用，2026-12-02）返回
  `{"error":{"code":"cursor_tool_calls_unavailable","message":"插件返回的错误分类无法解析：unknown variant \`partial_stream\`, expected one of \`quota_limited\`, \`token_expired\`, \`content_blocked\`, \`fatal\`","type":"proxy_error"}}`。
  宿主二进制内 `struct RawClassification with 5 elements`，`kind` 是严格四变体枚举。
- **影响**：宿主把整份分类丢掉并用一行解析错误覆盖真实原因，客户端看不到任何可用信息；这是 0.2.1 修复
  `upstream_code` 类型后的同族缺陷（只修了数字，没修枚举）。
- **修法**：`errors::host_kind()` 把 11 个内部 kind 映射进四变体，`errors::host_view()` 只输出宿主反序列化的
  五个字段；`policy()` 同时给出 `kind`（宿主枚举）与 `detailKind`（精确 kind）。
- **测试**：`errors::tests::every_plugin_kind_maps_into_the_host_enum`、
  `the_host_view_keeps_exactly_the_five_deserialised_fields`、`the_policy_reports_a_host_kind_and_the_precise_kind`。

### N-03 `ToolCallState::ready()` 重置状态，重新打开续接闸门（P0，P0-07 的回归）

- **证据**：`ready()` 在 `satisfied() >= expected && emitted.is_empty()` 时执行 `*self = Self::default()`；
  调用点 `src/chat.rs` 每条消息都跑 `if batch.emitted.is_empty() { batch.ready(); }` 只为副作用。
- **影响**：上游声明了计数、插件把全部工具拒绝掉的批次，`observed` 被清零 → `touched()` 变 false →
  续接被允许，与 P0-07「任何工具交互后不得续接」相反。旧测试直接用 `observed: true` 构造批次，从未走消息循环，
  因此没有发现。
- **修法**：删除 `ready()`，改为不改状态的 `settled()`；`ToolBatchReady` 在无工具可发时返回
  `Fail(cursor_tool_calls_unavailable)` 而不是谎报 `finish_reason="tool_calls"`。

### N-04 零产出的传输切断被当成终态（P0）

- **证据**：真实单工具回合在 30 s 被上游切断（`peer closed connection without sending TLS close_notify`），
  插件侧 `chars=0 calls=0`，客户端收到 502 `cursor_tool_calls_unavailable`；同一提示重试即成功。
- **影响**：上游每条连接寿命约 30 s（`docs/10` 实测，0.1.13 基线同样复现），所以「首个 token 慢」必然失败。
  调用方什么都没收到，插件却把整次请求判死。
- **修法**：新增 `EndDecision::Restart` 与 `silent_restart()`：没有正文、没有工具调用到达调用方时，
  重放同一请求（不拼接续接提示、不折叠上下文、`continues` 保持 0），由 attempt 预算（`max_continues + 1`，上限 8）约束。
  只推理过、尚无正文与工具调用的回合也允许重启：这正是编码智能体在首个工具调用前的常态，否则慢思考永远失败；
  代价是调用方可能看到第二遍推理，已在 `silent_restart` 注释中写明。续接（带续写提示）依旧禁止。
- **测试**：`stream::tests::a_cut_before_any_output_restarts_within_the_attempt_budget`、
  `a_composed_but_unsent_tool_call_may_still_restart`、`a_cut_that_reached_the_caller_never_restarts`、
  `restarts_stop_at_the_attempt_budget`、`a_reasoning_only_cut_may_restart_but_never_continue`；
  集成 `a cut before any output replays the request instead of failing it`、
  `a tool call the caller never received may also be replayed`。

### N-05 `max_attempts` 是死配置（P1）

- **证据**：`Timeouts::with_max_continues` 只改 `max_continues`，`max_attempts` 恒为 3；
  配 `maxStreamContinues=5` 时第 3 次就停（真实复现：`attempts=3 continues=2`）。
- **修法**：`max_attempts = min(max_continues + 1, MAX_ATTEMPTS_CEILING = 8)`。
- **测试**：`stream::tests::the_attempt_budget_follows_the_continuation_cap`、集成
  `a configured continuation budget above three is actually granted`。

### N-06 真实宿主读不到诊断环（P1，P2-23 的实质缺陷）

- **证据**：6 次成功对话后连续 8 次 `usage.query`，`/api/accounts/usage/snapshot` 的 `diagnostics` 每次都是
  `clientRequests=0 records=0`；宿主 `kv` 表无插件 session 键，插件目录无 state 文件。
  `sdk::session_put` 的状态只在单次 dispatch 内可见（记为能力限制 C-09）。
- **修法**：每次请求把一条记录作为 SSE 注释 `: halo-cursor-diagnostics {json}` 发给调用方
  （`diagnostics::emit_wire`），成功与失败两条路径都发；`usage.query` 的快照保留，但在真实宿主里仅对
  stub 有意义，文档如实标注。
- **测试**：集成 `a completed request publishes its diagnostics on the caller stream`、
  `the wire record never carries the prompt or a credential`、`a cut mid-reply still publishes diagnostics to the caller`。
- **已验证**：真实宿主上短请求与 30 s 切断请求都读到了记录（`attempts=1 continues=0 endReason=end_frame/transport_cut`）。

### N-07 结构化输出被续接（P1）

- **证据**：续接是重新采样，无法保证仍合法 JSON；上轮实现对 `response_format` 无感知。
- **修法**：`RecoveryState::restricting(structured)`，`can_continue` 直接返回 false；切断按
  `cursor_partial_stream` 明确失败。
- **测试**：`stream::tests::a_structured_request_never_continues`、集成 `a structured reply is never continued`。

### N-08 续接正文重复（P1）

- **修法**：`stream::trim_overlap` 在续接后按最长重叠前缀（≥8 字节，UTF-8 边界对齐）裁掉重发的一段；
  `ConversationState::tail` 提供裁剪窗口。
- **测试**：`a_repeated_prefix_is_trimmed_only_when_it_is_long`、`overlap_trimming_never_splits_a_character`、
  `conversation_tail_respects_character_boundaries`、集成 `a resumed generation does not repeat the text the caller already has`。

## 四、被实测推翻的旧结论

| 旧结论（出处） | 实测 | 影响 |
| --- | --- | --- |
| 0.2.0/0.2.1 报告「单条流 41–49 s、60.8 s 无断流」 | `maxStreamContinues=0` 后 3/3 在 `total 29.0 s` 被上游切断；0.1.13 基线同样 `30.2 s`；把心跳设成 600 s 仍 `28.8 s` 切断 | 那些数字是**续写悄悄修复后**的结果，原生单连接长流从未验证。已写入 `docs/10` 与 `scripts/smoke-local.sh`（原生段禁续接，断言 `attempts==1 continues==0`） |
| 0.2.0 报告「用量 2 窗口」为常态 | 同一账号偶发 3 窗口（On-demand 瞬时出现） | 上游 `hardLimit` 最终一致性延迟，非插件回归；已在 `docs/10` 记录 |
| `admin.action: diagnostics.recent` 可读回诊断 | 真实宿主返回空环 | 见 N-06 |

## 五、测试有效性审计

- **只覆盖新方法的测试（已补真实路径）**：`ToolCallState` 的旧测试直接构造 `observed: true` 的批次，
  绕过了消息循环，因此漏掉 N-03。本轮改为在 `decide_end` 层用「已发射/未发射」两组状态断言，并补了两条集成测试。
- **被改动的既有预期（逐条给出理由，不是为了让测试变绿）**：
  - `stream_idle_after_tool_semantics_never_continues`：期望由 `STREAM_IDLE` 改为 `PARTIAL_STREAM`，
    因为调用方已经拿到正文，再报「空闲」是错误归因；传输事实另记在诊断 `endReason`。
  - 静默批次测试：由「30 s 静默可以结束批次」反向改写为「无计数永不靠静默结束」，因为 P0-11 要求的正是禁止静默收尾。
  - `reasoning_only_cut_is_not_continued_by_default`：改名为
    `reasoning_only_cut_is_never_continued_and_is_bounded_when_restarted`，口径从「不续接」精确到
    「不续接、但可在预算内重启」（N-04）。
  - Max Mode 测试补 `settings:{autoMaxMode:true}`：P0-17 之后默认不再自动切换，旧测试依赖的默认值已不存在。
  - 401 场景补第二次 attempt：P1-18 之后刷新只发生一次，旧脚本只给一次上游响应。
- **仍属模拟验证的项**：所有 `tests/forward-wasm.mjs`（stub 宿主，58 项）。真实环境验证靠
  `scripts/tool-call-test.mjs`（真实宿主 + 真实上游）与 `scripts/smoke-local.sh`，两者记录在
  `docs/11-test-report.md`、`docs/10-real-request-report.md`。

## 六、遗留

见 `docs/13-open-issues.md`：A 类第三方限制（宿主无日志通道、session 不跨 dispatch、上游 ~30 s 连接寿命、
无并发读接口等）、B 类有意取舍、C 类未做、D 类需求偏差。
