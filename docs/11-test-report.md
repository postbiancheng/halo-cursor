# 测试报告

## 0.2.8 授权回归（2026-12-14）

Rust 单元测试 149 项、WASM 集成测试 91 项全部通过。格式检查和原生、WASM 两个目标的 Clippy 检查通过。

- 模拟浏览器登录，核对账号保存和展示的时间。覆盖到期、12 小时、50 天、90 天、120 天截至 90 天，以及不透明令牌按 60 天估算。
- 模拟浏览器凭据在到期前被拒绝，验证对话不重复请求，用量查询返回 `account_origin_authorization_required`。服务端 503 保留原状态。
- 模拟 API Key 兑换新令牌，验证仅用新令牌重试一次。空白 Key 和浏览器账号不触发主动续期。

下文保留 0.2.7 及更早版本的测试记录。

## 一、总览

| 层级 | 数量 | 结果 | 命令 |
| --- | --- | --- | --- |
| Rust 单元测试 | 148 | 全通过 | `cargo test --locked --all-targets` |
| WASM 集成测试 | 87 | 全通过 | `node --test tests/forward-wasm.mjs`（先 `cargo build --locked --release --target wasm32-unknown-unknown`） |
| 格式检查 | — | 通过 | `cargo fmt --all -- --check` |
| 静态检查（host） | — | 0 warning | `cargo clippy --locked --all-targets -- -D warnings` |
| 静态检查（wasm32） | — | 0 warning | `cargo clippy --locked --target wasm32-unknown-unknown -- -D warnings` |
| 真实工具调用 | 12 用例 | 11 通过 / 0 失败 / 1 跳过 | `node scripts/tool-call-test.mjs` |
| 真实客户端任务 | 10 | 10 通过 | `bash scripts/client-check.sh`（OpenCode v2.1.4） |
| 输出完整性 | 6 用例 | 6/6 | `node scripts/output-integrity.mjs` |
| 续接上限阶梯 | 3 个任务 × 4–5 档 × 2–3 次 | 见 `docs/15` 第八节 | `node scripts/recovery-matrix.mjs` |
| 多模型矩阵 | 17 个模型/配置 × 3–5 任务 | 全通过（§4.4） | `node scripts/model-matrix.mjs` |
| 长期稳定性 | 32 请求（20 短 + 4 并发 + 8 长） | 31/32 = 96.9% | `node scripts/stability-test.mjs` |
| 并发 | 1/2/4/8 并发 + 8 并发用量查询 | 通过 | `node scripts/concurrency-test.mjs` |
| 长流冒烟 | 原生 1 目标 + 续接 1 段 | 原生如实报「未达成」（0.2.5 基线，故障网络）；0.2.6 网络恢复后见 §4.10 | `./scripts/smoke-local.sh` |
| 原生单连接长流验收 | 40/60/120/300 s ×3 + 4500 字 ×3 | **12/12 PASS**（0.2.6） | `bash scripts/native-acceptance.sh` |
| 客户端版本对照 | 3 个 `x-cursor-client-version` × 2 次 | 见 §4.7 | `node scripts/version-probe.mjs` |

各版本基线：0.1.13 为 14 / 1；0.2.0 为 45 / 43；0.2.1 为 62 / 45；0.2.2 为 83 / 64；0.2.3 为 113 / 81；0.2.4 为 136 / 83；0.2.5 为 143 / 87；**0.2.6 为 148 / 87**。

## 二、单元测试分布（148）

| 模块 | 数量 | 覆盖重点 |
| --- | --- | --- |
| `src/stream.rs` | 43 | 六类期限独立、结束判定全分支、续接预算与退避、结构化输出禁续接、零产出重启、仅推理转续接、工具批语义、用量下限 |
| `src/resume.rs` | 18 | 跨增量/跨帧去重、中文与 UTF-8 边界、字节与字符双下限、合法重复不被删、超窗口内容宁可多输出、持有到期释放、`flush` 不丢正文、`dropped` 计数 |
| `src/stop.rs` | 16 | 最早停止位置（含未完成的长标记）、重叠与前缀标记、跨增量、Unicode 字符边界、flush 释放未完成候选 |
| `src/errors.rs` | 9 | retry-after、鉴权/额度/内容分类、宿主四变体映射（`host_kind`/`host_view`）、gRPC 名字映射 |
| `src/proto.rs` | 8 | 帧长/批次越界、wire 标志、半帧保留、字段号越界、变长整数截断、非 UTF-8 替换、零长结束帧 |
| `src/protocol.rs` | 9 | 每个 OpenAI 参数的支持边界（`max_tokens`/`stop`/采样参数/`tool_choice`/`parallel_tool_calls`/`response_format`）、`stream_options` 只读 |
| `src/diagnostics.rs` | 7 | 记录往返、环有界、`output_ms`、额外 token 只计第 2 次之后的 attempt、快照形状、旧记录兼容 |
| `src/usage.rs` | 6 | 套餐窗口、On-demand、赠金、Grok Bot、可选来源失败记账 |
| `src/tools.rs` | 11 | 工具 id 可逆编码：安全 id 原样透传、含换行的 id 往返、已带标记的再次转义、调用方编造的 id 不改写、空 id 走兜底 |
| `src/models.rs` | 5 | 目录解析、variant 选择、未知模型标记 unlisted |
| `src/codes.rs` | 5 | 每个码归入已知分类、前缀与唯一性、kind 映射 |
| `src/chat.rs` | 7 | 参数解析拒绝非法 JSON、六类期限独立、续接判定不被转成失败、401 刷新只一次且只在首字节前 |
| `src/client.rs` | 3 | JWT 过期提示钳制、已过期不被推入未来、无有效载荷返回空 |
| `src/auth.rs` | 1 | 公开账号视图不泄露密钥 |

## 三、WASM 集成测试（87）

通过自建宿主桩（`hostRun`）在**真实 WASM 二进制**上跑完整转发路径。0.2.3 新增 17 项，其余为 0.2.2 及更早累积。

| 主题 | 代表用例 |
| --- | --- |
| 跨增量去重（新增） | 跨 delta 的重复只发一次、跨帧重复只发一次、无重复时原样发出、合法短重复保留、中文重复按字符边界裁剪、`resumeDroppedBytes` 与删掉的字节一致 |
| 慢推理（新增） | 仅推理时被切断 → 续接并折回思考（`continues=1, replays=0`）、预算为 0 时只发一次上游请求并如实报 `cursor_partial_stream` |
| 工具 id（新增） | 上游发出的含换行 id 回传时恢复成原始字节、调用方看到的 id 不含控制字符 |
| 停止序列与取消（0.2.5 新增） | 两种取消形态都不交付扣留正文与结束帧、失败时交付扣留的尾字节、命中停止序列只收尾一次且不续接、停止标记跨续接仍被识别 |
| 断流与重放 | 零产出切断重放同一请求（`attempts=2, continues=0`）、已发出工具调用后不重放、模糊的 append 失败不重放 |
| 工具批 | MCP 握手不计入已应答、只有握手就断流时重放、批次未完成不提前结束 |
| 续接 | 上限跟随配置（5 → 6 次 attempt）、退避序列 `[250, 500]`、结构化输出禁续接 |
| 诊断 | 成功/失败两条路径都把记录放在 SSE 注释里、记录不含 prompt 与凭据、切断后仍有记录 |
| 协议与资源 | 结束帧后仍有数据报错、gzip 帧、半帧保留、空读退避、5 MiB 请求体与 9 MiB 正文的上限 |

## 四、真实环境测试

### 4.1 真实工具调用（`scripts/tool-call-test.mjs`，`cursor/auto`）

**11 通过 / 0 失败 / 1 跳过**（0.2.2 基线同为 11/0/1，本轮无回归）。工具全部无副作用（只回显入参），不落盘 prompt 与参数。

> 0.2.6 说明：这一项此前在 `cursor/auto` 上稳定失败（`an undeclared tool is never invented`），根因是插件侧 N-16（上游用字段 3 声明「该调用已结束」时被旧守卫丢弃），不是模型问题——同一提示在 `claude-sonnet-4-5` 上复现 3/3，修复后 3/3 通过。0.2.6 的回归用 `HALO_CURSOR_TOOL_MODEL=claude-sonnet-4-5` 跑，结果同为 11/0/1，原失败项现为 `status=200 calls=0 finish="stop" chars=19`。

| 用例 | 结果 |
| --- | --- |
| 单工具调用完整、字段齐全 | PASS |
| 同回合两个工具调用，id 与参数各自正确 | PASS |
| 结果回传后给出答案 | PASS |
| 第二轮工具调用继续可用 | PASS |
| 中文、换行、引号参数原样到达 | PASS |
| 大参数不截断（1 775 字符，含 `END-MARKER-9f3a`） | PASS |
| 正文与工具调用同帧到达 | PASS |
| 工具失败结果不破坏回合 | PASS |
| 未声明的工具绝不编造 | PASS |
| 结果按 id 回到对应调用 | PASS |
| 用户取消后 provider 仍可用 | PASS |
| 批内断流 | SKIP：真实上游切断时机不可注入，确定性覆盖在 `tests/forward-wasm.mjs` |

### 4.2 真实客户端任务（`scripts/client-check.sh`，OpenCode v2.1.4）

隔离目录 `/tmp/halo-client-*`，按**任务结果**判分而不是按 HTTP 状态：**10 通过 / 0 失败**。

| 任务 | 判定依据 |
| --- | --- |
| 普通问答 | 回复 262 字节 |
| 长文（5 445 字节） | 需要续接，客户端仍拿到完整回复 |
| 长代码 | `fib.js` 打印 20 行 |
| 创建文件 | `notes.md` 含 alpha..gamma |
| 修改文件 | 第二行替换、第一行保留 |
| 多文件改动 | `main.js` 打印 5 |
| 跑测试并读结果 | `node --test` 通过 |
| 按失败结果修复 | 预置错误实现，修复后转绿 |
| 同一会话第二轮工具调用 | 追加 `multiply` 与用例，套件仍绿 |
| 用户取消 | 取消后下一次请求被正常服务 |

### 4.3 输出完整性（`scripts/output-integrity.mjs`）

不以 `finish_reason` 与 `[DONE]` 判成功，而是解析正文再校验结构：

| 用例 | 结果 |
| --- | --- |
| 连续编号（1..40） | PASS 819 字符，40 行连续 |
| 标记包围的长正文（≥1 200 字） | PASS 2 775 字符，标记间 2 757 字 |
| 可执行 JS 代码 | PASS 556 字符，`new Function` 解析通过 |
| Markdown 代码块 + 标题 | PASS 10 200 字符，2 个围栏、10 个标题；**用了 2 次续接（3 次 attempt）** |
| 多语言标记顺序 | PASS 1 450 字符，4 个标记各出现一次且顺序正确 |
| Python 模块 | PASS 911 字符，括号配对、含 `def` |

汇总：`cases: 6/6 verified`、`continuation: 1 case(s) needed it, 1 verified afterwards`、`upstream cuts: 2`。
脚本头部固定声明：续接**不是**无损恢复，脚本只能检出失败、不能排除失败。

### 4.4 多模型兼容性矩阵（`scripts/model-matrix.mjs`）

模型目录取自真实账号（`/v1/models` 里 halo-cursor 共 52 个模型，只有 `auto` 带 `cursor/` 前缀）。
任务：`chat`（短问答）、`longcode`（`Stack` + `balancedBrackets` + `module.exports`，需 `new Function` 解析且非空行 ≥30）、
`tool`（必须恰好 1 个调用、id 非空、参数可解析）、`multitool`（第二轮必须带出结果值）、`toolfail`（查不存在的 key，必须报告失败且不得编造数值）。

| 批次 | 模型 / 配置 | 任务 | 结果 |
| --- | --- | --- | --- |
| base | auto, claude-sonnet-4-5, gpt-5.1, gemini-2.5-flash, kimi-k3 | 5 | **25/25** |
| gpt | gpt-5.6-sol, gpt-5.5, gpt-5.4 | 5 | 15/15（修脚本判定后重跑 `toolfail` 3/3） |
| claude | claude-opus-5-5, claude-sonnet-5-5 | 5 | **10/10** |
| gemini | gemini-4-neon, gemini-3.8-flash | 5 | **10/10** |
| other | grok-4.7, glm-5.2 | 5 | **10/10** |
| 推理强度 | claude-opus-5-5@high, gpt-5.6-sol@xhigh, gemini-4-neon@low, kimi-k3@max | chat, tool | **8/8** |
| Max Mode | relay/gpt-5.6-sol-1m, claude-opus-5-5@300k | chat, longcode, tool | **6/6** |

工具调用 id 的形态差异同时被这条链路验证：Claude 为 `toolu_*`、Gemini 为 `0_tool_*`、Kimi 与 auto 为 `CallDynamicT*`/`call_*`（原样透传），
GPT 家族的上游 id 里带换行，对外显示为 `halo_id_<hex>`（N-10 的可逆编码），回传时还原成原始字节。
没有出现「模型不可用/权限不足/额度不足」的桶（DENIED / ABSENT / UNSUPPORTED 均为空）；`scripts/model-matrix.mjs` 已实现这三类单独记账，
用来避免把上游能力问题算成插件缺陷。

### 4.5 续接上限阶梯（`scripts/recovery-matrix.mjs`）

见 `docs/15` 第八节：四个短任务 60 次请求、4 500 字长文 10 次、2 600 字中长文 12 次。
结论是默认值保持 2 有数据支撑（cap 0/1 在中长文上 0/3，cap 2 3/3 且上游请求最少）。

### 4.6 长期稳定性（`scripts/stability-test.mjs`）

32 请求：31/32 任务成功（96.9%），TTFT p50 2 369 ms / p95 7 922 ms，`upstream cuts=9`、续接 8 次修复 7 次（88%），
`client=32 upstream=41`。唯一失败是上游新建连接 TLS 握手失败（`tls handshake eof`），详见 `docs/15` 第十一节。

### 4.7 客户端版本对照（`scripts/version-probe.mjs`，§7 原生长流）

同一宿主、同一账号、同一 prompt，只改插件声明的 `x-cursor-client-version`，并把 `maxStreamContinues` 设为 0（禁用续接）以暴露原生寿命：

| clientVersion | 次数 | 被切断 | 中位耗时 | 中位正文字符 |
| --- | --- | --- | --- | --- |
| 2026.09.26-dd393fe（插件默认） | 2 | 2 | 30 067 ms | 3 811 |
| 2026.11.22-e9042b2 | 2 | 2 | 30 117 ms | 3 738 |
| 2026.03.18-f6873f7 | 2 | 2 | 30 091 ms | 3 529 |

三个版本都在 30.07–30.12 秒被切断，说明连接寿命**不是**插件声明版本造成的，
而是上游/链路侧对单条连接的限制（C-11）。插件侧无法修复，见 `docs/13`。

### 4.8 慢推理与推理强度（`claude-opus-5-5` + `reasoning_effort=max`）

问题「1..1000 中不能被 2、3、5、7 整除的整数个数」：答复 `228`，与筛法算出的期望一致，
`attempts=1`、`continues=0`、`upstreamCuts=0`、`partial=false`、`endReason=end_frame`，耗时 10.1 秒（首包 4.8 秒，推理 335 字符）。
说明推理模式下插件不介入正文，思考内容以 `reasoning_content` 旁路发出。

### 4.9 长流冒烟（`./scripts/smoke-local.sh`，`HALO_CURSOR_NATIVE_DURATIONS=40`）

原生段（`maxStreamContinues=0`）：40 秒目标在 30.0 秒被 `peer closed connection without sending TLS close_notify` 切断，
插件 `attempts=1`、`continues=0`、无插件超时、宿主未重试 → 脚本记 `UNMET` 并以退出码 3 报 `SMOKE INCOMPLETE`，不打印通过。
续接段（`maxStreamContinues=2`）：继续输出到 `end_frame`，客户端拿到完整回复。

### 4.10 原生单连接长流验收（`bash scripts/native-acceptance.sh`，0.2.6，网络恢复后）

`maxStreamContinues` 临时设 0，模型 `claude-opus-5-5`，每档 3 次。判定同时要求：插件 `attempts=1`、`continues=0`、
宿主 `attempts=1`、`endReason=end_frame`、`partial=false`、输出完整、**上游响应流实际持续达到目标时长**。

| 目标 | 结果 | 单连接 attemptMs（3 次） | 正文跨度 | 字符数 |
| --- | --- | --- | --- | --- |
| 40 s | 3/3 PASS | 64 195 / 68 821 / 75 758 ms | 58.2 / 61.1 / 69.8 s | 7 471 / 8 254 / 8 872 |
| 60 s | 3/3 PASS | 76 642 / 89 537 / 80 111 ms | 70.9 / 81.8 / 69.9 s | 11 254 / 11 242 / 9 811 |
| 120 s | 3/3 PASS | 148 364 / 172 337 / 145 607 ms | 133.6 / 156.6 / 138.2 s | 20 341 / 20 577 / 19 344 |
| 300 s | 3/3 PASS | 308 367 / 443 808 / 388 097 ms | 287.2 / 433.2 / 373.2 s | 46 384 / 66 018 / 57 452 |
| 4500 字任务 | 3/3 PASS | 123 098 / 102 027 / 98 226 ms | 110.4 / 80.1 / 76.3 s | 8 086 / 6 096 / 5 704 |

以上为 `results/native-acceptance-20261207-132313.log`（v0.2.5）。**0.2.6 修复后同脚本重跑 15/15 PASS**（`results/native-acceptance-20261207-1618.log`）：

| 目标 | 结果 | 单连接 attemptMs（3 次） | 字符数 |
| --- | --- | --- | --- |
| 40 s | 3/3 PASS | 60 117 / 64 228 / 61 258 ms | 6 890 / 8 299 / 7 057 |
| 60 s | 3/3 PASS | 87 226 / 87 346 / 111 372 ms | 10 914 / 10 487 / 10 800 |
| 120 s | 3/3 PASS | 243 759 / 193 312 / 171 417 ms | 27 051 / 22 357 / 23 665 |
| 300 s | 3/3 PASS | 339 798 / 339 433 / 352 366 ms | 50 827 / 52 644 / 50 033 |
| 4500 字任务 | 3/3 PASS | 92 236 / 106 666 / 107 920 ms | 5 679 / 6 820 / 6 399 |

两次跑批均为 `pluginAttempts=1`、`continues=0`、`hostAttempts=1`、`endReason='end_frame'`、`partial=False`、`status=200`、`finish='stop'`。

脚本结尾输出 `NATIVE ACCEPTANCE PASS: every target ran on one upstream connection, with no continuation and no host retry.`
判定口径的两处防作弊设计：
1. 时间量度用**整个上游尝试的墙钟**（`attemptDetails[0].ms`），不用正文跨度——后者扣掉首包等待后会把刚过目标的连接误判为未达标。
2. 模型提前自然结束记 `EARLY`（未覆盖目标时长），既不算通过也不算断流失败，因此不能用「等够时间」冒充长流。

## 五、测试有效性审计

用户要求「不得靠改测试预期掩盖实现缺陷」，也要求区分「只覆盖新增方法」与「真的覆盖缺陷」。本轮记录如下。

### 5.1 被修正的判定口径（脚本侧，不是放宽）

| 问题 | 修法 | 影响 |
| --- | --- | --- |
| 续接阶梯只看字符数下限 | 长文必须同时有 `BEGIN-BODY` 与 `END-BODY`，编号必须 40 行，代码必须能被 `new Function` 解析 | 第一版把「30 009 ms 时已有 2 636 字」判成通过，修正后同一现象判失败（`no END-BODY marker (truncated body)`） |
| `toolfail` 判定只认「找不到/没有/无法/失败」 | 补上「不存在」「未知」「未找到」「no such」等表述 | gpt-5.6-sol 的「不存在 key `gamma`」与 gpt-5.5 的「未知 key」曾被判 FAIL；修正后 3/3 通过——这是**脚本**缺陷，不是模型兼容性缺陷 |
| 稳定性报告曾把「最终以断流失败的请求数」当断流次数 | 改为按 attempt 汇总 `upstreamCuts` | 0.2.2 报 2 次，0.2.3 同规模报 9 次：被续接修好的切断此前从未被计入 |
| `version-probe.mjs` 未设环境变量时版本列表为空 | 默认把「插件当前声明的版本」和两个候选取值一起比 | 首轮曾 0 次运行却打印表头 |

### 5.2 被改写的既有断言

| 断言 | 原期望 | 新期望 | 理由 |
| --- | --- | --- | --- |
| 仅推理回合被切断 | `Restart`（冷重放） | `Continue`（续接并折回思考） | N-11 实测：冷重放会把已产生的思考丢掉，慢模型因此永远完不成 |
| 零产出 EOF | `attempts === 1` | 显式设置 `maxStreamContinues: 0` 再断言 | 零产出现在本来就会重放（N-04），旧断言依赖默认预算 |
| 有输出的流空闲 | `STREAM_IDLE` | `PARTIAL_STREAM` | 已有输出时报「流空闲」会误导 |
| 续接上限默认 32 | 固定 `attempts=3` | 按配置派生（5 → 6） | N-05：配置 5 曾只给 3 次 |

保持不变的关键语义（说明没有为了通过而放宽）：`an ambiguous initial append is not replayed`（无法确认的 append 绝不重放）、
`a cut that reached the caller never restarts`（调用方已收到内容就不重放）、结构化输出永不续接。

### 5.3 新增缺陷的测试是否真的覆盖缺陷

| 缺陷 | 回归测试 | 在旧构建上是否失败 |
| --- | --- | --- |
| N-10（GPT 工具 id 被改写） | `a call id the upstream issues with a newline is restored when the result returns` + 5 个单测 | 是：旧代码把换行替换成 `__`，回传后上游匹配不到结果 |
| N-11（仅推理冷重放） | `a cut during reasoning is resumed as thought instead of replayed cold`、`a_thought_is_resumed_rather_than_replayed` | 是：旧代码返回 `Restart` |
| 跨增量重复（需求 1） | `a repeat split across deltas is not streamed twice`、`a Chinese repeat split across deltas is dropped on character boundaries` | 是：旧实现只在首个 delta 比较一次，跨增量重复会整段输出两遍 |
| 去重误删风险（需求 1） | `a legitimate short repeat survives a resume`、`a_repeat_longer_than_the_window_is_capped` | 否（是防回归用例，保护「宁可重复不删真内容」） |

## 六、未覆盖与限制

- **真实上游的批内断流**：切断时机不可注入，只能由 `tests/forward-wasm.mjs` 覆盖（已在工具调用套件里标 SKIP）。
- **DSH 桌面客户端任务**：本机没有可脚本化的 `dsh` CLI，桌面端只能人工验收。0.2.6 用 DSH 子代理在隔离工程 `/private/tmp/dsh-accept2` 跑通「多文件读取 → 代码修改 → 执行测试 → 按失败修复」，并经 `relay/gpt-5.6-sol-1m` 落到 `provider=halo-cursor`（已在宿主 `requests` 表核对 provider 字段）；但同批另一次任务实际落到 workbuddy 渠道，**不算本插件证据**。长上下文、用户取消、多轮会话仍未在桌面端人工验收，记为 `docs/13` 的 C 类，**人工验收清单见 `docs/13` J.4**（2026-12-08 收尾时固化，不再重复跑自动化替代）。
- **官方 Cursor 客户端对照**：`cursor-agent` 非交互认证不可用，宿主账号凭据加密存储无法旁路（C-12、C-13）；改用「同版本组内对照 + 跨 provider 宿主记录」代替。
- **原生 40 秒以上单连接长流**：0.2.5 之前的记录（连接被本机网络出口每约 30 秒回收即 C-11、脚本如实报 `SMOKE INCOMPLETE`）采于故障网络，保留为历史；2026-12-07 网络出口修复后 40/60/120/300 s 与 4500 字任务 12/12 单连接 PASS，见 §4.10。
- **跨平台 wasm 哈希差异**：aarch64-darwin 与 x86_64-linux 生成代码不同，校验以 `.build-info` 的 git_commit 与 `.sha256` 为准。
- **宿主 RSS**：插件读不到，`docs/16` 只给自身缓冲上限与实测线性内存，不称为内存占用测试。

### 6.1 首字延迟（TTFT）的口径（2026-12-08 收尾约定）

TTFT 在本仓库是**性能观察指标，不是缺陷指标，也不是门禁**。

- 0.2.6 实测 ttft50 为 7 904 ms / 26 257 ms / 18 989 ms（三阶段），远高于 0.2.3 的 2 065 ms。专项探测（`docs/15` 12.1）证明 `first_reasoning ≈ first_content`（5 次样本 4.47/4.47、4.52/5.0、6.03/7.56、7.16/9.35、5.64/5.64 s），即延迟来自**上游首包与推理模型路由**，不是插件排队；脚本本身只统计第一个正文增量（`scripts/stability-test.mjs:247-249`），推理模型的思考时间天然计入 TTFT。
- 因此：只有当模型、推理强度、账号、网络四项变量被严格控制、且能证明插件自身引入排队或额外往返时，才把 TTFT 上升当作缺陷处理并优化。
- 现行基线值保留在 `docs/15` 第十二节，作为后续对比的参照，不作为「超了就要修」的阈值。
