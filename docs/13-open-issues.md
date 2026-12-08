# 未解决问题与能力限制清单（0.2.7）

本文件如实列出**本轮整改后仍然存在**的问题与长期维护约定。区分三类：

- **A. 宿主/SDK 能力限制**：第三方限制，本插件无法修复，只能降级。
- **B. 有意的行为取舍**：修了问题但选了「报错优于静默」的方向，代价明确。
- **C. 未做/超出范围**：本轮未处理，或按需求边界不该处理。

---

## A. 宿主与 SDK 能力限制（不可修复，只能降级）

| 编号 | 限制 | 影响 | 现有降级 | 依据 |
| --- | --- | --- | --- | --- |
| C-01 | SDK 无并发读接口，`Response::read()` 是单连接串行阻塞读 | 无法做真正独立的异步心跳线程 | 心跳与读循环在同一循环内，但**独立记账**：失败不立即判死，连续超过阈值才判流死 | `sdk/src/http.rs:246-253` |
| C-02 | SDK 无日志类 host 方法 | 无法输出结构化运行日志 | 每次请求把 `Record` 作为 SSE 注释 `: halo-cursor-diagnostics {json}` 发给调用方（成功与失败都发），同时保留 session 环形缓冲供 `admin.action` 读回 | `sdk/src/lib.rs` 方法表；`docs/14` N-06 |
| C-03 | 宿主不提供请求级取消回调，只能观察到上游 499 | 用户取消依赖上游状态码 | 499 映射为 `cursor_cancelled`（不再变成 502） | 实测 |
| C-04 | Grok Bot 用量只在 `cursor.com` 网页接口，无 `api2.cursor.sh` 等价接口 | 要查该额度就必须带 cookie 请求网站域名 | 改为默认关闭的 `sandUsageLookup` 开关；关闭时不发请求，并在 `skippedSources` 标注 | 需求 9.2 |
| C-05 | 上游 Cursor 的 proto 定义非公开，字段号靠逆向 | 字段号可能与未来上游变化脱节 | 字段号集中到 `src/proto_fields.rs`，单点可改 | 需求 7.1 |
| C-06 | 无 WASM 级内存/CPU 计量接口 | 插件读不到宿主 RSS，也无法在运行时自检 | 两层自证：入口处显式上限（`docs/16`），以及测试里实测 `instance.exports.memory.buffer.byteLength`（3 MiB 请求后恒为 28.6 MiB）。不把编译期断言或声明值当内存占用测试 | 需求 12 / §8 |
| C-07 | `session.*` 属 ABI 基础通道，`wasm.json` 的 `requires` 无需声明 | — | 已核对 SDK 源码与同级插件（halo-codex、trae），确认非契约缺口 | 阶段六复核 |
| C-08 | `origins` 与 `allowed_hosts` 语义不同 | 收紧 origins 不影响登录跳转 | `origins` 只列插件自身发请求的 2 个域名；`allowed_hosts` 保留 4 项供宿主登录 UI 约束浏览器跳转 | 阶段六复核 |
| C-09 | 宿主 session 存储不跨 dispatch 共享 | 插件写进 session 的诊断环，另一次调用（如 `usage.query`）读不到 | 诊断改为随调用方自己的流下发（C-02 的 SSE 注释）；`usage.query` 里的快照只在同实例场景有意义 | 实测：6 次真实对话后 8 次 `usage.query` 恒为 `clientRequests=0` |
| C-10 | `memory_mib` / `concurrency` 无契约文档 | 无法据此推导单实例真实上限 | 只把 `memory_mib` 当声明预算，不除以并发；插件用自身缓冲上限 + 实测线性内存自证（`docs/16`） | SDK checkout 中除 manifest 外无 `memory_mib` 说明 |
| C-11 | **本机网络出口对「客户端→服务端应用层上行静默」约 30 s 即回收**，与 Cursor 服务端协议无关。**2026-12-07 网络出口修复后已不复现** | 修复前：单条 RunSSE 连接无法承载长时间生成，4500 字任务在续接上限 0/1/2/3/5 下都完不成。修复后：同一插件零改动，40/60/120/300 s 四档各 3 次全部单连接 `end_frame` 完成，4500 字任务 3/3 一次生成内完成 | 生成级续接作为一等机制（预算 0–5、有界退避、去重裁剪、计费可见）**保留不删**；网络已恢复，原生单连接长流验收转为常态门禁 | 历史取证：独立 HTTP/1.1、HTTP/2、WebSocket 对照实验均复现 30 s 回收（`experiments/transport-probe/docs/transport-architecture.md` §1–§3），静止 30.01 s 被切时空闲仅 0–49 ms，同一宿主 h2 PING 保活实测 300.35 s，出口侧取证见 `experiments/transport-probe/docs/egress-comparison.md`。恢复后对照：h1 SSE 零上行 300.12/300.11/300.01 s、api2.cursor.sh h2 acks-only 300.50/300.52/300.52 s、原生验收 12/12 PASS（`results/network-baseline-20261207-140609.log`、`results/native-acceptance-20261207-132313.log`） |
| C-12 | 宿主 `accounts` 表的凭据是加密存储（`data` 列 28 KB、非 JSON） | 无法取出 access token 直连 `api2.cursor.sh` 做旁路对照，也无法在插件外复现原生连接寿命 | 只用插件自己的请求做对照实验（`docs/11` 第 4.7 节按 `clientVersion` 分组，三个版本都在 30.07–30.12 秒被切断），结论限定在插件可控范围 | 不解密宿主凭据是正确边界，未尝试绕过 |
| C-13 | 官方 `cursor-agent` 的非交互认证不可用（`-p` 与 `--list-models` 都报 `Authentication required`），桌面端 Cursor 也无脚本接口 | 无法用官方客户端做同网络环境的长流对照组 | 改用同一宿主、同一账号、只改 `x-cursor-client-version` 的组内对照；跨 provider 的宿主 `requests` 记录证明宿主 HTTP 通道不限长（halo-cursor 最长 860 748 ms、raccoon 304 528 ms） | `docs/11` 第 4.7 节 |
| C-14 | 续接那一次的上行 append 可能新建 TLS 连接且握手失败（实测 `tls handshake eof`） | append 是否送达无法确认，重放有重复计费风险 | 视为模糊失败，不重放，如实返回 `partial`；32 次稳定性运行里出现 1 次，续接修复率 88% | 宿主 row 10249（2026-12-03 11:37:52）；`tests/forward-wasm.mjs` 的 `an ambiguous initial append is not replayed` 固定该语义；是否改为「新建连接有界重试一次」属策略取舍，本轮不做 |
| C-15 | 宿主 reqwest **未编译 HTTP/2**：二进制无 `hyper-1.11.1/src/proto/h2`、无 `h2::client`、无 `http2_keep_alive*`，只有 `http2 feature is not enabled` 文案与 `conn/http1.rs`；`script.http.open` 与 SDK 均无 protocol/ALPN/keepalive 字段 | 插件无法把 RunSSE 放到 h2 上，也无法在 h1 上发 PING；C-11 的「连接级保活」在插件侧**不可实现** | 只能用生成级续接；已整理最小宿主功能需求（编译 http2 feature、暴露 protocol 参数、映射 `http2_keep_alive_interval/timeout/while_idle`、回传实际协商协议），见 `experiments/transport-probe/docs/h2-keepalive-feasibility.md` | 宿主二进制字符串取证；SDK `sdk/src/http.rs:184-219`；上游 `api2.cursor.sh` 实测 ALPN 接受 h2（TLSv1.3） |
| C-16 | Cursor `AgentService.RunPoll` 在官方客户端**只有声明、0 调用点**；实机验证后确认它是**控制/保活通道而非数据通道**：只返回 `UPDATE_HEARTBEAT`（字段 13）与 KV 请求，正文恒 0 字节；且用同一 `request_id` 调用会**夺走 RunSSE 的正文** | 短轮询不能替代 RunSSE，也不能用于断流后续读正文 | **路线已终止**（命中任务书两条停止条件）。实验构建隔离在 `experiment/runpoll` worktree（版本 0.2.6），正式插件零改动；实测详见 `experiments/transport-probe/docs/runpoll-poc.md` | 20 次连续 poll 正文恒 0；同 id Poll 6/6 次让正文消失、独立 id 3/3 次正文 688–734 B 正常；seqno 每条 poll 从 0 重开（无服务端消费游标）；生成结束后用 RunPoll 续读 4/4 次无响应头 |
| C-17 | WASM 出站白名单是 `https_exact_origins_no_redirects`，`origins` 为**安装期静态声明**：拒绝通配符、路径与明文 `http://`，宿主无运行时增补 origin 的接口，且 WS 与 HTTP 共用同一份 `origins` | 插件无法连接用户自建/自部署的 WSS bridge（除非自行改 `wasm.json` 重打包）；「本地一键 bridge」不成立。另：宿主只信任公网 CA（回环自签证书实测 `CaUsedAsEndEntity` → `UnknownIssuer`），且插件必须把 access token 交给 bridge | **不采用 WebSocket Bridge 路线**；保留 C-15（宿主开 h2）。WS 能力本身已实测成立：文本+二进制全双工、每 15 s 一帧保持 306.43 s、静默 29.70 s 被切（与 h1 同判据） | `experiments/transport-probe/docs/ws-bridge-feasibility.md`；原始输出 `results/ws-bridge-20261207.log` |
| C-18 | 换出口客户端对照：**用户已把 Loon 换成 Surge for Mac 后重做，30 s 回收依旧**。h1 SSE 零上行 30.26/30.01/30.01 s；经 Surge HTTP 代理 6152 与 SOCKS5 6153 均 30.01 s；WS 真静默（`WS_NO_PONG=1`）29.60/29.62/29.65 s；h2 acks-only 30.22 s ×3；仅 h2 带 10 s PING 存活 300.15/300.32/300.77 s。Loon 组同判据为 30.01/30.01/30.02 s、WS 29.55 s、h2 acks-only 30.31 s | **换客户端不解决 C-11**：判据是「该 TCP 连接上是否有客户端→服务端上行应用层字节」，与客户端实现、接入模式（TUN/HTTP 代理/SOCKS5）、协议（h1/h2/WS）均无关。变量说明：Loon 基线走 `JP_BW`（日本），Surge 实测出口 <exit-ip> 为洛杉矶 DMIT（`US_DM`），属「客户端+节点」双变量，但同客户端内 h1/h2/WS/三种接入模式全部复现，节点差异不足以解释 | 保留生成级续接 + 等宿主 h2（C-15）；「同客户端换节点」的判别器仍可按 `egress-comparison.md` 人工执行 | `experiments/transport-probe/docs/egress-comparison.md`、`results/surge-matrix-20261207-094754.log`、`results/surge-supplement-20261207-105311.log`、`results/egress-baseline-20261207.log` |

## B. 有意的行为取舍（修了，但代价明确）

| 项 | 0.1.13 行为 | 0.2.0 行为 | 代价 | 理由 |
| --- | --- | --- | --- | --- |
| 工具批无声明计数 | 静默 30 s 后当作批次结束 | **永不**靠静默结束，只认上游声明的计数；无计数则等结束帧，超时按 `cursor_stream_idle` 报错 | 上游若从不发计数也不发结束帧，用户要等 90 s 才看到错误（而不是 30 s 后拿到可能被截断的结果） | 需求 5.2：静默推断会丢半截回复且 `finish_reason` 撒谎。报错优于静默丢数据 |
| `maxStreamContinues` 默认值 | 32 | **2** | 断流续接次数减少，长回复遇到多次断流会更早失败 | 需求 4.2：默认 2、上限 5，防止多层重试放大 |
| Max Mode 自动切换 | 静默自动切换并计费 | 默认**不**切换，报错说明原因；用户开启 `autoMaxMode` 才切换一次并注明计费变化 | 遇到需要 Max Mode 的请求会先失败一次 | 需求 8.2：不得静默改变计费档位 |
| Grok Bot 用量查询 | 默认查询 | 默认**不查**（`sandUsageLookup=false`） | 默认看不到该额度 | 需求 9.2：不在无必要时向网站域名发送凭证 |
| 续写上下文回填 | 每轮 push 完整 partial 文本 | 只 push `continued_from` 之后的**增量** | — | 需求 4.5：防上下文膨胀 |
| 仅推理后断流 | 会续接 | 0.2.2 默认**不续接**；0.2.3 起改为**续接**，把已产生的思考折回上下文继续，而不是冷重放 | 慢思考回合会多花一次上游请求；续接仍受 `maxStreamContinues` 与恢复预算约束 | 实测：冷重放会丢弃已付费的思考并从头再想，1200 字任务连跑 3 次全部 0 正文；改动后同一类任务可完成（见 `docs/15` 第 3 节） |
| 零产出断流 | 直接 502 | 重放同一请求（不是续接：不折叠上下文、不加续写提示、`continues` 不变），受 attempt 预算约束 | 同一个慢首包请求最多被上游消耗 `max_continues+1` 次 | 上游 30 s 断连让「什么都没产出」成为常态，直接失败会使慢思考请求必然失败 |
| 续接默认值 2 与实测需求的差距 | — | 默认 2（需求 4.2 指定）、上限 5 | 一次 6 779 字符的真实回复需要 **4 次续接（5 次上游请求）**；默认值下同样回复会在约 4 000 字符处如实报 `cursor_partial_stream` | 偏好编码智能体长任务应把 `maxStreamContinues` 调到 5；0.2.2 起错误消息直接给出该建议 |

## C. 未做 / 超出范围

| 项 | 说明 | 为何未做 |
| --- | --- | --- |
| 单实例内并发 | 未测试也未支持 | 宿主按 `concurrency: 8` 起**多实例**，单实例内并发不在 ABI 契约内 |
| 登录流程端到端自动化 | 未做 | 需要人工在浏览器完成 OAuth，无法自动化；`allowed_hosts` 已保留完整清单 |
| 真实上游异常路径 | 无法按需复现 | 31 秒 close_notify、容量错误、Max Mode 错误都是概率性的；由桩测试覆盖，已在 `docs/10` 明确区分「真实已验证」与「仅桩验证」 |
| 批内断流（真实上游） | `scripts/tool-call-test.mjs` 里标记为 SKIP | 无法在真实上游的指定时刻注入切断；确定性覆盖在 `tests/forward-wasm.mjs` |
| DSH 桌面客户端任务验收 | 0.2.6 已部分补齐（非人工点击） | 本机没有可脚本化的 `dsh` CLI，桌面端仍需人工在模型选择器里切换。0.2.6 用 DSH 子代理在隔离工程（`/private/tmp/dsh-accept2`：读四文件 → 新增 `to_query` → 补 3 个测试 → pytest 5 passed → 核验磁盘内容）跑通了「多文件读取 + 代码修改 + 执行测试 + 按失败修复」链路，**且经 `relay/gpt-5.6-sol-1m` 落到 `provider=halo-cursor`**（已在 `requests` 表核对 provider 字段）。但另一次同类任务（`/private/tmp/dsh-accept`）实际落到 workbuddy 渠道，**不算本插件证据**——判定 DSH 验收是否有效必须先查宿主 `requests` 的 `provider` 字段。长上下文、用户取消、多轮会话仍未在 DSH 桌面端人工验收 |
| 单实例内并发 | 未做 | 宿主按 `concurrency: 8` 起多实例；真实并发脚本验证的是 1/2/4/8 个并行客户端请求 |
| 图片能力 | `capabilities.images = false` | 上游对话协议未提供图片输入通路，本轮不改协议 |

## D. 与需求的偏差说明

| 需求条款 | 本轮做法 | 偏差 |
| --- | --- | --- |
| 3.3「不得 busy-poll 烧 fuel」 | 已核对 `client::back_off_empty_read` 用 `sdk::sleep` 指数退避 50 ms→1000 ms | 无偏差 |
| 3.3「SDK 不支持并发读写时不得声称真异步心跳」 | 文档与代码注释均写明「心跳与读循环串行，仅记账独立」 | 无偏差，未声称异步 |
| 12「128 MiB 资源上限」 | 不再用「声明值 ÷ 并发」推导上限（C-10）；改为入口显式上限 + 实测线性内存 28.6 MiB 稳定 | 无偏差，且不再把编译期断言称为内存测试 |
| 13「请求级诊断日志」 | 因 C-02 无日志通道，降级为诊断环形缓冲 | **降级**，已如实标注，未说成日志 |
| 4「工具调用后与仅推理后默认禁止续接」 | 工具调用后仍禁止续接；仅推理后**改为续接**（0.2.3） | **有意偏差**：冷重放会丢弃已付费且已展示的思考，使慢推理任务结构性必败；代价（多一次上游请求）已计入 `extraInputTokens`/`extraOutputTokens` |


## G. 0.2.2 与 0.2.3 新增修复（0.2.1 之后发现，详见 docs/archive/14-production-review.md 与本文件 F 节格式）

| 项 | 问题 | 修法 | 验证 |
| --- | --- | --- | --- |
| **N-02（P0）** | `errors::classify` 的 `kind` 越出宿主四变体枚举（`quota_limited/token_expired/content_blocked/fatal`），宿主丢掉整份分类并显示解析错误 | `host_kind()` 映射 + `host_view()` 只输出宿主反序列化的 5 个字段；`policy()` 另带 `detailKind` | 单测 3 项；真实 502 不再出现「无法解析」 |
| **N-03（P0）** | `ToolCallState::ready()` 重置状态，使全部被拒的工具批重新打开续接闸门（P0-07 回归） | 删除 `ready()`，改 `settled()`；无工具可发时返回 `cursor_tool_calls_unavailable` 而非谎报 `finish_reason=tool_calls` | 集成用例 + 真实工具套件 |
| **N-04（P0）** | 零产出的传输切断被当终态，慢首包请求必然 502 | `EndDecision::Restart`：调用方什么都没收到时重放同一请求，不折叠上下文、不加续写提示 | 5 个单测 + 2 个集成用例；真实单工具回合由 502 变为成功 |
| **N-05（P1）** | `max_attempts` 恒为 3，配置 5 实际只给 3 次（死配置） | `max_attempts = min(max_continues + 1, 8)` | 单测 + 集成用例 |
| **N-06（P1）** | 真实宿主读不到诊断环（C-09） | 诊断随调用方的流以 SSE 注释下发，成功与失败都发 | 3 个集成用例；真实切断请求仍带记录 |
| **N-07（P1）** | 结构化输出（`response_format`）也被续接，可能破坏 JSON | `RecoveryState::restricting(structured)` 直接拒绝续接 | 单测 + 集成用例 |
| **N-08（P1）** | 续接后重复上半段正文 | `stream::trim_overlap` 按最长重叠前缀裁剪（≥8 字节、UTF-8 边界） | 单测 2 项 + 集成用例 |
| **N-09（P0）** | MCP 目录握手被计为「已应答的工具调用」，模型还没给出调用就被判「全被拒」 | `handle_exec` 三态 `ExecOutcome::Call/Served/Refused`，只有 `Refused` 累加 `answered` | 集成用例 2 项；真实单工具回合恢复 200 |
| 资源码（§8） | 请求体/帧超限只报 CONNECT_PROTOCOL 或裸 413，调用方无法区分「上游坏了」与「超出本实例缓冲」 | 两处改为 `cursor_plugin_resource_limit`，消息带真实上限 | 3 个新集成用例 + 1 个线性内存用例 |
| 故意中止被改名（§11） | 首字节之后任何错误都被重写成 `cursor_partial_stream`，资源上限与非法工具参数的真实原因被抹掉 | 资源上限、非法工具参数、工具全被拒保留自己的码 | 集成用例 |
## E. 结论

- 39 个已确认问题（0.1.13 基线 24 + 0.2.1 追加 N-01 + 0.2.2 追加 N-02…N-09 + 0.2.3 追加 N-10 + 0.2.4 追加 N-12…N-15 + 0.2.6 追加 N-16）全部修复，无未处理的 P0。
- A 类 13 项是第三方限制，全部有明确降级方案或明确边界，且已在文档中如实标注，未把降级说成根因修复。
- B 类 8 项是有意取舍，代价逐条写明。
- C 类 7 项未做，原因逐条写明。
- 0.2.1 追平了 0.2.0 结论里点名的两项后续跟进（`recovery_budget_ms`、zip 可复现），并修掉一个当时没被发现的宿主契约违例（见 F 节）。
- **2026-12-08：七阶段专项与 C-11 专项已正式关闭，v0.2.6 为新的稳定基线**，此后进入实际使用与缺陷驱动的维护模式（第 6–10 条的约定见 J.3）。C-11 的根因是本机网络出口故障而非 Cursor 上游行为，残留的过时口径已统一修订（J.1）。

## F. 0.2.1 新增修复（0.2.0 之后发现）

| 项 | 问题 | 修法 | 验证 |
| --- | --- | --- | --- |
| **N-01 契约违例（P0）** | `errors::classify` 把 gRPC 状态**名字**写进 `upstream_code`。宿主按 `Option<i64>` 反序列化，收到空串 `""` 时报 `插件返回的错误分类无法解析：invalid type: string "", expected i64`，**丢弃整个分类**并改用宿主文案重试 3 次。宿主 `requests` 表 row_id=8059（`2026-12-02 18:16:01`，model `cursor/auto`）正是此错：502、135 552 ms、first_response_ms 为 NULL。同一错误也出现在 halo-codex 的 row_id=6942，属共同违反的宿主契约，非 cursor 独有。 | `src/errors.rs` 新增 `class()` 统一封装：`upstream_code` 走 `grpc_code()`（17 个标准 gRPC 名字→数字，**未识别即 null**，不臆造），新增 `reset_hint()` 从 body 提取 `reset_at/resetAt`。8 个返回点全部改走 `class()`。 | `cargo test` 62 passed（含 `classification_envelope_matches_the_host_types`、`grpc_names_map_to_numbers_and_unknown_names_stay_null`）；`tests/forward-wasm.mjs` 45 passed（含 `classify returns the host envelope types, never a string code`） |
| `recovery_budget_ms` | 字段恒为 `None`，形同死配置 | 改为 `Some(600_000)`（10 分钟），**只做续接闸门，绝不当下载超时**（需求 3.4）。`RecoveryState` 增 `started_at_ms`/`budget_exhausted`，`note_now()` 在 forward 循环里推进，`can_continue()` 读该标志。长流实测最长 60.8 s，600 s 不会误杀。 | 单测 `the_generation_budget_gates_continuation_only`（599 999 ms 不耗尽 / 600 000 ms 耗尽）；真实长流 46.7 s 仍单条流完成 |
| zip 不可复现 | `zip -r` 遍历目录，entry mtime 与顺序漂移 | `scripts/pack.sh` 用 `git log -1 --pretty=%ct` 定 mtime、显式有序 `ENTRIES`、`touch -t` 后 `zip -X` | 同提交连跑两次 SHA256 完全一致（`32004295…5834d`） |
| 死配置 | `Timeouts.tool_count_wait_ms` 在删掉静默兜底后无读取点 | 删除字段 | clippy `-D warnings` 双目标干净 |
## H. 0.2.4 复核结论（v0.2.4 收尾审计，m06438）

复核目标是 v0.2.3 已有机制是否真的成立，而不是再改一版架构。四项机制（工具 ID 编解码、纯推理续接、ResumeFilter、C-14 传输分类）**复核后确认成立**，只补边界测试；
另外发现 4 个真实缺陷（1 个 P1、3 个 P2）与 1 个策略空白。

| 项 | 问题 | 修法 | 验证 |
| --- | --- | --- | --- |
| **N-12（P1）** | \`upstream_call_id("halo_id_")\` 把裸标记解码成空 id（\`hex::decode("")\` 返回 \`Ok(vec![])\`），调用方编造的 id 被静默改写成另一个 id | \`rest.is_empty()\` 时原样返回；注释说明 \`expose_call_id\` 永不产出裸标记 | 单测 \`invalid_or_odd_hex_after_the_marker_is_left_alone\` 等 6 项 |
| **N-13（P2）** | 续接分支与异常失败路径直接替换/丢弃 \`ResumeFilter\`，未判定字节既不 emit 也不进上下文，\`resumeDroppedBytes\` 少记 | \`StreamOut::settle_resume()\` 统一结算，\`finish()\` 与 \`run_attempt\` 返回后都调用；499 取消不结算 | 单测 \`an_attempt_that_ends_while_holding_counts_the_dropped_bytes\` |
| **N-14（P2）** | 诊断回读的闭合名单 \`SUPPORTED_NAMES\` 缺 \`response_format\`，按 JSON 回读时该参数被丢弃 | 补 \`response_format\` 与 \`max_completion_tokens\` | 回读路径单测 |
| **N-15（P2）** | \`max_completion_tokens\` 被上报成 \`max_tokens\`，调用方在自己的请求里找不到该字段 | 拆成两个独立条目，各用自己的真实字段名 | 单测 \`each_length_limit_is_reported_under_the_name_the_caller_used\` |
| **策略空白（§3）** | 续接次数未耗尽但连续多次零交付时会一直重试到预算上限 | \`NO_PROGRESS_LIMIT = 2\`：只看「本次 attempt 是否交付新字节」这一布尔事实，连续 2 次零交付即停；判据不是固定字符数，缓慢但正常的输出不受影响 | 单测 3 项（含「与 \`maxStreamContinues\` 无关」的原因文案断言） |

### 复核后确认无需改动的机制

| 机制 | 结论 | 依据 |
| --- | --- | --- |
| 工具 ID 编解码 | 前缀不碰撞（安全 id 永不以 \`halo_id_\` 开头）、非法/奇数 hex 原样返回、中文与控制字符可还原、重复编解码幂等、超长 id 可还原 | \`src/tools.rs:74-122\` + 11 个单测 |
| 纯推理续接 | 正文/推理分别缓冲、检查点同时推进两个游标（不冷重放、不回填重复）、不绕过工具调用与结构化输出的恢复限制 | \`src/stream.rs:139-151\`、\`648-664\` |
| ResumeFilter | pending 非空时必然是已发 tail 的前缀（发散即 \`release_all\`），因此**不丢真实正文**；真实损失只有计数 | \`src/resume.rs\` push/release 路径 |
| C-14 TLS 握手失败 | SDK 无结构化 phase 字段，\`status\` 只在收到响应头后有值，无法证明请求未送达 → 不重放是正确取舍 | \`sdk/src/lib.rs:33-45\`、\`sdk/src/abi.rs:74-82\` |

## I. 0.2.6 网络恢复后验收与修复（m10210 / m10246）

C-11 的上游网络原因已排除（出口不再回收静默上行连接），本轮目标转为「正常网络下插件是否已具备原生稳定长流能力」。
结论：**具备**。§3 原生单连接验收 12/12 PASS，同时发现并修掉 1 个此前被长流失败掩盖的真实缺陷（N-16）。

| 项 | 问题 | 修法 | 验证 |
| --- | --- | --- | --- |
| **N-16（P1）** | 上游在「模型先发起工具调用、随后放弃」时发 `7 writing → 2 started → 27 count → 3 completed`（**无 exec**）。`ToolCallState::update` 对 `3` 的守卫要求「已 writing 且**未** started」，把这条 completed 丢掉 → `satisfied()` 少算 → `incomplete()` 为真 → 正文已完整交付却被判 `partial=true` + `cursor_tool_batch_incomplete`、`finish_reason=null` | 守卫改为「已 writing **或** 已 started，且未 emitted」；`satisfied()` 对已 emitted 的 id 去重计数；新增 `closes_turn() = settled() && (has_tools() || answered > 0)` 取代 `settled()` 作为提前结束回合条件，纯被放弃的批次必须读到上游结束帧 | 单测 5 项（`an_abandoned_call_completes_the_declared_batch`、`an_abandoned_call_finishes_as_a_normal_reply`、`a_completion_for_an_unknown_call_does_not_pad_the_batch`、`a_call_that_is_completed_and_emitted_counts_once`、`a_truly_missing_call_still_fails_the_batch`）；真实工具调用套件 11 passed / 0 failed / 1 skipped |

### 取证方式（区分观察与推测）

- **观察**：在实验构建里给诊断记录加临时字段（`updateHist`/`toolExpected`/`toolStarted`/`toolCompleted`），打印上游原始事件序列。放弃路径 3/3 出现 `3`；12 个真实调用样本 0 次出现 `3`。
- **观察**：宿主 `requests` 表 `provider='halo-cursor'` 共 1943 条，其中 `error like '%工具调用批次未收全%'` 仅 8 条，全部来自本轮探测（`status=200`、`duration 6693–7895 ms`）→ 真实流量里极少触发，但一旦触发就是「正文完整却报错」。
- **推测（未验证）**：`3` 在上游的确切语义（「放弃」还是「已交付完毕」）只能从「真实调用从不发 3、放弃调用必发 3」这一相关性推断，无上游文档佐证。

### 本轮确认无需改动的机制

| 机制 | 结论 | 依据 |
| --- | --- | --- |
| 生成级续接 / 纯推理续接 / 冷重放 / ResumeFilter / StopFilter / stalledContinues | **保留不删**。网络恢复不是删除异常恢复逻辑的理由；正常请求本轮 0 次触发续接（137/140 首试成功，3 次失败全为上游 `cursor_capacity`） | `results/stability-20261207.log`、`results/native-acceptance-20261207-132313.log` |
| 确定性故障注入 | 87 项 WASM 集成测试覆盖 EOF 续接、心跳超时、工具批次、取消、资源上限，全部通过 | `tests/forward-wasm.mjs` |
| 协议心跳 | 与传输层保活需求分开：心跳是 Cursor 协议要求，未删除 | `src/stream.rs` `heartbeat_ms` |

## J. 0.2.6 收尾审计与维护模式约定（m11406，2026-12-08）

七阶段稳定性整改专项与 C-11 断流专项**正式关闭**，v0.2.6 为新的稳定基线。本节记录收尾审计的结论，**不改插件行为、不发新版本**。

### J.1 过时「约 30 秒断流」表述的修订（第 4 条）

判断口径：C-11 已定位为**当时本机网络出口的故障**（对同一 TCP 连接上的上行静默约 30 s 即回收），不是 Cursor 上游的固有寿命。凡把「约 30 秒」写成上游属性、或据此推导设计参数的表述都必须改口径。

| 位置 | 原文性质 | 处理 |
| --- | --- | --- |
| `src/recovery.rs:102` | **用户可见错误文案**：「上游每条约 30 秒结束一次连接，长回复需要更多续接…」 | 删掉「上游每条约 30 秒结束一次连接」，只留「长回复可能需要的续接次数超过当前上限」；注释同时写明历史措辞的来历 |
| `src/stream.rs` 7 处注释 | `MAX_ATTEMPTS_CEILING`、`NO_PROGRESS_LIMIT`、`silent_restart`、`can_recover` 与 3 个单测注释把「peer closes after ~30 s」写成上游行为 | 全部改为「对端可能提前关闭连接；C-11 期间曾是常态（2026-12-07 修复）」，保留当时的实测数字但标明测量条件 |
| `docs/02`、`docs/10`、`docs/15`、`CHANGELOG` | 历史条目里的「上游约 30 秒断流／每连接寿命约 30 s」 | 各文件头部加「历史口径说明（2026-12-08）」引用块，**原始测量数据一律保留不改写**，只补 C-11 归属 |
| `README.md` | 「约 30 秒断流」段落 | 已改为「历史问题 C-11，已定位并已消失」，并写明判据与恢复后对照 |

未改的两处 `30_000` 是无关常量（`src/models.rs:525` 的 TLS 探测窗口、`src/errors.rs:488` 的重试等待阈值），不是断流寿命表述。

### J.2 `cursor_capacity` 503 错误处理只读审查（第 5 条，**未改代码**）

结论：**没有重复重试，也没有错误传递缺陷**；但有两处需要在文档里说清，避免把契约映射误读成故障。

| 审查项 | 结论 | 依据 |
| --- | --- | --- |
| 插件是否对 capacity 自动重试 | **否**。capacity 在建连阶段（`http::open_raw` 返回非 2xx）返回，此时 `head_sent=false`、无正文，直接走 `chat.rs` 兜底 `Err(error)` 原样上抛 | `src/chat.rs:1125-1140`、`src/chat.rs:1048-1053`；插件内的重试只存在于 `Continue`/`Restart`/Max Mode/`401` 四条路径，均与 capacity 无关 |
| 是否存在重复重试 | **插件侧 0 次；宿主侧最多 2 次**。`policy()` 对 capacity 返回 `stop=false`，宿主据 `retry()` 自行退避重试，而 `retry()` 的 `budget` 被 `.min(2)` 硬限 | `src/errors.rs:405-420`、`src/errors.rs:428-434` |
| 退避是否合理 | 是。capacity 的 `base=1000 ms`，`delay = base * (1 << attempt) + jitter(0..500)`；若上游给了 `reset_at` 且等待超过 30 s，直接 `stop`（「上游要求等待超过当前请求的重试预算」）而不是硬等 | `src/errors.rs:480-499` |
| 错误传递是否有损 | **契约取舍，非缺陷**。`host_kind()` 把 `capacity`/`quota_limited`/`rate_limited` 统一映射成宿主枚举 `quota_limited`（宿主只接受四个变体），精确语义靠 `detailKind="capacity"`、`code="cursor_capacity"`、`category="capacity"` 三层保留 | `src/errors.rs:389`、`src/codes.rs:56`、`src/codes.rs:91` |
| 与 Max Mode 的交叉 | capacity 的 code 可能被 `max_mode_required()` 覆盖成 `cursor_max_mode_required`，这是**有意的优先级**（提示用户开启 Max Mode 比报容量错误更可操作） | `src/errors.rs:173-181` |

**给使用者的结论**：宿主日志里看到 `quota_limited` **不代表额度耗尽**，要同时看 `detailKind`；看到 `cursor_capacity` 说明上游瞬时容量不足，重试由宿主在 2 次预算内完成，插件不参与，也不需要用户干预。

实测旁证：0.2.6 稳定性跑批 137/140 首试成功，3 次失败全为 `cursor_capacity`，`continuation 0/140`、`upstreamCuts 0`、`replays 0`——与「插件不重试」一致。

### J.3 维护模式约定（第 6–10 条）

| 条目 | 约定 |
| --- | --- |
| 不再大规模重构 | 停止结构性改造；只在发现明确、可复现的缺陷或真实功能需求时启动开发 |
| 保留既有能力 | 生成级续接、ResumeFilter、StopFilter、无进展保护（`NO_PROGRESS_LIMIT=2`）、工具调用状态机**全部保留**，不因网络恢复而删除 |
| `maxStreamContinues` | 默认 **2**，上限 5，不做变更 |
| TTFT | 列为**性能观察指标**，不是缺陷指标。只有在严格控制模型、推理强度、账号、网络四项变量后确认插件自身存在排队/额外延迟，才考虑优化 |
| 官方 Cursor 客户端对照 | 降级为**可选事项**，不作为发布门禁（C-12/C-13 的凭据与认证限制仍在） |
| HTTP/2 宿主支持 | 保留为**长期优化**（C-15），不作为当前稳定版本的必要条件 |
| 版本 | 不强制发布 v0.2.7。本轮只做文档与注释口径修订，无行为变更 |
| 归档 | 所有测试结果、失败样本、历史技术决策保留，不重复开展已完成的研究 |

### J.4 保留的人工验收清单（第 7 条）

以下三项**仍需人工在 DSH 桌面端点击**，脚本与子代理结果不能替代（判定有效性必须先查宿主 `requests` 的 `provider` 字段是否为 `halo-cursor`）：

| 项 | 步骤 | 通过判据 |
| --- | --- | --- |
| 长上下文会话 | 在 DSH 模型选择器选 `agent2api/cursor/auto`，连续多轮把上下文推到 10 万字符以上 | 每轮正常返回；诊断 `attempts` 随断流增加但 `continues` 不无故增长；无重复段落 |
| 多轮任务 | 同一会话内完成「读多文件 → 改代码 → 跑测试 → 按失败修复」至少两轮 | 工具调用 id 一一配对、结果正确回填、磁盘内容与预期一致 |
| 用户取消 | 长回复生成中在 DSH 里点停止 | 返回 `cursor_cancelled`（不是 502）、不再补发 `[DONE]`、宿主记录 status 499 |

已由自动化覆盖、无需人工的部分：短请求稳定性、并发 1/2/4/8、原生单连接 40/60/120/300 s、输出完整性、工具调用套件、模型矩阵。

## K. 0.2.7（2026-12-08，措辞修正版）

**没有任何代码行为变化。** 0.2.7 只做两件事：把一处用户可见的错误提示从「上游每条约 30 秒结束一次连接」
改成不带时长的表述，以及把 `src/stream.rs` 的 7 处注释统一到「历史上『约 30 秒』属于本机出口故障 C-11、
不是 Cursor 固有寿命」的口径。触发条件、续接上限数值、建议动作、所有判定逻辑均未改动。

| 项 | 内容 |
| --- | --- |
| 修复 | N-17（P2，纯文案）：续接预算用尽时的提示不再宣称固定的上游连接寿命（`src/recovery.rs:102`） |
| 改进 | `src/stream.rs` 7 处注释同步修订（`MAX_ATTEMPTS_CEILING`、`NO_PROGRESS_LIMIT`、`decide_end` 三个切断分支、`silent_restart` 与三个单测），历史测量数据本身未改 |
| 未改动 | 生成级续接、纯推理续接、ResumeFilter、StopFilter、无进展保护、工具调用状态机、心跳、资源上限、错误分类 |
| 验证 | 148 单测、87 WASM 集成测试、fmt、clippy 双目标全绿；本地包与 CI 产物各跑一次真实宿主 `SMOKE PASS` |
| 未重跑 | 原生 40/60/120/300 s 长流验收（无传输层改动），0.2.6 的 15/15 PASS 继续有效 |

维护模式约定（J.3）不变：v0.2.7 是 0.2.6 的措辞修正，不作为新的能力基线；后续仍按「实际使用 + 缺陷驱动」推进。
