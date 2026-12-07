# Halo Cursor 替代传输协议调查报告（v0.2.5 基线）

> 阶段：技术调查 + 独立 PoC 验证。**未修改正式插件、Agent2API 宿主、第三方 WASM SDK。**
> 基线：`v0.2.5` / `aa5d03a`。所有实验脚本见 `probes/`，原始输出见 `results/`。
>
> **后续更新（2026-12-07）**：该出口策略在用户修复网络后已消失。同一批探针在修复后复测：
> h1 SSE 零上行 300.12/300.11/300.01 s 存活、`api2.cursor.sh` h2 无 PING 300.50/300.52/300.52 s 存活、
> 正式插件 v0.2.5 零改动下原生单连接 40/60/120/300 s 四档各 3 次全部 `end_frame` 完成
> （`results/network-baseline-20261207-140609.log`、`results/native-acceptance-20261207-132313.log`）。
> 因此本文的结论应读作「**2026-11 至 2026-12 初的故障网络下**的取证」，它仍然解释了那段时期的全部现象，
> 但不再是当前网络的常态。保留全文是为了不丢失根因证据。

## 1. 一句话结论

C-11「RunSSE 约 30 秒断连」**不是 Cursor、不是 RunSSE、不是 Agent2API 宿主、也不是本插件造成的**，而是本机网络出口（Loon 代理隧道）对境外 TCP 连接执行的**「同一条连接上应用层上行静默约 30 秒即回收」**策略。它与传输协议无关（HTTP/1.1、HTTP/2、WebSocket 表现完全一致），只与「这条连接上有没有客户端→服务端的应用层字节」有关。因此在**现有 SDK 能力边界内，插件无法修复**：插件能拿到的唯一长连接形态（HTTP/1.1 ServerStreaming）在请求体发完后必然永久静默。

## 2. 判据：不是"30 秒"，是"上行静默 30 秒"

| 实验 | 条件 | 结果 |
| --- | --- | --- |
| 延迟发请求 | 建连后先空等 20 s，再发请求 | EOF at conn_age=50.95 s，但 **since_req=30.01 s** |
| 纯空闲 TLS 连接 | 握手完成后一个字节都不发 | EOF at conn_age=30.75 s（TLS 就绪后 29.9 s） |
| TCP keepalive | SO_KEEPALIVE + KEEPALIVE/KEEPINTVL=5/KEEPCNT=10，无应用层字节 | EOF since_req=30.01 s（**无效**） |
| 下游大量数据 | HTTP/1.1 SSE 持续收到 0.9–1.4 MB | 仍 EOF since_req=30.01 s（**下行不重置**） |
| 应用层任意字节 | HTTP/1.1 每 25 s 发 4 字节 `\r\n` | **SURVIVED** 65 s |
| 国内直连 | mirrors.tuna 大文件，无上行 | survived 45 s，body 152 MB（**不受影响**） |

结论：计时锚点是**客户端最后一次上行**，不是连接年龄、不是 TCP 层保活、不是下行活动。

阈值定位（HTTP/2，budget 70 s，单变量＝PING 间隔）：

| PING 间隔 | 结果 |
| --- | --- |
| 5 / 10 / 20 / 28 / 29 s | SURVIVED 70 s |
| 29.5 s | SURVIVED 59.91 s |
| 30 / 31 / 32 / 35 / 45 s | EOF at since_req≈30.2 s（第一次 PING 都没来得及发出） |

→ 阈值落在 **29.5 s 与 30 s 之间**。

## 3. 与协议无关

同一台机器、同一出口、同一时间窗，只换协议：

| 协议 | 无上行 | 有周期性上行 |
| --- | --- | --- |
| HTTP/1.1 SSE | EOF 30.01 s | SURVIVED 65 s（4 字节/25 s） |
| HTTP/2 | EOF 30.23 s（下行几乎无数据时） | SURVIVED 120.95 s / 242.21 s / **300.35 s**（PING 10 s） |
| HTTP/2 | —— | **SURVIVED 45.08 / 45.05 / 45.00 s，pings=0**（不发 PING，只靠接收 DATA 自动产生的 WINDOW_UPDATE；下行 1.65–1.77 MB） |
| WebSocket | EOF 30.82 s | SURVIVED 70.41 s（客户端 PING 5 s） |
| WebSocket | **EOF 29.55 s**（服务端 ping 了 1 次，客户端按 `WS_NO_PONG=1` **故意不回 pong**） | SURVIVED 45.24 s ×3（客户端自动回 pong；服务端 ping 触发的上行字节同样有效） |

> **重要修正**：h2 的保活不需要应用层 PING。只要服务端在持续下发 DATA，客户端协议栈为流控回收窗口而自动发出的 `WINDOW_UPDATE` 本身就是有效的上行字节（矩阵 C 组，3/3 存活，pings=0）。真正需要 PING 的只有「下行长时间没有任何帧」的空窗。上表首行 HTTP/2 的 30.23 s EOF 对应的是下行几乎为零的场景（`api2.cursor.sh` 的 acks-only 探针只收到 131 B）。
> 对 Cursor 的含义：**模型持续吐 token 时，h2 原生 `Run` 天然免疫 30 s 回收**；只有「深度思考期间一个帧都不出」的长空窗才需要客户端 PING。

**Cursor 的实际接入点 `api2.cursor.sh` 也服从同一条规则**（h2 HEAD `/`，无凭据）：

- 不发 PING、只靠下行 ACK：`EOF since_req=30.28 s`（下行仅 131 B，不足以产生 WINDOW_UPDATE）
- PING 每 10 s：`SURVIVED 300.35 s，pings=29，status=200`

即：**到 Cursor 的 h2 连接在本机网络上可以稳定存活 300 s**，前提是客户端持续有上行字节。

## 4. 为什么现有插件必然被切断

`src/chat.rs:1125` 用 `http::open_raw("POST", …/agent.v1.AgentService/RunSSE, …)` 发起请求，请求体一次性发送完毕；此后这条 TCP 连接的生命周期内，插件**再也没有任何上行写入**。心跳走的是 `src/chat.rs:1217-1249` 的 `bidi_append`，那是一条**另外新建的连接**，对 RunSSE 那条连接的静默计时毫无作用。

于是每个 attempt 的宿命是：请求发出 → 30 s 后被出口回收 → rustls 报 `peer closed connection without sending TLS close_notify` → reqwest 报 `error decoding response body`。

实测 attempt 时长 30013/30014/30014/30015/30017/30017 ms（6 次，方差 4 ms），与 §2 的阈值完全重合。

> **2026-12-04 勘误**：本节早先曾用「历史上有 85 s 的成功 attempt（row 10873=85306 ms）」推断「30 s 不是硬限制、与出口节点有关」。该推断**已撤销**：`requests.attempt_details` 的 item 覆盖的是**整次 forward（含全部生成级续接）**，不是单条 RunSSE 连接。
>
> 铁证：12-04 12:10–12:26 的行 item 全是 90896–90924 ms，而 error 一律是「已续写 2 次（配置上限 2 次）」，即 3×30.3 s；`maxStreamContinues=0` 的实验行 item≈30114–30117 ms 且「已续写 0 次」。所以 85 s / 860 s 这类长记录都是**多次续接拼起来的总时长**（历史默认上限 32），单条连接的实际寿命仍恒定在 30 s 量级。
>
> 保留的例外：`maxStreamContinues=0` 期间曾出现一次 40.6 s 的单段（attempt=40572 ms），说明 30 s 不是严格常数，触发条件尚未完全钉死（见 `docs/loon-egress.md`）。

## 5. SDK 能力边界（第三方，不可改）

依据 `agent2api-wasm-sdk` rev b35b163 源码：

| 能力 | 是否具备 | 证据 |
| --- | --- | --- |
| HTTP 请求体流式写入 | **否** | `sdk/src/http.rs:21/59` `body: Option<&[u8]>`，一次性 |
| HTTP 响应双工（边读边写） | **否** | `sdk/src/http.rs:246-253` `Response::read()` 只有下行；`Drop` 时 `http.close` |
| 指定 HTTP/2 / 控制 ALPN | **否** | 无相关参数；宿主 reqwest 未启用 h2 feature（二进制无 `hyper-1.11.1/src/proto/h2`，仅 `conn/http1.rs`） |
| WebSocket 全双工 | **是** | `sdk/src/websocket.rs` `open/read/send_text/send_bytes`，客户端可任意时刻上行 |
| 本地回环 bridge | **否** | 宿主对插件 HTTP 的策略标识为 `https_exact_origins_no_redirects`（https＋精确 origin＋禁重定向），连不上 `http://127.0.0.1` |
| 原生 helper 调用 | 存在但受限 | `sdk/src/lib.rs:72` `native_call(helper, operation, payload)`，一元 JSON 请求/响应，非字节流；需要 pack 声明并分发各平台可执行文件 |
| 登录用 loopback 租约 | 存在但不可复用 | `sdk/src/login/managed.rs:33` `login.loopback.open` 仅用于 OAuth 回调捕获，仅在一次可信 `login.submit/login.callback` 内有效 |

**关键推论**：SDK 里唯一「客户端可以随时往上行写字节」的长连接原语是 WebSocket；而 Cursor **没有** WebSocket 对话端点（见 `docs/protocol-research.md`：8.6 MB bundle 全量检索，`wss:` 唯一一处属 whatwg-url scheme 表，唯一 `websocket_url` 属实时语音 MintRealtimeVoiceSecretResponse，两个 statsig 开关 `agent_websocket_cold_pool_dial`/`nal_websocket_client` 默认 false）。

## 6. 候选架构评估

| 方案 | 上行保活 | 今天可落地 | 代价 / 风险 | 判定 |
| --- | --- | --- | --- | --- |
| **A. 维持 RunSSE（现状）** | 否 | — | 必然 30 s 被切，靠生成级续接兜底（默认 2 次） | 现状基线 |
| **B. HTTP/1.1 chunked 请求体持续追加帧** | 若成立则能 | **不能** | SDK 无请求体流式写入；且无证据表明 RunSSE 按多帧流解析请求体 | 不可行 |
| **C. HTTP/2 Connect BiDi 原生 `AgentService/Run`** | **是**（BidiAppend 与 PING 都在同一连接上） | **不能** | 需要宿主给 WASM 暴露 h2 / 请求流；属第三方改动 | **治本，但不在本插件权限内** |
| **D. WebSocket 直连 Cursor** | 是 | 不能 | Cursor 无 WS 对话端点 | 不存在 |
| **E. 本地 Rust/Node bridge** | 是 | **不能** | 插件被限制为 https＋精确 origin，连不上本地端口；改用 `native.call` 需分发签名原生二进制、宿主许可 | 工程代价极高，不推荐 |
| **F. RunPoll 短轮询** | 天然免疫（每次都是新请求） | **实机验证后判定不可用，路线终止** | 官方客户端从不调用（0 调用点）；**实测只返回心跳与 KV、正文恒 0 字节**；**同一 `request_id` 的 Poll 会夺走 RunSSE 正文（6/6）**；`seqno` 每条 poll 从 0 重开，无服务端消费游标 | 见 [runpoll-poc.md](runpoll-poc.md)；命中任务书停止条件 |

方案 A 不是错误设计，而是**忠实复刻了 Cursor 官方的 HTTP/1.1 兼容通道**：官方只有在 ALPN 协商到 h2 时才走 `Run`，HTTP/1.1 下同样退化为 `RunSSE`+`BidiAppend`（`index.js @1831254` 方法重写映射）。也就是说，在这台机器上，**官方客户端的 h1 兼容路径会遇到同样的 30 s 回收**——它之所以看起来没事，是因为官方默认走 h2（`network.useHttp1ForAgent: false`）。

## 7. 结论矩阵（任务书第 6 节九问）

| 问题 | 回答 | 依据 |
| --- | --- | --- |
| 是否只发生在 WASM 环境？ | **否**。同机 Python 直连公网主机、h1/h2/WS 全部复现 | §2、§3 |
| 是否与 reqwest 有关？ | **否**。非 reqwest 客户端（Python ssl/socket）同样 30 s | §2 |
| 是否与 rustls 有关？ | **否**。同机 OpenSSL/Python TLS 同样 30 s | §2 |
| 是否与 HTTP 版本有关？ | **否**。h1/h2/WS 一致；只与"上行是否静默"有关 | §3 |
| 是否与本地网络/代理有关？ | **是，且这是唯一变量**。默认路由 utun8＝Loon 隧道，TLS 在本地被 MITM 终结（TCP 建连 5 ms / TLS 0.85 s）；国内直连不受影响 | §2 |
| 是否只发生在 RunSSE 兼容通道？ | 对 Cursor 而言是；但机制上任何"上行静默的 HTTP 流"都会中招（halo-codex 切 http-sse 后同样 30 s） | §3、§4 |
| 原生双向流是否也有同样问题？ | **不会**。h2 下客户端 PING / WINDOW_UPDATE 天然构成上行流量；实测到 `api2.cursor.sh` 存活 300.35 s | §3 |
| 官方客户端是否有同类失败？ | **未验证**（本机无 Cursor 凭据）。h1 兼容路径理论上有同样风险；官方默认走 h2，故实际应不受影响。**此为推测，不作结论** | 需人工验证 |
| 现有 SDK 能力内是否有可落地方案？ | **没有能真正保住单连接的方案**。RunPoll 已实测证否，"续接"是当前唯一可用退路 | §5、§6 |

## 8. 后续原则（任务书第 7 节）

1. **不是插件可控根因**：本问题由用户网络出口的隧道策略触发。插件侧不追加重试/续接次数来"提高成功率"——那是掩盖，不是修复。
2. **属第三方能力缺口**：需要 Agent2API 宿主给 WASM 插件暴露 HTTP/2（或任何"同一连接上的双向字节流"）能力。最小复现与完整数据已在本文与 `results/` 中，可直接提交第三方；**不改其源码**。
3. **插件侧可做的三件事**（按性价比）：
   - 保持 v0.2.5 现状，把"网络出口策略"写进已知限制，续接默认仍为 2；
   - 把断流诊断细化到能区分"出口回收（上行静默）"与"服务端主动结束"，便于用户自证；
   - RunPoll 已实测证否，不再作为候选（见 [runpoll-poc.md](runpoll-poc.md)）。
4. **不得宣称已解决**：只要仍走 HTTP/1.1 ServerStreaming，就仍然是 30 s 量级的单连接寿命；本报告不含任何"已修复"结论。

## 9. 未确认事项

- Cursor 侧 `RunPoll` 已实测：只返回心跳与 KV，正文恒 0；同 id Poll 会破坏 RunSSE 正文。仍未观测到的是「主动结束 Poll 后服务端任务是否继续」「是否重复计费」——因通道不承载正文，无从比对，已按未知记录。
- `RunSSE` 请求体是否按流式多帧解析（若支持，则"chunked 请求体保活"在协议层可行，但仍被 SDK 的"无请求体流式写入"卡死）。
- 官方 Cursor 客户端 / `cursor-agent` 在**同一 Loon 网络**下是否有同类失败（缺凭约，需人工登录后对照）。
- Loon 隧道扩展里 `-[LNTunHTTPClient keepAliveTimeout]` / `-[LNTunHTTP2Client keepAliveTimeout]` / `Half-Close timeout` 的具体数值常量（二进制符号可见，常量未取到；不排除阈值来自出口节点而非本机扩展）。

## 10. 最终对照矩阵（2026-12-04，全部 3 次/组）

原始日志：`experiments/transport-probe/results/transport-matrix-20261204-115935.log`（run-matrix.sh，11:59:35 起，12:20:38 结束）。默认路由 utun8，TCP 建连 5 ms，TLS 0.81–0.90 s。

| 组 | 场景 | 结果 | 下行 | 备注 |
| --- | --- | --- | --- | --- |
| A | HTTP/1.1 SSE，零上行 | **EOF 30.01 / 30.01 / 30.01 s** | 0.94 / 1.10 / 1.11 MB | 下行再多也不重置计时 |
| B | HTTP/1.1 SSE，每 25 s 上行 4 字节 | **SURVIVED 65.10 / 65.00 / 65.05 s** | 2.4–2.6 MB | 4 字节/25 s 即足够 |
| C | HTTP/2，不发 PING，只靠 DATA 触发的 WINDOW_UPDATE | **SURVIVED 45.08 / 45.05 / 45.00 s** | 1.65–1.77 MB | pings=0，证明 ACK 即保活 |
| D | HTTP/2，PING 每 10 s | SURVIVED 65.13 / 65.06 / 65.02 s | 2.5–2.9 MB | pings=6 |
| E | WebSocket，客户端不 ping，但**自动回 pong** | SURVIVED 45.24 s ×3 | 4 B | 存活来自服务端 ping 触发的 pong（上行） |
| E′ | WebSocket，`WS_NO_PONG=1` 故意不回 pong | **EOF 29.55 s** | 2 B | 服务端 ping 1 次、未回 pong → 立即被切（单次补测） |
| F | WebSocket，客户端 PING 每 5 s | SURVIVED 65.03 / 65.92 / 65.09 s | 132 B | pings=12 |
| G | `api2.cursor.sh` h2 `HEAD /`，acks-only | **EOF 30.31 / 30.40 / 30.23 s** | 0 B | 无下行数据 → 无 WINDOW_UPDATE |
| G | `api2.cursor.sh` h2 `HEAD /`，PING 10 s | **SURVIVED 65.86 / 65.75 / 65.69 s** | 0 B | 另有单次 300 s 测试 SURVIVED 300.35 s / pings=29 |

**统一判读**：所有「存活」的组都有一个共同点——同一条 TCP 连接上每隔 ≤29 s 必有客户端→服务端字节（应用数据、`WINDOW_UPDATE`、`PONG`、`PING` 皆可）。所有「被切」的组都恰好在上行静默 29.5–30.4 s 之间断。协议、TLS 实现、HTTP 客户端库都不改变这个规律。

**对 Cursor 的直接含义**（这是整个调查的落点）：

1. 走 **HTTP/1.1 `RunSSE` + 独立连接 `BidiAppend`**（当前插件、也是官方 h1 兼容路径）时，下行连接从请求体发完起就永久上行静默；而**下行流量再多也不重置回收计时**（A 组实测：每秒几十 KB 仍 30.01 s 被切），所以这条连接**必然在 30 s 量级被回收**，与模型是否正在吐字无关。
2. 走 **HTTP/2 原生 `AgentService/Run` bidi** 时，只要服务端持续下发 DATA，客户端的 `WINDOW_UPDATE` 就自动构成上行保活；深度思考长空窗可用 PING 兜底。**这是唯一在协议层就免疫本问题的架构。**
3. 走 **WebSocket**（Cursor 没有对话用 WS 端点，此路不通）同样需要客户端主动 ping 或依赖对端 ping。

## 11. 结论与建议（据实）

- **根因**：本机 Loon TUN 隧道对**境外**连接的「上行静默 ≈30 s 回收」策略。不是插件 bug、不是 Cursor 服务端、不是 reqwest/rustls/hyper、不是 HTTP 版本。判据是**同一条连接上的客户端→服务端字节**，与下行流量无关。
- **插件可控范围内没有治本方案**：SDK 不给 h2、不给请求体流式写、不给同一连接双向字节（除 WebSocket，而 Cursor 无 WS 对话端点）；本地 bridge 被宿主 `https_exact_origins_no_redirects` 策略堵死。
- **值得提交第三方的**：宿主给 WASM 插件暴露「HTTP/2 原生双向流」或「同一连接可写字节的 ServerStreaming」，即可让插件走 Cursor 官方 `Run` 路径，**单连接可稳定 300 s（已实测）**。最小复现与本报告即提交材料。
- **现阶段对用户最诚实的处置**：保持 v0.2.5 行为（默认续接 2 次兜底），把「网络出口策略」列入已知限制，并让断流诊断能区分「出口回收（上行静默）」与「服务端主动结束」。**不宣称已解决。**
- **RunPoll** 已实机验证并排除（控制通道，不承载正文；同 id 会破坏 RunSSE），路线终止，见 [runpoll-poc.md](runpoll-poc.md)。

## 12. 三条候选路线的横向对比（任务书第 8 条）

**说明**：传输层结论来自本机实测；应用层（工具调用、首字节延迟）无法在无 Cursor 凭据时实测，表内相应单元格标为「未实测」，不做推测性填数。

| 维度 | A. HTTP/1.1 `RunSSE`（现状） | C. HTTP/2 Connect BiDi 原生 `Run` | D/E. WebSocket 或本地 bridge |
| --- | --- | --- | --- |
| 单连接稳定性 | **实测必被切**：6/6 attempt 落在 30.013–30.017 s | **传输层实测 300.35 s 存活**（PING 10 s）；有 DATA 时连 PING 都不需要 | WS：Cursor 无对话端点；bridge：宿主策略禁止 |
| 上行保活手段 | 无（请求体一次性发完）；`BidiAppend` 是另一条连接，无效 | 天然：`WINDOW_UPDATE` / PING / 同连接 `BidiAppend` | WS 需客户端 ping；bridge 需宿主放行本地回环 |
| 工具调用 | 可行但依赖 30 s 内完成「下发-等结果-回填」；跨 30 s 的批次必断 | 单一连接内完成，无跨连接时序问题 | 不适用 / 未验证 |
| 响应延迟 | 首字节 4.5 s（median，历史 90 次切流样本） | 少一次连接建立与 TLS 握手（本地 TLS 0.85 s），首字节预期更低，**未实测** | 未实测 |
| 资源消耗 | 每个 attempt 一条 RunSSE + 每条 BidiAppend 各一条连接 | 一条连接复用（h2 多路复用） | 未实测 |
| 部署复杂度 | 零（现状） | **需宿主改动**：给 WASM 暴露 h2 或「同一连接可写字节」 | bridge 需分发原生二进制 + 宿主许可，最重 |
| 插件侧可落地 | 已完成 | 否（不在本插件权限内） | 否 |

## 13. 明确未验证的事项（不得当成结论）

1. **Cursor 应用层的 h2 原生 `Run` 长连接表现**：`api2.cursor.sh` 的 h2 传输层已实测 300 s；应用层 `RunSSE` 已能用宿主托管凭据正常跑通，但**宿主与 SDK 都不提供 h2**，所以「把应用层流量放到 h2 上」这一步仍未验证。任务书第 7 条要求的「40/60/120/300 s 原生单连接测试」目前**只完成了传输层**。
2. **官方客户端对照**：本机 `cursor-agent` 未登录（`Error: Authentication required`），`~/.cursor` 无授权文件，环境无 `CURSOR_API_KEY`。任务书第 3 条要求的人工授权对照**未做**，记为待人工验证。
3. **RunPoll 的两项残留未知**（主动结束 Poll 后任务是否继续、是否重复计费）：通道不承载正文，无法观测，按未知记录。
4. **Loon 侧的具体超时常量**：只从隧道扩展二进制里取到 `keepAliveTimeout` / `Half-Close timeout` / `H2 keepalive timeout` 等符号名，未取到数值；规则文件（`loon_config.conf` 169 行）里也没有 idle/timeout 项，推测来自默认策略或订阅规则，**未定位到具体配置项**。
5. **官方客户端走 h1 兼容路径时是否同样被切**：推理为「是」，但未实测，不作结论。
