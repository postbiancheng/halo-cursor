# 问题清单（Issue Register）

> 基线：`0.1.13` / `04e8fbb`。严重度：P0 必须修（丢数据或错报成功），P1 应当修（行为不一致或可能出错），P2 建议改（可读性 / 防御性）。
>
> **历史口径说明（2026-12-08）**：本清单中凡出现「上游约 30 秒断流／每连接寿命约 30 s」的记载，其真实原因是**当时本机网络出口的故障**（C-11），已于 2026-12-07 随出口修复消失，**不是 Cursor 上游的固有行为**。原始测量数据与判断保留原样作为历史记录，不改写当时的观察；结论以 `docs/13` 的 C-11 为准。
> 状态：`OPEN` 待修 / `FIXED` 已修 / `WONTFIX` 不改（附理由）。

## 一、流式状态与超时（需求 3.1–3.5）

### P0-01 `StreamOut.started` 跨 attempt 共享，续写后首包超时失效
**状态**：`FIXED`（阶段二）。首包计时下沉到 `stream::AttemptState::first_output_expired`，每次 `run_attempt` 新建 `AttemptState`；`StreamOut.started` 改名 `head_sent` 且不再参与任何超时判定。测试：`stream::tests::first_output_deadline_is_attempt_scoped`。
- **证据**：`src/chat.rs:471`（`started` 字段）、`src/chat.rs:861`（`if !out.started && now - started_at >= FIRST_OUTPUT_MS`）
- **问题**：`started` 在整个 `forward` 生命周期内只置真一次，一旦首包到达，后续每个续写 attempt 都不再享有首包超时保护。若上游在续写阶段不发任何事件也不断连，只能等到 `STALL_MS`（90 s）才报错，而 `FIRST_OUTPUT_MS` 是 60 s —— 首包超时实际上只对第一次尝试生效。
- **需求条款**：3.2「首包超时必须每次上游请求独立判断」
- **修法**：把首包计时下沉到 `AttemptState`，每次 `run_attempt` 重置。

### P0-02 心跳失败直接終止整个 attempt
**状态**：`FIXED`（阶段二）。心跳成功才推进 `seq` 并清零失败计数；失败仅累加，连续超过 `timeouts.heartbeat_retries`（默认 1）才判流死，且错误消息记录失败次数。
- **证据**：`src/chat.rs:870-875`，`bidi_append(...)?` 使用 `?` 直接向上传播
- **问题**：心跳只是一个保活信号，与业务数据无关。一旦心跳请求因瞬时网络抖动失败，`run_attempt` 直接返回 `Err`，整个 attempt 作废。按源码语义，此时若已输出内容，`forward` 会尝试续接；但未输出时就直接报错。心跳失败不应与业务失败等价。
- **需求条款**：3.3「心跳独立记账、失败分类」
- **修法**：心跳失败计数 + 分类，连续 N 次失败才判定流死，且优先尝试一次重发。

### P1-03 六类超时未分离
**状态**：`FIXED`（阶段二）。新建 `stream::Timeouts`，含 connect/first_output/stream_idle/heartbeat/append_timeout/recovery_budget 六项，建连超时不再是魔法数字；`tool_count_wait` 在 P0-11 删除静默兜底后随之移除（0.2.1 文档遗漏，本轮更正）。测试：`chat::tests::timeouts_keep_the_six_deadlines_independent`。
- **证据**：`src/chat.rs:14-19`（`HEARTBEAT_MS` / `FIRST_OUTPUT_MS` / `STALL_MS` / `TOOL_COUNT_WAIT_MS` / `APPEND_TIMEOUT_MS`），`src/chat.rs:829` 硬编码 15 s
- **问题**：目前存在心跳间隔、首包、流空闲、append、建连（硬编码 15000）五个参数，但缺少“恢复超时”与“总体预算”两个维度，且建连超时以魔法数字写在调用处。没有任何地方可以回答“这个请求总共花了多久、花在哪个阶段”。
- **需求条款**：3.4「六类超时分离，不得把总体预算当 RunSSE 下载超时」
- **修法**：统一收拢为 `Timeouts` 结构体，建连超时提为具名常量。

### P1-04 流结束原因未分类
**状态**：`FIXED`（阶段二）。新增 `stream::StreamEnd` 十一个变体与唯一决策函数 `decide_end`；结束帧、EOF、读错误、首包超时、流空闲、工具批就绪全部走同一函数。
- **证据**：`src/chat.rs:907-923`（EOF 分支）、`src/chat.rs:939-955`（结束帧分支）、`src/chat.rs:889-906`（读错误分支）
- **问题**：三类结束原因（正常结束帧 / EOF / 读错误）各自写一段判定逻辑，“是否可续接”这个决策分散在三处，且 EOF 分支与错误分支的续接条件不一致：错误分支要求 `out.started && !out.tools_started`，EOF 分支要求 `!partial_frame && !turn_ended && (wrote || reasoned) && !out.tools_started`，多了 `wrote || reasoned` 但没有要求 `out.started`。
- **需求条款**：3.5「区分结束帧 / 完整帧 EOF / 不完整帧 EOF / TLS / HTTP / 空闲超时 / 工具批结束 / 用户取消」
- **修法**：引入 `StreamEnd` 枚举，把所有终止路径归一到一处决策。

### P1-05 无法区分正常 EOF 与异常 EOF 的“可重试性”
**状态**：`FIXED`（阶段二）。`can_recover` 综合 `tools_started`、`batch.touched()`、`attempt.wrote`、`recovery.can_continue`；仅推理的断流默认不续接。测试：`stream::tests::reasoning_only_cut_is_not_continued_by_default`。
- **证据**：`src/chat.rs:910` 仅凭 `(wrote || reasoned)` 判断可续接
- **问题**：只要曾经输出过文本或推理就尝试续接，不看上游是否已发出回合结束事件、也不看是否有未完成的工具批。
- **需求条款**：3.5
- **修法**：合并到 P1-04 的 `StreamEnd` 统一决策。

## 二、生成级续接（需求 4.1–4.6）

### P0-06 续接上限默认 32、最大 256，远超安全区
**状态**：`FIXED`（阶段二）。`DEFAULT_MAX_STREAM_CONTINUES = 2`，新增 `MAX_STREAM_CONTINUES_LIMIT = 5`，schema `maximum` 同步为 5，读取时超限回退默认值。
- **证据**：`src/config.rs:8`（`DEFAULT_MAX_STREAM_CONTINUES: u32 = 32`）、`src/config.rs:10-64`（schema `maximum: 256`）、`src/config.rs:66-77`
- **问题**：需求建议默认 2、上限 5。当前默认值意味着一次异常可能向上游发起 33 个完整 generation 请求，既放大成本也可能触发上游限流，形成“越限流越重试”的正反馈。
- **需求条款**：4.2
- **修法**：默认改 2，schema 上限改 5；保留用户可调，但不得突破 5。

### P0-07 工具调用后仍可续接
**状态**：`FIXED`（阶段二）。`ToolCallState` 新增 `observed`，任何 exec 消息（含被拒绝的）都置位；`can_recover` 改用 `batch.touched()`。测试：`stream::tests::a_refused_tool_call_also_blocks_continuation`。
- **证据**：`src/chat.rs:897-903` 与 `src/chat.rs:910` 均以 `!out.tools_started` 作为续接前提
- **问题**：当前确实限制了“工具调用后不续接”，但 `tools_started` 是在 `StreamOut::delta` 里由 `delta.get("tool_calls").is_some()` 置位（`src/chat.rs:489-491`），而工具调用只在 `batch.emitted.insert(id)` 成功时才发 delta（`src/chat.rs:1006-1013`）。若上游发了 exec 但插件因 `unavailable` 拒绝，`tools_started` 保持 false，此时断流仍会续接 —— 但上游已进入工具语义，续接会得到语义错乱的新 generation。
- **需求条款**：4.4「工具调用后默认禁止续接」
- **修法**：把“发生过任何 exec 交互”也纳入禁止续接条件。

### P1-08 续接前不检查请求体大小
**状态**：`FIXED`（阶段二）。`RecoveryState::new(first_body_bytes)` + `body_allows(next, &timeouts)`：先比 4 MiB 硬上限，再比「首次请求体 + 256 KiB 余量」；超限报 502 `cursor_partial_stream` 并写明两个字节数。测试：`stream::tests::recovery_rejects_oversized_transcript`。
- **证据**：`src/chat.rs:672-685` 直接 `push_message` 往上下文追加，无任何体积校验
- **问题**：每次续接都会追加一条 assistant 部分文本 + 一条 user 提示，上下文只增不减。长流多次续接后，`build_run` 生成的请求会持续变大，但只在 `forward` 入口检查过 4 MiB（`src/chat.rs:617`）。
- **需求条款**：4.5「恢复前查请求体大小、防上下文膨胀」
- **修法**：续接前估体积，超阈值则停止续接并如实报错。

### P1-09 续接上下文构造把整段 partial 重复写回
**状态**：`FIXED`（阶段三）。`ConversationState` 新增 `reasoning` / `reasoning_from` 与 `pending_reasoning()`，`checkpoint()` 同时推进两条边界；续接回填的 assistant 消息现在按 reasoning→text 顺序携带增量内容。测试：`stream::tests::conversation_checkpoint_advances_reasoning_too`。
- **证据**：`src/chat.rs:672-682`
- **问题**：`partial` 取的是 `out.text[continued_from..]`，这个边界处理本身是对的（避免重复），但注入的 assistant 消息只有 text，丢失了同一段里可能存在的 reasoning 内容。若上游依赖 reasoning 上下文，续写质量会下降。
- **需求条款**：4.5
- **修法**：partial 同时携带 reasoning（如果有）。

## 三、工具调用（需求 5.1–5.4）

### P0-10 工具参数解析失败静默回退 `{}`
**状态**：`FIXED`（阶段二）。`parse_args` 返回 `Result<Value>`，空输入仍是 `Ok({})`，非法 JSON 报 400 `cursor_invalid_tool_args`。测试：`chat::tests::parse_args_rejects_malformed_json_instead_of_inventing_an_object`。
- **证据**：`src/chat.rs:47-49`
```rust
fn parse_args(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
}
```
- **问题**：用户历史里的 `tool_calls[].function.arguments` 若不是合法 JSON（上游截断、客户端拼错），会静默变成 `{}` 发给 Cursor。模型看到的是一个“无参数调用”，会当成真的没参数继续下去，错误被吞掉且无法定位。
- **需求条款**：5.3「参数解析失败禁回退 {}」
- **修法**：返回 400 并指明是第几条消息的第几个工具调用。

### P0-11 工具批靠静默时间推断结束
**状态**：`FIXED`（阶段三）。删除 `ToolCallState::settled_without_count` 与 30 s 静默收尾路径，`run_attempt` 的批次结束条件收敛为 `!decoder.has_partial_frame() && batch.ready()`（仅认上游声明的计数）。未声明计数的批次只等结束帧，静默超时按 `StreamEnd::StreamIdle` 报错而不是假成功。测试：`stream::tests::an_undeclared_tool_batch_is_never_closed_by_silence`。
- **证据**：`src/chat.rs:784-793`（`quiet_without_count`）、`src/chat.rs:857-860`
```rust
if !decoder.has_partial_frame() && batch.quiet_without_count(idle) {
    out.finish(true, usage)?;
    return Ok(AttemptEnd::Done);
}
```
- **问题**：当上游未发工具计数（`expected == 0`）时，只要 30 s 内没有新事件且工具已写全，就判定批次结束并主动收尾。这是典型的“用静默时间冒充协议信号”。若上游只是思考慢（尚未发下一个工具或尚未收尾），插件会提前 `finish` 并以 `finish_reason="tool_calls"` 结束回合，剩下半截回复直接丢失。
- **需求条款**：5.2「不得靠静默时间提前结束」
- **修法**：无计数时不靠时间收尾，只等上游结束帧；静默只用于诊断不做终止。

### P1-12 工具调用 ID 不保证一一对应
**状态**：`FIXED`（阶段三）。缺失 ID 时改用 `format!("call_{id}")`（exec 消息 field 1 的请求内唯一序号），不再随机生成，同请求内可稳定对应且可重现。
- **证据**：`src/chat.rs:1139-1146`（`cid` 缺失时用 `call_{random}` 生成）、`src/chat.rs:1006`（`batch.emitted.insert(id)`）
- **问题**：上游未给调用 ID 时插件自造一个随机 ID。这本身合理，但自造 ID 与后续用户回传的 `tool_call_id` 无法建立稳定对应关系；若同一次请求里出现两个缺失 ID 的调用，两者都是随机值，用户侧无法区分。
- **需求条款**：5.4「ID 一一对应」
- **修法**：自造 ID 改为确定性序号（含请求内 index），保证可重现。

### P2-13 `parse_args` 的第二个调用点同样静默
**状态**：`FIXED`（随 P0-10，阶段二）。两处调用点均改为 `parse_args(raw)?`。
- **证据**：`src/chat.rs:198`
- **问题**：与 P0-10 同一函数，修 P0-10 时一并覆盖。

## 四、协议层（需求 7.x）

### P1-14 proto 字段号全为魔法数字
**状态**：`FIXED`（阶段四）。新建 `src/proto_fields.rs`（143 行），按消息分组定义具名常量；`src/chat.rs`、`src/stream.rs` 中所有裸字段号已替换，grep 确认无残留。
- **证据**：`src/chat.rs:262-270`、`src/chat.rs:305-317`、`src/chat.rs:337-375`、`src/chat.rs:1085-1200`，以及 `src/proto.rs` 全文
- **问题**：字段号散落在十余处调用点，无语义命名。改一个字段需要全文搜数字，极易改错且无法审阅。
- **需求条款**：7.1「proto 字段号集中管理」
- **修法**：新增 `src/proto_fields.rs` 集中定义具名常量。

### P2-15 解压炸弹防护已有但上限偏大
**状态**：`FIXED`（阶段五）。`src/proto.rs` 新增 `MEMORY_BUDGET_MIB=128`、`MAX_CONCURRENCY=8`、`PER_INSTANCE_BYTES = 128/8 MiB = 16 MiB`；`MAX_FRAME_BYTES` 4→2 MiB、`MAX_BATCH_BYTES` 8→4 MiB、帧数上限提为具名 `MAX_BATCH_FRAMES=16_384`；并用编译期断言 `const _: () = assert!(MAX_FRAME_BYTES * 2 + MAX_BATCH_BYTES <= PER_INSTANCE_BYTES);` 保证「原帧 + 解压副本 + 解码批次」三重占用不超过单实例份额。新增 8 个 `proto::tests` 单测。
- **证据**：`src/proto.rs:259-260`（`MAX_FRAME_BYTES = 4 MiB`、`MAX_BATCH_BYTES = 8 MiB`）、`src/proto.rs:307-311`（`.take(MAX_FRAME_BYTES + 1)`）
- **问题**：防护已存在且实现正确（限制解压输出并以 `+1` 探测溢出），但 4 MiB/8 MiB 相对于 128 MiB 总内存偏宽松，并发 8 时瞬时可能逼近上限。
- **需求条款**：7.2、十二（128 MiB 资源上限）
- **修法**：评估后适度下调，并在文档记录依据。

## 五、模型与 Max Mode（需求 8.x）

### P1-16 不存在的模型被静默替换
**状态**：`FIXED`（阶段四）。`models::resolve()` 返回 `Resolved { run, max_mode, unlisted }`；目录与内置列表都不认识的模型仍按原名转发（不破坏上游仍接受的旧模型），但首帧带 `notice` 字段说明“不在当前目录中”。测试 `models::tests::an_unknown_model_is_forwarded_but_reported_as_unlisted`。
- **证据**：`src/models.rs:49-72`（`resolve_run` 末尾 `(mapped.to_string(), false)`）
- **问题**：用户传一个目录里没有的模型名，插件直接把原名当 `runId` 发给上游。上游会返回错误或静默降级到默认模型，用户看到的回复来自一个并非自己选择的模型，且没有任何提示。
- **需求条款**：8.1「模型不得静默替换」
- **修法**：目录命中失败时保留原行为以保证兼容，但在响应中加入可观测标记（受限于无日志通道，至少写入错误 message 或诊断字段）；具体方案见阶段四实施记录。

### P0-17 Max Mode 静默自动开启
**状态**：`FIXED`（阶段二）。新增设置项 `autoMaxMode`（默认关闭）；关闭时把“需要 Max Mode”原样上抛并说明未切换；开启时只切换一次并在错误消息中注明计费档位提高。
- **证据**：`src/chat.rs:659-665`
```rust
Err(error) if !max_mode && !out.started
    && error.code.as_deref() == Some("cursor_max_mode_required") =>
{
    max_mode = true;
}
```
- **问题**：上游说“需要 Max Mode”时，插件自动开启并重试，用户完全不知情。Max Mode 是计费更高的模式（`src/models.rs:269` 的 `max_mode` 推导也印证了这一点），静默开启等于静默加价。
- **需求条款**：8.2「Max Mode 自动开启须用户设置控制并记日志」
- **修法**：增加设置项（默认关闭自动升级），开启时在响应中标记。

## 六、认证与安全（需求 9.x）

### P1-18 JWT 未验签即用于判断过期
**状态**：`FIXED`（阶段四）。`jwt_exp_ms` 更名 `jwt_exp_hint_ms` 并注释“hint, never evidence”；返回值被钳制到 24 小时上限 `MAX_TOKEN_HORIZON_MS`，防止篡改后的 `exp` 关闭刷新；`chat::forward` 新增 `may_refresh_on_401`，以首次请求的上游 401 为权威信号强制刷新一次再重试（仅在尚未向调用方输出字节、且未发生续写时）。测试 `client::tests::*`（3 个）与 `chat::tests::a_401_refreshes_at_most_once_and_only_before_the_first_byte`。
- **证据**：`src/client.rs:56-62`（`jwt_exp_ms` 只 base64 解码读 `exp`）
- **问题**：未验签的 `exp` 只能当作“提示”而不能当作“可信依据”。目前它被用于决定是否刷新 token，若 token 被篡改把 `exp` 改大，插件会持续用一个失效 token 发请求。
- **需求条款**：9.1
- **修法**：保留读取（无验签能力，见 C-05），但在文档与代码注释中明确其为启发式，且实际有效性一律以上游 401 为准。

### P1-19 用量查询把 access token 拼入 Cookie 发往 cursor.com
**状态**：`FIXED`（阶段四，改为默认关闭的显式开关）。新增设置项 `sandUsageLookup`（默认 `false`，`config::DEFAULT_SAND_USAGE_LOOKUP`）；关闭时不发任何请求到 `cursor.com`，并在用量报告的 `skippedSources` 中标注 `sandUsage`，与 `failedSources`（查询失败）严格区分。开启后行为与 0.1.13 一致。残留权衡：开启时仍走 `cursor.com` 网页接口，因为 Cursor 未在 `api2.cursor.sh` 提供等价接口，此限制记入 `docs/01-baseline-audit.md` 的能力限制表。
- **证据**：`src/client.rs:193-219`（`sand_usage_status`）
- **问题**：把凭证发到 `cursor.com`（非 API 域名）扩大了凭证暴露面。虽然已在 `wasm.json` origins 白名单内，但不符合“域名最小权限”原则。
- **需求条款**：9.3
- **修法**：评估是否能改为 `api2.cursor.sh` 同等接口；若不能，在文档记录为已知权衡。

## 七、用量与错误（需求 10.x、11.x）

### P1-20 用量查询失败与额度耗尽未区分
**状态**：`FIXED`（阶段四）。新增 `usage::Partial`，四个可选来源逐个记账，报告输出 `partial: true` 与 `failedSources` 明细；未开启 `sandUsageLookup` 时该来源进 `skippedSources` 而非 `failedSources`。测试 `usage::tests::a_failed_optional_source_is_reported_not_silently_empty`。
- **证据**：`src/usage.rs:7-50`（`query()` 中 `unary_optional` 失败一律转 `None`）
- **问题**：必需接口 `GetCurrentPeriodUsage` 用 `unary`（失败即错，正确）；但 `GetHardLimit` / grants / sand / plan 四个可选接口失败全部塌缩为 `None` / 空数组，`parse()` 无法区分“确实没有”与“查询失败”。用户看到“无额度”时无法判断是真用完还是接口挂了。
- **需求条款**：10.2「查询失败 ≠ 额度耗尽」
- **修法**：为每个可选接口记录失败状态，并在报告里输出 `partial: true` 与明细。

### P1-21 13 类错误码未建立统一映射
**状态**：`FIXED`（阶段四）。新建 `src/codes.rs`：13 类分类常量 + 21 个错误码常量 + `category()`/`canonical()`/`for_kind()` 三个映射函数 + 5 个单测。`chat.rs`、`stream.rs`、`errors.rs` 全部改用常量，代码内无 `"cursor_*"` 字面量（`codes.rs` 的定义除外）。
- **证据**：`src/errors.rs` 全文件（现有 11 类 kind）
- **问题**：现有分类是 `partial_stream / append_unconfirmed / plugin_resource_limit / token_expired / client_version / quota_limited / rate_limited / capacity / content_blocked / request_invalid / fatal` 共 11 类，缺少需求点名的若干类（如用户取消、工具批次异常、协议错误），且错误码字符串散落在各模块（`cursor_partial_stream`、`cursor_stream_eof`、`cursor_append_unconfirmed`、`cursor_first_output_timeout`、`cursor_stream_idle`、`cursor_tool_batch_incomplete`、`cursor_empty_reply`、`cursor_connect_protocol`、`cursor_max_mode_required`）无集中定义。
- **需求条款**：十一
- **修法**：新建错误码常量表，补齐缺失类别，保持现有字符串不变以免破坏兼容。

## 八、工程与测试（需求 13.x、15.x、16.x）

### P0-22 `chat.rs` 与 `proto.rs` 零单测
**状态**：`FIXED`（阶段五）。`proto.rs` 新增 8 个帧解码/字段解析单测（帧长越界、批次越界、wire 标志、半帧保留、字段号越界、变长整数截断、非 UTF-8 替换、零长结束帧）。当前单测分布：`stream.rs` 19、`proto.rs` 8、`chat.rs` 5、`usage.rs` 6、`models.rs` 5、`codes.rs` 5、`errors.rs` 4、`client.rs` 3、`diagnostics.rs` 3、`auth.rs` 1，共 **59** 个。
- **证据**：两文件均无 `#[cfg(test)]`
- **问题**：最复杂的两个模块完全没有回归保护。上文列出的 P0-01、P0-02、P0-10、P0-11 全在这两个文件里，改了无法验证。
- **需求条款**：15.1
- **修法**：阶段二开始为每个修复配对单测，优先覆盖帧解码、工具批状态机、用量累加、超时判定。

### P2-23 无请求级诊断日志（受限于 C-02）
**状态**：`FIXED`（阶段五，受宿主能力限制的降级实现）。新增 `src/diagnostics.rs`：每次请求把计数与结果写入宿主 session 存储中的有界环形缓冲（容量 20、TTL 24 h），通过 `admin.action: diagnostics.recent` 读回。记录不含凭证/提示词/工具参数/回复正文。写诊断失败被显式吞掉（唯一允许处，注释说明理由），不影响请求本身。这不是“日志”，是在无日志通道（C-02）前提下能做到的最接近替代，已在文档中如实标注。
- **证据**：`src/chat.rs:877-888`（`cut_diagnostic` 仅在错误时拼接）
- **问题**：诊断信息只在出错时以字符串形式拼接进错误 message，正常请求不留下任何可观测痕迹。
- **需求条款**：十三
- **修法**：受限于无日志通道，将诊断统一为“仅在错误路径输出结构化尾部”；文档明记此限制。

### P2-24 死代码与过度授权的域名白名单（阶段六新增）
**状态**：`FIXED`（阶段六）。删除 `src/client.rs` 中无调用点的 `agent_url` 与 `AGENT_FALLBACK`；`wasm.json` 的 origins 由 4 项收紧为 2 项（`api2.cursor.sh`、`cursor.com`），移除 `www.cursor.com` 与 `agentn.global.api5.cursor.sh`。测试：`node --test tests/forward-wasm.mjs` 44 项全绿，`cargo test` 59 项全绿。
- **证据**：`src/client.rs:236-257`（`#[allow(dead_code)] pub fn agent_url`）、`src/client.rs:13`（`AGENT_FALLBACK`）、`wasm.json:19-24`
- **问题**：`agent_url` 服务于 Cursor 原生双向流方案，本插件走 HTTP 兼容路径后已无调用点，仅靠 `#[allow(dead_code)]` 存活；其常量指向的 `agentn.global.api5.cursor.sh` 仍留在 origins 白名单里，等于给一个永不使用的域名保留了网络许可。`www.cursor.com` 同样无任何代码引用。
- **需求条款**：九（域名最小权限）、十五（工程结构）
- **修法**：删除死函数与常量；origins 只保留真正会被请求的两个域。`src/auth.rs:149` 的 `allowed_hosts` 保留 `authenticator.cursor.sh`——它约束的是宿主登录 UI 的外部浏览器跳转，不是插件自身请求，二者不可互推（见 `docs/01-baseline-audit.md` C-08）。
## 九、0.2.1 追加（宿主日志发现）

### N-01 `classify` 的 `upstream_code` 类型违反宿主契约（P0）
**状态**：`FIXED`（0.2.1）。`src/errors.rs` 新增 `class()` / `grpc_code()` / `reset_hint()`，8 个返回点全部改为「gRPC 数字码或 `null`」并透传 `reset_at`。测试：`errors::tests::classification_envelope_matches_the_host_types`、`errors::tests::grpc_names_map_to_numbers_and_unknown_names_stay_null`、WASM 集成 `classify returns the host envelope types, never a string code`。
- **证据**：0.1.13 与 0.2.0 的 `src/errors.rs` 五处 `"upstream_code": code`，其中 `code = code_text(body)` 是**字符串**；宿主 `RawClassification` 的字段类型是 `Option<i64>`（宿主二进制内 `struct RawClassification with 5 elements`、`struct ErrorMetadata with 6 elements`，字段名 `upstreamCoderesetAtcredentialScoperetryAfterSecs`）。
- **问题**：上游未带 code 时输出空串 `""`，宿主 serde 报 `插件返回的错误分类无法解析：invalid type: string "", expected i64`，整条分类被丢弃 → 真实错误被宿主通用文案覆盖，且按 `retry_then_switch` 重试 3 次。宿主 `requests` 表 `row_id=8059`（`2026-12-02 18:16:01`，`cursor/auto`）：502、135 552 ms、`first_response_ms` NULL。同类错误也见于 halo-codex `row_id=6942`。
- **需求条款**：11「13 类错误码统一」与宿主 ABI 契约
- **修法**：`upstream_code` 只输出整数或 `null`；未识别的 gRPC 名字输出 `null`，不臆造数字。

## 十、0.2.x 生产稳定性完善（0.2.2）

核对方法见 `docs/archive/14-production-review.md`。以下 8 项全部由本轮源码复核或真实请求确认，均已修复并带测试。

### N-02 `classify` 的 `kind` 越出宿主枚举（P0）
**状态**：`FIXED`。`errors::host_kind()` 把 11 个内部 kind 映射进宿主四变体，`errors::host_view()` 只输出宿主反序列化的五个字段；`policy()` 另带 `detailKind`。测试：`errors::tests::every_plugin_kind_maps_into_the_host_enum` 等 3 项。
- **证据**：真实 502 返回 `插件返回的错误分类无法解析：unknown variant `partial_stream`, expected one of `quota_limited`, `token_expired`, `content_blocked`, `fatal``；宿主二进制 `struct RawClassification with 5 elements`。
- **问题**：宿主丢弃整份分类并用一行解析错误覆盖真实原因（与 N-01 同族：上次只修了 `upstream_code` 的类型）。

### N-03 `ToolCallState::ready()` 重置状态，重开续接闸门（P0，P0-07 的回归）
**状态**：`FIXED`。删除 `ready()`，改为不改状态的 `settled()`；无工具可发的批次返回 `Fail(cursor_tool_calls_unavailable)` 而不是谎报 `finish_reason="tool_calls"`。
- **证据**：`ready()` 在 `satisfied() >= expected && emitted.is_empty()` 时执行 `*self = Self::default()`；调用点 `src/chat.rs` 每条消息都只为副作用调用它。
- **问题**：全部拒绝的批次被清零 `observed` → `touched()` 变 false → 续接重新被允许，与 P0-07 相反。旧测试直接构造 `observed: true` 的批次，绕过了消息循环。

### N-04 零产出的传输切断被当成终态（P0）
**状态**：`FIXED`。新增 `EndDecision::Restart` 与 `silent_restart()`：调用方什么都没收到时重放同一请求（不拼接续写提示、不折叠上下文、`continues` 保持 0），受 attempt 预算约束。测试：`stream::tests::a_cut_before_any_output_restarts_within_the_attempt_budget` 等 5 项 + 集成 2 项。
- **证据**：真实单工具回合在 30 s 被上游切断（`peer closed connection without sending TLS close_notify`），`chars=0 calls=0`，客户端收到 502。
- **问题**：当时本机网络出口对上行静默约 30 s 即回收连接（C-11，**已于 2026-12-07 随网络出口修复消失；不是 Cursor 上游的固有寿命**），慢首 token 的请求必然失败，而调用方其实什么都没收到。

### N-05 `max_attempts` 是死配置（P1）
**状态**：`FIXED`。`max_attempts = min(max_continues + 1, MAX_ATTEMPTS_CEILING = 8)`。测试：`stream::tests::the_attempt_budget_follows_the_continuation_cap` + 集成 `a configured continuation budget above three is actually granted`。
- **证据**：`Timeouts::with_max_continues` 只改 `max_continues`，`max_attempts` 恒为 3；配置 5 时真实请求 `attempts=3 continues=2`。

### N-06 真实宿主读不到诊断环（P1，P2-23 的实质缺陷）
**状态**：`FIXED`（改通道）。每次请求把记录作为 SSE 注释 `: halo-cursor-diagnostics {json}` 发给调用方，成功与失败两条路径都发。测试：集成 3 项。
- **证据**：6 次成功对话后连续 8 次 `usage.query`，`/api/accounts/usage/snapshot` 的 `diagnostics` 恒为 `clientRequests=0 records=0`；宿主 `kv` 表无插件 session 键，插件目录无 state 文件（能力限制 C-09）。
- **问题**：`usage.query` 透传只在 stub 宿主成立，真实宿主跨 dispatch 不共享 session。

### N-07 结构化输出被续接（P1）
**状态**：`FIXED`。`RecoveryState::restricting(structured)` 直接拒绝续接，切断按 `cursor_partial_stream` 明确失败。测试：`stream::tests::a_structured_request_never_continues` + 集成 `a structured reply is never continued`。

### N-08 续接正文重复（P1）
**状态**：`FIXED`。`stream::trim_overlap` 按最长重叠前缀（≥8 字节，UTF-8 边界对齐）裁掉重发段；`ConversationState::tail` 提供裁剪窗口。

### N-09 MCP 目录握被当成「已应答的工具调用」（P0）
**状态**：`FIXED`。`handle_exec` 返回值由 `Option<Value>` 改为三态 `ExecOutcome::Call / Served / Refused`：只有 `Refused` 累加 `answered`，`Call` 才置 `observed`。测试：集成 `the MCP handshake never counts as an answered tool call`、`a handshake-only cut replays instead of failing the tool turn`。
- **证据**：真实单工具回合的 exec 只有字段 `[19, 36, 55]`（36 = MCP 目录，19/55 为上游新增的未知字段），插件应答后 `expected=1 answered=1 emitted=0`，`tool_batch_ready` 判定直接以 `cursor_tool_calls_unavailable` 收场。
- **问题**：`None` 同时表示「插件自己应答了」与「拒绝执行」，调用点用 `!has(EXEC_ENVIRONMENT)` 区分，于是 MCP 握手也被计为一次拒绝，批次在模型给出任何调用前就被判为「全被拒」。

## 十一、v0.2.3 专项（输出正确性、成本口径与模型兼容）

### N-10 GPT 系列的工具结果回传被改写了 id（P0）

**状态**：`FIXED`。`tools::expose_call_id` 只放行 `[A-Za-z0-9_.:-]` 的安全 id，其余（含换行）以 `halo_id_` 前缀 + 十六进制交给调用方；`tools::upstream_call_id` 在回传时还原成上游原始字节。测试：`tools::tests` 4 项 + 集成 `a call id the upstream issues with a newline is restored when the result returns`。

- **证据**：真实 `gpt-5.1`/`gpt-5.6-sol`/`gpt-5.5`/`gpt-5.4` 的「第二轮带工具结果」稳定失败，错误为 `invalid_argument: Unable to reach the model provider`；第二轮只回 assistant 的 `tool_calls`（不带 `role:"tool"`）则 200。上游 call id 实测为 `call_<hex>` + 换行 + `fc_<hex>`，Claude/Gemini 的 id 不含控制字符。
- **问题**：`src/tools.rs` 自 0.1.0 起把 id 里的换行替换成 `__` 再交给调用方，调用方回传后原样发给上游，上游按 id 匹配工具结果 → 匹配失败。由于形状仍合法，Claude/Gemini/Kimi 不受影响，缺陷长期潜伏。
- **测试口径**：仅在 stub 宿主上断言不可信，必须用真实 GPT 模型跑「工具 → 结果 → 第二轮作答」；`scripts/model-matrix.mjs` 的 `multitool`／`toolfail` 用例覆盖。

### N-11 纯推理回合被冷重放，慢思考任务结构性必败（P0）

**状态**：`FIXED`。`silent_restart` 增加「未发过推理」条件，`can_recover` 从「没写过正文就不续接」改为「完全没产出才不续接」，于是只推理过的回合走续接：`pending_reasoning()` 把已产生的思考折回上下文，下一轮接着想而不是从头想。测试：改写 `a_reasoning_only_cut_is_continued_and_stops_at_the_continuation_cap`、`a_thought_is_resumed_rather_than_replayed`，新增 `a_tool_turn_that_only_thought_is_still_never_continued`、`an_exhausted_budget_never_opens_another_request`，集成 `a cut during reasoning is resumed as thought instead of replayed cold`、`an exhausted continuation budget stops a thinking turn instead of looping`。

- **证据**：1200 字自计数任务连跑 3 次全部失败且完全一致——`content=0`、`reasoning≈7000`、`attempts=3`、`replays=2`、`upstreamCuts=3`、`endReason=transport_cut`；同一 prompt 降到 300 字（思考 <30 s）即成功。真实接口抓到的推理片段前后不重复，证明冷重放后确实从头再想，而不是接着上次。
- **问题**：0.2.2 把「没写过正文」等同于「什么都没发出去」。只推理过的回合被判定为零产出，走 `Restart` 冷重放：已发给调用方、已经计费的思考被丢弃，连接被本机出口回收（C-11，当时约 30 s）后再断，预算耗尽后必然 0 正文。慢推理模型 + 长任务因此结构性不可完成。该缺陷的修复与 C-11 无关：即使网络正常，冷重放丢弃已计费思考仍是错的。
- **代价**：只推理后不再直接失败，而是多花一次上游请求；额外消耗逐 attempt 记在 `attemptDetails` 并汇总进 `extraInputTokens`/`extraOutputTokens`。续接仍受 `maxStreamContinues`（默认 2）与 600 秒恢复预算约束。

其它 0.2.3 改动（详细数据见 docs/15 与 CHANGELOG）：

| 需求 | 改动 | 位置 |
| --- | --- | --- |
| 1 跨增量去重 | `ResumeFilter`：候选起点收敛、400 字节窗口、1.5 s 持有上限；`resumeDroppedBytes` 上报被删字节 | `src/resume.rs`、`src/chat.rs` |
| 3 attempt 级成本 | `attemptDetails`/`upstreamCuts`/`replays`/`usageMissing`/`tokenRefreshes`/`maxModeSwitches`/`recoveryWaitsMs` | `src/diagnostics.rs` |
| 4 慢推理续接 | 已发推理的回合不再冷重放，改走续接（把思考折回上下文）；预算耗尽后不再开新请求 | `src/stream.rs`、`src/chat.rs` |
| 6 协议边界 | `protocol::unsupported` 逐参数报告真实支持边界，影响正确性的项随首帧 notice 下发 | `src/protocol.rs` |
| 8 结构 | 按职责拆出 request/tools/recovery/resume 四个模块 | `src/*.rs` |

## 汇总


| 严重度 | 数量 | 编号 |
| --- | --- | --- |
| P0 | 15 | 01, 02, 06, 07, 10, 11, 17, 22, N-01, N-02, N-03, N-04, N-09, N-10, N-11 |
| P1 | 16 | 03, 04, 05, 08, 09, 12, 14, 16, 18, 19, 20, 21, N-05, N-06, N-07, N-08 |
| P2 | 4 | 13, 15, 23, 24 |
| 合计 | 35 | 0.1.13 基线 24 项 + 0.2.1 追加 N-01 + 0.2.2 追加 N-02…N-09 + 0.2.3 追加 N-10、N-11 |

## 实施顺序

按需求七阶段推进，每阶段只动该阶段的问题，独立提交：

| 阶段 | 处理问题 |
| --- | --- |
| 二·流式状态 | P0-01, P0-02, P1-03, P1-04, P1-05, P0-22（chat 部分） |
| 三·续接与工具 | P0-06, P0-07, P1-08, P1-09, P0-10, P0-11, P1-12, P2-13（均已完成） |
| 四·协议模型认证用量 | P1-14 ✅, P1-16 ✅, P0-17 ✅, P1-18 ✅, P1-19 ✅, P1-20 ✅, P1-21 ✅（均已完成） |
| 五·资源与日志 | P2-15 ✅, P2-23 ✅（降级实现） |
| 六·工程结构与回归 | P0-22 ✅、集成测试 44 项全绿、同实例回归 2 项、死代码与 origins 收紧 ✅ |
| 七·文档与发布 | CHANGELOG / 安装包 / SHA256 |