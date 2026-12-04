# Cursor Agent 传输协议研究报告

> 阶段：传输协议只读研究（未修改任何插件源码 / 宿主 / 第三方 SDK）
> 结论来源标注规则：外部证据给 URL，本机证据给「绝对路径:行号」或「bundle 字节偏移 @N」。
> 本机 cursor-agent 版本：`~/.local/share/cursor-agent/versions/2026.11.22-e9042b2/`（主 bundle `index.js`，8 647 559 字节，单行压缩，下文用 `index.js @偏移` 定位）。

---

## 一、有直接证据的结论

### 1.1 Cursor 原生 AgentService/Run 是 HTTP/2 上的 Connect 双向流（问题 1）

**证据 A：本机 cursor-agent bundle 的 proto 定义里 Run 是 BiDiStreaming**

`index.js @1821804` 处定义：

```
const w={typeName:"agent.v1.AgentService",methods:{
  run:{name:"Run",I:y.KS,O:y.Oy,kind:u.I.BiDiStreaming},
  runSSE:{name:"RunSSE",I:c.$r,O:y.Oy,kind:u.I.ServerStreaming},
  runPoll:{name:"RunPoll",I:c.hD,O:c.xy,kind:u.I.ServerStreaming},
  nameAgent:{...Unary}...}}
```

即 `agent.v1.AgentService` 同时暴露三个方法：`Run`（双向流）、`RunSSE`（服务端流）、`RunPoll`（服务端流）。服务名 `agent.v1.AgentService`，方法名 `Run` / `RunSSE` / `RunPoll` 是确定的。

**证据 B：原生 CLI 显式协商 h2 ALPN，且有专门的失败分支**

- `index.js @2843745`：`throw new c.T("expected h2 session, but ALPN protocol failed to negotiate", o.C.Unavailable, {authority, issuer})`
- `index.js @1748534` 起 `class I{constructor({authority,proxyUrl,pingIntervalMs:r=5e3,pingTimeoutMs:n=5e3,http2SessionOptions}){...}}`，含错误串 `"HTTP/2 keepalive ping timed out after "`
- `index.js @1742158` 起模块 `./src/bridge/proxy-http2-session-manager.ts`，导入 `node:http2` / `node:tls`，并依赖 `./src/bridge/http2-keepalive-metrics.ts`
- `index.js @2841865`（node:http2 会话管理类默认选项）：`pingIntervalMs:Number.POSITIVE_INFINITY, pingTimeoutMs:15e3, pingIdleConnection:!1, idleConnectionTimeoutMs:9e5`（15 分钟）

**证据 C：传输模式是一个四值枚举，http2 是默认值**

`index.js @3483049`：

```
const st = new Set(["http2","http1_sse","http1_poll","websocket"]);
```

`index.js @1838988` 起的 `dt(t,e)` 决定用哪个：读本地配置 `network.useHttp1ForAgent ?? !1`，再与服务端下发的 `serverHttp2Config` 枚举合成，reason 取值包括 `"local_config_http1"` / `"default_http2"` / `"server_force_all_disabled"` / `"server_force_bidi_disabled"` 等 8 种。默认配置见 `index.js @3744016`/`@3745568`：`network: {useHttp1ForAgent:!1}` —— **默认走 HTTP/2**。

**证据 D：HTTP/2 分支的连接池形态**

`index.js @1840234` 起：池大小由 statsig `http2_agent_connection_pool_config.poolSize` 决定，默认 4；每条连接 `new T.gE(c,{pingIntervalMs:1e4, pingTimeoutMs:2e4, pingIdleConnection:!0}, t)`（无代理）或 `new q.A$({authority:c, proxyUrl:n, http2SessionOptions:t})`（有 `HTTPS_PROXY`），`httpVersion:"2"`，按 `s[i%r]` 轮转。

**证据 E：第三方独立实现三方互证**

| 来源 | URL | 关键原文 |
| --- | --- | --- |
| pi-cursor-reins PROTOCOL-AGENT.md | https://cdn.jsdelivr.net/npm/pi-cursor-reins@0.3.1/docs/PROTOCOL-AGENT.md | `POST /agent.v1.AgentService/Run`，`Content-Type: application/connect+proto`，`"HTTP/2 bidi. Client keeps the stream open across Pi tool rounds (MCP results are written on the same stream). A new user turn starts a new Run."` |
| oxicode-ai 0.73.0 Rust 源码 | https://docs.rs/oxicode-ai/0.73.0/src/oxicode_ai/providers/cursor.rs.html | 文件头注释：`"Cursor's Run RPC (/agent.v1.AgentService/Run) is a bidirectional HTTP/2 stream using the Connect streaming protocol with protobuf-encoded AgentClientMessage / AgentServerMessage frames."`；`AGENT_RUN_PATH = "/agent.v1.AgentService/Run"`；`CONNECT_COMPRESSED_FLAG 0x01`、`CONNECT_END_STREAM_FLAG 0x02`、`FRAME_HEADER_SIZE 5` |
| cursor-opencode-provider | https://raw.githubusercontent.com/oakimov/cursor-opencode-provider/main/src/transport/connect.ts | 用 `node:http2` 的 `ClientHttp2Session`，按 origin 缓存，`HTTP2_SESSION_MAX_AGE_MS = 15 * 60_000`；注释 `"Every Run shares one session per origin"`；`session.ping(callback)` 做复用前健康检查 |

**证据 F：ALPN 被剥离是致命错误（说明 Cursor 服务端确实只认 h2）**

- 9router 报错文档 https://errors.standardbeagle.com/decolua/9router/http-2-is-required-for-cursor-agentservice-endpoi/ ：`"AgentService (agent.api5.cursor.sh) is HTTP/2-only"`，抛出 `"HTTP/2 is required for Cursor AgentService (endpoint is h2-only)"`
- opencodex devlog https://raw.githubusercontent.com/lidge-jun/opencodex/083c23fe19ce1d8afe2976a12dfeefed32e548e9/devlog/_plan/260822_senpi_cursor_transfer/003_protocol_compare.md ：senpi 实现为 HTTP/2-only，"ALPN strip 致命，无 h1 回退"

**结论**：Cursor 原生 `AgentService/Run` 确实是 HTTP/2 Connect bidi streaming；`RunSSE` 与 `RunPoll` 是**服务端流**形态的兼容通道，与 `Run` 并存，由客户端按配置与服务端下发策略选择。原生 CLI 默认走 HTTP/2，ALPN 必须协商出 `h2`。

---

### 1.2 没有可用的 Cursor WebSocket 对话端点（问题 2）

**这是本报告中最强的否定结论，有四层独立证据。**

**证据 A：本机 cursor-agent 全 bundle 的 `wss:` 命中全部来自第三方库**

对 `index.js`（8.6 MB）全文检索：

- `wss:` 仅 1 处，`@2775942`，是 `whatwg-url` 的 scheme 表：`wss:{scheme:"wss",domainHost:l.domainHost,parse:l.parse,serialize:l.serialize}`
- `WebSocket`（区分大小写）1 处，`@3551207`，是错误类名 `AgentWebSocketDeliveryAmbiguousError`
- `websocket`（小写）5 处：`@2314197` `agent_websocket_cold_pool_dial:!1`、`@2337006` `nal_websocket_client:!1`、`@3483062` transport mode 白名单、`@5971865`/`@5972223` `MintRealtimeVoiceSecretResponse` 的 `websocket_url` 字段

**证据 B：逐 chunk 统计，其余 ~95 个 chunk 零命中**

`cd versions/2026.11.22-e9042b2 && grep -c` 结果：只有 `8096.index.js`（websocket=176 / WebSocket=127 / wss:=12）、`connect-pool-worker.js`（109/93/9）、`index.js`（5/1/1）、`file_service.darwin-arm64.node`（1）命中，其余全部为 0。

**证据 C：命中处逐条核对，全是库代码**

- `connect-pool-worker.js @4865370`：node 内置 http2 客户端对 `websocket` Extended CONNECT 的处理分支（`N[ee]="websocket"`，`"ws:"/"wss:"` 归一化到 `http/https` scheme）
- `connect-pool-worker.js @5323450` / `@5391804` / `@5515802` 等：undici / ws / whatwg-url 的 URL scheme 与 WebSocket 类实现
- 结论：这些是打包进 CLI 的通用库，**没有一条指向 Cursor 后端的 ws/wss 端点**

**证据 D：相关能力开关默认关闭**

`index.js @2314197` `agent_websocket_cold_pool_dial:!1`、`@2337006` `nal_websocket_client:!1` —— 两个与 websocket 相关的 statsig 开关默认都是 `false`。

**证据 E：唯一的 websocket_url 属于实时语音，与 agent 对话无关**

`MintRealtimeVoiceSecretResponse.websocket_url` 是语音会话的临时凭据字段，不是对话通道。

**证据 F：外部搜索同样零命中**

多轮 `web_search` 未发现任何来源声称存在 Cursor 官方 WebSocket 对话端点。opencodex 的 HTTP/1.1 兼容层（PR #1903）选择的是 **RunSSE + BidiAppend**，而不是 WebSocket —— 如果存在 WS 端点，这是最合理的实现选择，但作者没有选。

**明确否定**：本报告**不**把 OpenAI Codex 的 `wss://chatgpt.com/backend-api/codex/responses` 套用到 Cursor。二者是完全不同的后端，任何把 Codex WS 端点移植到 Cursor 的方案都是错误的。

---

### 1.3 HTTP/1.1 兼容通道：RunSSE 下行 + BidiAppend 逐条上行（问题 3、4）

**这是 Cursor 官方客户端自己实现的降级路径，不是第三方臆造。**

**证据 A：bundle 里有 Run→RunSSE 的方法重写映射**

`index.js @1831254`：

```
class N{map(t){
  if(t.name===w.methods.run.name)
    return {name:"RunSSE", I:c.$r, O:t.O, kind:u.I.ServerStreaming};
  throw new Error(`Unknown method: ${t.name}`)
}}
```

**证据 B：HTTP/1.1 bidi 客户端 N 的完整实现**

`index.js @1821121` 起：构造函数参数 `s.binaryEncoding`、`s.appendTimeoutMs ?? 6e4`。`stream()` 仅在 `e.kind===u.I.BiDiStreaming` 时接管，先 `this.mapper.map(e)` 得到 RunSSE，再启动 `this.startAppendingInputs(...)` 上行泵。

**证据 C：上行泵的关键常量**

`startAppendingInputs`：

- seqno 从 0 递增（`let a=0`）
- 超时 `C = this.appendTimeoutMs + Math.ceil(A/131072*1e3)`（每 128 KiB 加 1 秒），再 `I=Math.min(n,C)`
- 并发上限：`o.length>=16 && await Promise.race(o)` —— **在途 BidiAppend 上限 16 条**
- 错误串：`"bidi_append_deadline_exceeded: append seqno=" + h + " (" + S.length + " bytes) exceeded " + I + "ms deadline"`

**证据 D：BidiAppend 的 wire 编码与 Unary 语义**

- `index.js @1829609`：`{typeName:"aiserver.v1.BidiService", methods:{bidiAppend:{name:"BidiAppend", I:c.Qd, O:c.yq, kind:u.I.Unary}}}` —— **BidiAppend 是 Unary，不是流**
- `index.js @1821159` 调用形态：`{requestId:b, appendSeqno:BigInt(h), data:Buffer.from(...).toString("hex")}` 或 `{dataBinary:S}`

**证据 E：HTTP/1.1 模式下 keep-alive 的处理（重要细节）**

`index.js @2387557` 模块 `./src/utils/http-keep-alive.ts`：

- 若 `e.stream` 为真、或方法非幂等且不在白名单内、或 statsig `agent_cli_http_keepalive_disabled` 打开 → 走 `d.run(!0, r)`，用 `AsyncLocalStorage` 标记 `shouldKeepAlive=!1` 并清空 `freeSockets`（**流请求强制不复用连接**）
- 白名单 `p` **包含** `"aiserver.v1.BidiService/BidiAppend"`，按 `NoSideEffects` / `Idempotent` 判定 → **BidiAppend 走可复用连接池**
- 复用 socket 遇 `ECONNRESET`/`EPIPE` 时重试一次，日志事件 `"http.reusedSocketReset.retry"`

**证据 F：第三方实现完全一致**

- opencodex PR #1903 `src/adapters/cursor/http1-bidi.ts`（361 行，已 merged）：https://github.com/lidge-jun/opencodex/pull/1903 。常量 `CURSOR_RUN_SSE_PATH = "/agent.v1.AgentService/RunSSE"`、`CURSOR_BIDI_APPEND_PATH = "/aiserver.v1.BidiService/BidiAppend"`、`CURSOR_HTTP1_APPEND_TIMEOUT_MS = 30_000`、`CURSOR_HTTP1_APPEND_RESPONSE_MAX_BYTES = 64 * 1024`。类注释原文：`"Cursor's HTTP/1.1 compatibility bridge: a server-streaming RunSSE request carries output, while each client message is posted separately through BidiAppend."`
- @magpie-community/opencode-cursor-auth README（https://raw.githubusercontent.com/magpie-community/plugins/b73674594dc1a2a9fe10c7e152703269eeac6182/packages/cursor/README.md）：`"BidiAppends go up numbered in order, up to 16 at a time as cursor-agent sends them"`（与本地 bundle 的并发窗口 16 完全一致）；`"A BidiAppend with no answer in 60 s (more for a large one) ends the Run, as cursor-agent does"`（与本地 `appendTimeoutMs ?? 6e4` 一致）；h2 判定失败后 10 分钟内后续 Run 直走 HTTP/1.1

**证据 G：Connect 协议本身的限制（协议层根因）**

Connect 官方协议文档 https://connectrpc.com/docs/protocol/ 原文：

> "Bidirectional streaming requires HTTP/2, but the other RPC types also support HTTP/1.1."

这就是为什么 HTTP/1.1 下必须拆成「RunSSE 下行流 + BidiAppend 上行 Unary」—— **HTTP/1.1 没有双向流的表达方式**。

**协议层可行性判断（回答问题 4）**：

1. **chunked 请求体 + 流式响应不能实现真正的双向流**。HTTP/1.1 的请求与响应是严格串行的两个半连接，客户端在写完 chunked 请求体之前，服务端的响应只能缓冲不能送达；而 chunked 请求体一旦写完（发终止块），就不能再追加。`cursor-core` 的 README 直接印证：`"httpx cannot do true full-duplex (it finishes the request body before reading the response)"`（https://pypi.org/project/cursor-core/）。
2. **HTTP/1.1 Upgrade 理论上可以做协议切换**，但这条路走不通，有两个独立理由：
   - **协议语义已上移**：`Upgrade` 的规范定义在 RFC 9110 §7.8（`/tmp/rfc9110.txt:2798`，配套 `101 (Switching Protocols)` 见 `:2822`），RFC 9112 不再包含该条款——实测 `grep -c -i "upgrade" /tmp/rfc9112.txt` 返回 **0**，`grep -c "101" /tmp/rfc9112.txt` 同样返回 **0**。也就是说 Upgrade 是「应用层可选协商」，不是连接层的通用能力。
   - **Cursor 服务端不提供任何 Upgrade 端点**：没有任何证据（本机 bundle、8 个开源实现、官方文档）表明 `api2.cursor.sh` 会回 `101 Switching Protocols`。此路不可行。
3. **HTTP/1.1 pipelining 不解决问题**：RFC 9112 §9.3.2（`/tmp/rfc9112.txt:1397`）规定服务端 MUST 按请求到达顺序回响应，且 SHOULD NOT 在非幂等方法的最终响应返回前 pipeline 后续请求。BidiAppend 虽是幂等白名单成员，但 pipelining 仍然**无法让上行与下行在同一条连接上并发**——上行请求发出后，其响应必须排队等前面的响应完成。
4. **结论**：HTTP/1.1 下唯一可行的形态就是 Cursor 自己实现的「独立下行流 + 逐条上行 Unary」，本质上是**伪双工**，且上行必须占用独立的 TCP 连接。

---

### 1.4 原生客户端长回复时的重连与保活行为（问题 5）

**证据 A：HTTP/2 分支有主动 keepalive**

`index.js @1840234`：`pingIntervalMs:1e4, pingTimeoutMs:2e4, pingIdleConnection:!0` —— 每 10 秒发 HTTP/2 PING，20 秒无响应判死。第三方 pi-cursor-reins 文档一致："HTTP/2 PING 每 20s"。

**证据 B：应用层心跳每 5 秒一次**

`AgentClientMessage` 的 oneof field 7 是 `client_heartbeat`（pi-cursor-reins PROTOCOL-AGENT.md 原文："每 15s 一个空 ClientHeartbeat"；opencodex devlog 说 senpi/OpenCodex 都是每 5s）。本地 bundle 的 `proto_fields.rs:77` `HEARTBEAT_PAYLOAD = 7` 与之对应。

**证据 C：重连走应用层 resume，不是同连接续传**

`index.js @3518683`：重试时构造 `ConversationAction{action:{case:"resumeAction", value:new n.qKo}}` —— 即**新开一条流**，用 `resumeAction` 让服务端从检查点继续。

`index.js @3510371` 起的 turn-runner 重试：基础退避 `ne=1e3`，上限 `se=6e4`，`Math.min(n*2**t, se)` 加 20% 抖动；有保护串 `"Resume attempts are streaming but not producing checkpoints; stopping automatic resume"`（连续 2 次无 checkpoint 的 resume 即放弃）。

**证据 D：失败分类枚举（说明真实世界里的失败形态）**

`index.js @3506543`：

| 分类 | 触发条件 |
| --- | --- |
| `append_fatal` | `cursorBidiAppendFatal` |
| `alpn_failure` | `Unavailable` + `"ALPN protocol failed to negotiate"` |
| `poll_seqno_gap` | transportMode 未定义或 `http1_poll` + `Unavailable` + `"Unexpected seqno"` |
| `http_464` | HTTP 464 |
| `http_404_unimplemented` | 404 Unimplemented |
| `idle_deadline` | `DeadlineExceeded` |
| `stream_closed_early` | `"unsupported content type null"` |
| `socket_reset` / `stall` / `other` | — |

重试上限 `zt={serverCap:3, transportCap:10}`。

**证据 E：HTTP/2 连接池 15 分钟轮换**

`index.js @2841865`：`idleConnectionTimeoutMs:9e5`（15 分钟）；第三方 cursor-opencode-provider 的 `HTTP2_SESSION_MAX_AGE_MS = 15 * 60_000` 完全一致。

**证据 F：本项目已实测的 30 秒切断（一手数据）**

`docs/13-open-issues.md:25`（C-11）：

> "Cursor 上游每条连接寿命约 30 s；单条流无法承载长时间生成；4500 字任务在续接上限 0/1/2/3/5 下**都完不成**"
> 依据："13 个切断样本全部落在 28.5–29.6 s、空闲 0–49 ms"

`docs/15-stability-report.md:36`、`:124`（连接寿命 28.4–29.9 秒，空闲 0–640 ms）、`:249`（"第一次连接在 30 秒寿命处被切断，续接那一次的上行 append 走了**新建的 TLS 连接**"）。

**结论**：原生客户端在 HTTP/2 下靠「同连接 PING + 应用层心跳」维持长流，正常情况下不需要重连；一旦连接死掉，靠 `resumeAction` 新开流续传。**但 Cursor 服务端/中间网络对单条连接存在约 30 秒的生命周期限制**，这不是客户端行为能绕过的。

---

### 1.5 宿主与本项目现状（决定架构可行性的边界）

**证据 A：宿主 reqwest 未启用 h2 feature —— WASM 插件无法直接走 HTTP/2**

- 宿主二进制 `/Applications/Agent2API.app/Contents/MacOS/agent2api`（117 980 560 字节）内含字符串 `"http2 feature is not enabled"`（偏移 @44333204 / @100873512，位于 reqwest 的 h2 客户端模块中）
- 同处还有 `"Connection is HTTP/1, but request requires HTTP/2"`
- 宿主内部确实有 HTTP/2 能力，但那是 **JS 网关运行时**的：`installHTTP2()` 打补丁 `http2.connect`，通过代理隧道后 `ALPNProtocols: ["h2"]`（偏移 @38125657）。这条路径服务的是宿主自身的 JS 侧，**不是 WASM 插件的 `http.open`**

**证据 B：SDK 的 `http` 模块只提供一次性正文 + 串行读**

`~/.cargo/git/checkouts/agent2providers-68c30a5ed6c5204b/b35b163/wasm/sdk/src/http.rs`：

- `:21` `pub fn open(method, url, headers, body: Option<&Value>) -> Result<Response>`
- `:41` `pub fn open_timeout(..., timeout_ms: u64)`
- `:59` `pub fn open_raw(method, url, headers, body: Option<&[u8]>)`
- `:64` `pub fn open_raw_timeout(...)`
- `:246-253` `pub fn read(&mut self) -> Result<Option<Vec<u8>>>` —— **单连接串行阻塞读，无并发读接口**
- 正文要么 inline（`raw_params` 把整份 body Base64 编码后一次提交），要么走 `Resource`（`resource.create/append/seal`，分片写入后**封存**再提交，`:140-161` `seal_and_open_resource`）。**没有任何分块上传请求体的接口。**

**证据 C：SDK 确实暴露 WebSocket 能力**

`wasm/sdk/src/websocket.rs`（22 行全文）：

```rust
pub struct WebSocket { id: String }
impl WebSocket {
    pub fn open(url: &str, headers: Value, protocols: &[String]) -> Result<Self> {
        let value = host("ws.open", json!({ "url": url, "headers": headers, "protocols": protocols }))?;
        ...
    }
    pub fn read(&self) -> Result<Value> { host("ws.read", json!({ "id": self.id })) }
    pub fn send_text(&self, text: &str) -> Result<()> { ... }
    pub fn send_bytes(&self, bytes: &[u8]) -> Result<()> { ... }
}
impl Drop for WebSocket { fn drop(&mut self) { let _ = host("ws.close", json!({ "id": self.id })); } }
```

宿主二进制中存在能力名 `websocket.v1`（偏移 @38158590 / @38276954 / @42822610），以及 `script.ws.open` / `script.ws.read` / `script.ws.send` / `script.ws.abort` RPC（@38129370 起的 `GatewayWebSocket` 类）。**即：宿主具备 WebSocket 能力，且对 WASM 插件以 `websocket.v1` 声明开放。**

**证据 D：本项目当前实现（关键差距）**

| 位置 | 内容 |
| --- | --- |
| `src/chat.rs:1` | `//! Cursor Agent RunSSE + BidiAppend chat forward (HTTP/1.1, Magpie-aligned).` |
| `src/chat.rs:39-81` | `pub(crate) fn bidi_append(headers: &Value, request_id: &str, msg: &[u8], seq: u64, append_timeout_ms: u64) -> Result<()>` —— 用 `http::open_raw_timeout` **新开一条 HTTP 连接** POST 到 `{API}/aiserver.v1.BidiService/BidiAppend`，body 为 `APPEND_DATA`(hex) + `APPEND_REQUEST_ID` + `APPEND_SEQ`，content-type `application/proto` |
| `src/chat.rs:1127` | RunSSE 连接：`format!("{}/agent.v1.AgentService/RunSSE", client::API)` |
| `src/stream.rs:725` | `heartbeat_ms: 5_000` —— 每 5 秒一次上行心跳 |
| `src/chat.rs:1217-1237` | 心跳通过 `bidi_append` 发送，失败不立即判死，连续超过 `heartbeat_retries`（`stream.rs:728` = 1）才判流死 |
| `src/client.rs:8` | `pub const API: &str = "https://api2.cursor.sh";` |
| `wasm.json:4-18` | `requires` 里**没有** `websocket.v1`；`origins` 只有 `https://api2.cursor.sh` 与 `https://cursor.com` |

**这就是 30 秒断连的机制解释**：插件的 RunSSE 下行流是一条长连接，但**每 5 秒的心跳走的是另一条独立 TCP 连接**（`bidi_append` 新开）。在 Loon 的 TUN 代理下，**下行流那条连接上「最后一个上行字节」之后约 30 秒就被代理回收**——因为那条连接在上行方向永久静默（HTTP/1.1 请求体早已发完）。心跳虽然在发，但发在别的连接上，救不了下行连接。

---

## 二、推测 / 待验证

以下内容**没有直接证据**，属于推断，必须在实施前用实验证伪或证实。

### 2.1 30 秒是代理侧还是服务端侧的限制（未定论）

- 现有实测（`docs/15-stability-report.md:124`）显示切断落在 28.4–29.9 秒，空闲 0–640 ms。这个分布既符合「代理空闲回收」，也符合「服务端连接寿命上限」。
- **待验证**：用直连（不经 Loon）跑同样的长请求，看是否仍在 30 秒切断。如果直连不限长，则 30 秒是代理侧的 TUN 空闲回收；如果直连也切断，则是 Cursor 服务端策略。这个实验决定了「同连接上行保活」是否真的有效——如果是服务端硬限制，保活也救不了。
- 注意 `docs/13-open-issues.md:26`（C-12）指出宿主凭据加密存储，无法在插件外做直连对照，所以这个实验只能在插件内部改造后用 `clientVersion` 分组对照完成。

### 2.2 代理是否把「上行静默」当作空闲判据（推断）

- 推断：Loon 这类 TUN 代理通常对每条 TCP 流维护「双向最后活动时间」，若只按上行计，则下行持续也会被判定空闲。
- **反证**：本项目实测「即使下行持续也照断」（任务背景 m00002 已实测），这**支持**该推断。
- 但仍需验证：是「上行静默」还是「总吞吐低于阈值」还是「固定 TTL」。

### 2.3 宿主 WebSocket 能力能否连 Cursor（前提不成立，但需确认）

- `websocket.v1` 能力存在，但**前提是 Cursor 有 WS 端点**——1.2 节已证明没有。所以这条路**在当前协议下不可用**，除非 Cursor 未来上线 WS 端点。
- **待验证**：`websocket.v1` 是否对任意 origin 开放，还是按插件 manifest 的 `origins` 白名单限制（宿主二进制里有 "单次插件调用连接数超限" 之类串，说明有配额）。这个结论只影响「未来若有 WS 端点能否用」，不影响当前方案选择。

### 2.4 `api2direct.cursor.sh` 直连桥接域名（未验证可用性）

- `4323.index.js @47690`：`directBridgeUrl` 把 `"api2.cursor.sh"` 替换为 `"api2direct.cursor.sh"` 并带 `hostHeader`。
- 推测：这是绕过某些中间层的直连域名，可能不受代理的 30 秒策略影响。
- **待验证**：该域名是否接受同一套鉴权、是否支持 RunSSE/BidiAppend。如果支持，这可能是**成本最低的规避方案**。

### 2.5 `RunPoll` 轮询通道的实际行为（未验证）

- `index.js @6110052`：`BidiPollRequest` 字段 `["BidiPollRequest|1 request_id #0|2 start_request 8?"]`，`BidiPollResponse` 字段 `["BidiPollResponse|1 seqno 3|2 data 9|3 eof 8?"]`
- 推测：这是 `http1_poll` 模式用的轮询通道，客户端定期 POST 拉取增量。如果是**短轮询**，则每条连接都是短命的，**天然不受 30 秒限制**——但会带来延迟（轮询间隔）与请求数放大。
- **待验证**：轮询间隔、单次响应上限、是否与 RunSSE 共用 requestId 命名空间。这是候选方案 C 的基础。

### 2.6 服务端是否接受「BidiAppend 与 RunSSE 同连接」（协议层已排除，非待验证项）

- HTTP/1.1 语义上，一条连接上 RunSSE 的响应还没结束时，无法在同连接上再发 BidiAppend 请求（响应必须串行）。所以「同连接上行」在 HTTP/1.1 下**物理不可能**，除非用 pipelining 且服务端支持并发处理——RFC 9112 §9.3.2 只允许对 safe 方法并行处理，且响应必须按序返回，RunSSE 是长响应，会永久阻塞后续 BidiAppend 的响应。
- **结论**：这条**不属于待验证**，是协议层不可能。列在第二节是为了明确排除，避免后续有人把它当成候选方案重新评估。

---

## 三、对本项目的架构含义

### 3.0 问题的本质

当前架构（`src/chat.rs:39-81` + `:1127`）是：

```
连接 A: POST /agent.v1.AgentService/RunSSE   ← 长下行流，上行在请求头之后永久静默
连接 B: POST /aiserver.v1.BidiService/BidiAppend ← 每 5 秒一条新连接发心跳
```

**问题不在心跳频率，而在心跳走错了连接。** 连接 A 在上行方向从请求体发完那一刻起就永久静默，任何「上行静默 30 秒回收」的策略都会杀掉它，而下行数据再多也不改变这一点。

### 3.1 候选方案 A：宿主侧 HTTP/2 直通（治本，但被宿主能力卡住）

**做法**：让 RunSSE 走真正的 HTTP/2 bidi `Run`，心跳与工具结果写在**同一条流**上。

**前提**：
1. 宿主 reqwest 必须启用 h2 feature —— **当前不满足**（`/Applications/Agent2API.app/Contents/MacOS/agent2api` 内含 `"http2 feature is not enabled"`）
2. SDK 必须暴露 HTTP/2 会话接口 —— **当前不满足**（`wasm/sdk/src/http.rs` 只有 `http.open/read/close`）

**评价**：这是唯一能真正复刻原生客户端行为的方案，但**需要改宿主**，超出本插件范围。可以作为向宿主维护者提的需求（"给 WASM 插件开放 http2 bidi 能力"）。

**注意**：宿主二进制里确实有 `installHTTP2()` 与 `ALPNProtocols: ["h2"]`，说明宿主 JS 侧已经有完整的 h2-over-proxy-tunnel 能力。**如果宿主愿意把这条能力以新的 host 方法（如 `http2.open`）暴露给 WASM，方案 A 立刻可行**，且代理隧道逻辑已经写好了。这是性价比最高的长期方向。

### 3.2 候选方案 B：改走 `api2direct.cursor.sh` 直连桥接域名（成本最低，需验证）

**做法**：把 `client::API` 从 `https://api2.cursor.sh` 换成 `https://api2direct.cursor.sh`（`4323.index.js @47690` 的 `directBridgeUrl` 逻辑），带 `hostHeader`。

**前提**：
1. 该域名接受同一套 Bearer 鉴权（待验证）
2. 该域名支持 RunSSE 与 BidiAppend（待验证）
3. 该域名不在 Loon 的 30 秒回收策略覆盖范围内（待验证）

**评价**：改动量最小（改一个常量 + 加一个头），但**完全建立在未验证的假设上**。建议作为**第一个实验**：写一个只读探针，对 `api2direct.cursor.sh` 发一次 `GetUsableModels` unary 请求，看是否 200。如果 200，再跑长流实验。

### 3.3 候选方案 C：短轮询通道 `RunPoll`（绕开长连接，但改变延迟特性）

**做法**：用 `agent.v1.AgentService/RunPoll`（`index.js @1821804` 的 `runPoll`，ServerStreaming）+ `BidiPollRequest/BidiPollResponse`（`@6110052`）替代 RunSSE。

**前提**：
1. 需要逆向出 RunPoll 的完整请求/响应语义（字段号已在 bundle 里，但轮询节奏、seqno 语义未验证）
2. 需要确认 RunPoll 是否也受 30 秒限制（如果每次轮询都是新连接，则天然免疫）

**评价**：这条路**放弃了流式**，改成「客户端定期拉取增量」。对 OpenAI 兼容层来说，只要插件内部把轮询结果转成 SSE 输出，调用方无感。代价是**首字延迟增加一个轮询周期**，且请求数放大（每个轮询周期一次请求）。

**风险**：如果 RunPoll 的轮询本身也需要一条长连接保活，那就没解决问题。

### 3.4 推荐顺序

1. **先做方案 B 的探针实验**（1 小时，零风险）：验证 `api2direct.cursor.sh` 是否可用。如果可用，这是成本最低的解法。
2. **同时向宿主提方案 A 的能力需求**：宿主已有 h2-over-tunnel 实现，只差暴露。这是唯一治本的方向。
3. **方案 C 作为兜底**：如果 B 不可用、A 短期做不了，再投入逆向 RunPoll。它牺牲延迟换稳定性，对「长回复不被切断」这个目标来说是有效的。
4. **不建议**：任何基于 WebSocket 的方案（1.2 节已证明 Cursor 没有 WS 端点）；任何「HTTP/1.1 同连接上行」的方案（1.3 节已证明协议层不可能）。

### 3.5 短期缓解（不改传输，只改策略）

在等待上述方案落地期间，现有 soft-continue 机制（`src/chat.rs:33-37`）可以调整：

- `maxStreamContinues` 默认 2 太低。`docs/15-stability-report.md:38` 实测「6 779 字符回复需要 4 次续接」，建议默认值提到 4–5。
- 续接时的**去重裁剪**（`src/resume.rs` 的 `ResumeFilter`）已经存在，但要确认它在「续接请求本身也被切断」时不会累积误差。
- `docs/13-open-issues.md:28`（C-14）记录的「续接那一次上行 append 走新建 TLS 连接且握手失败」——这个失败在方案 B/A 下都会消失（因为不再需要独立的上行连接）。

---

## 四、附：核查过的开源项目清单（问题 3）

| 项目 | 找到？ | 传输层要点 | 证据 |
| --- | --- | --- | --- |
| **cursor-core** | 部分 | PyPI 包，Python 客户端，用 `h2` 库驱动 HTTP/2 做真双工；明确说 `httpx` 做不到 | https://pypi.org/project/cursor-core/ （页面有 JS 挑战，摘要经 web_search 取得） |
| **reverse-cursor-agent** | **未找到** | 多轮 web_search 无任何可信仓库 | — |
| **cursor-opencode-provider** | 是 | `node:http2` ClientHttp2Session，按 origin 缓存，15 分钟轮换，`session.ping()` 健康检查 | https://raw.githubusercontent.com/oakimov/cursor-opencode-provider/main/src/transport/connect.ts |
| **opencodex** | 是 | 默认 HTTP/2 Run；PR #1903 加 HTTP/1.1 兼容层（RunSSE + BidiAppend） | https://github.com/lidge-jun/opencodex/pull/1903 |
| **pi-cursor-reins** | 是 | HTTP/2 bidi，`application/connect+proto`，15s 应用心跳 + 20s PING | https://cdn.jsdelivr.net/npm/pi-cursor-reins@0.3.1/docs/PROTOCOL-AGENT.md |
| **oxicode-ai** | 是 | Rust，reqwest + rustls，ALPN 协商 h2，完整 Connect 帧编解码常量 | https://docs.rs/oxicode-ai/0.73.0/src/oxicode_ai/providers/cursor.rs.html |
| **cursor-tap** | 是 | 抓包工具，确认全是 gRPC/Connect + protobuf；能看到 RunSSE 与 BidiAppend | https://github.com/burpheart/cursor-tap |
| **@magpie-community/opencode-cursor-auth** | 是 | HTTP/2 优先，失败后 10 分钟内降级 HTTP/1.1；BidiAppend 并发 16、超时 60s | https://raw.githubusercontent.com/magpie-community/plugins/b73674594dc1a2a9fe10c7e152703269eeac6182/packages/cursor/README.md |
| **@pi-stef/cursor** | 是 | `docs/protocol.md` 确认 Run/RunSSE/GetUsableModels；`h2-bridge.mjs` 是 Node HTTP/2 子进程 | https://cdn.jsdelivr.net/npm/@pi-stef/cursor@0.1.3/src/docs/protocol.md |
| **9router** | 是 | 报错文档明确 AgentService 是 h2-only | https://errors.standardbeagle.com/decolua/9router/http-2-is-required-for-cursor-agentservice-endpoi/ |
| cursor-api / cursor-to-openai / cursor-proxy | 未逐一核查 | 本轮时间用在高价值证据上，未系统检索 | — |

---

## 五、一句话总结

**Cursor 原生走的是 HTTP/2 Connect 双向流 `AgentService/Run`，没有任何 WebSocket 对话端点；HTTP/1.1 下官方只提供「RunSSE 下行 + BidiAppend 逐条上行」的伪双工兼容层。本项目当前正是这个兼容层，心跳走独立连接导致下行连接在上行方向永久静默，被代理在 30 秒处回收。最有希望的方向是让宿主把已有的 h2-over-proxy-tunnel 能力暴露给 WASM 插件（治本），短期可先验证 `api2direct.cursor.sh` 直连域名是否绕过该限制（成本最低）。**


---

## 8. RunPoll 短轮询可行性（追加取证）

> 取证范围：`~/.local/share/cursor-agent/versions/2026.11.22-e9042b2/index.js`（8 507 194 字节，单行压缩，偏移为该文件内字节偏移）。只读，未发任何网络请求。以下「@偏移」均指该文件。

### 8.1 RunPoll 的 proto 定义

**方法声明**（`index.js @1807694`）：

```js
runPoll:{name:"RunPoll",I:c.hD,O:c.xy,kind:u.I.ServerStreaming}
```

- `I`（请求类型）= `c.hD` = **BidiPollRequest**
- `O`（响应类型）= `c.xy` = **BidiPollResponse**
- `kind` = **ServerStreaming**（服务端流，不是 bidi，也不是 Unary）

**类型定义来自 `aiserver/v1/bidi_pb.js`**（`index.js @6093111`，导出表 `{$r:()=>o, Qd:()=>c, hD:()=>l, xy:()=>d, yq:()=>u}`）：

```js
class o ... $(){return["BidiRequestId|1 request_id 9"]}
class c ... $(){return["BidiAppendRequest|1 data 9|2 request_id #0|3 append_seqno 3|4 data_binary 12",o]}
class u ... $(){return["BidiAppendResponse"]}
class l ... $(){return["BidiPollRequest|1 request_id #0|2 start_request 8?",o]}
class d ... $(){return["BidiPollResponse|1 seqno 3|2 data 9|3 eof 8?"]}
```

字段号与含义（`|N name T` 为 protobuf-es 的 compact 描述格式：字段号 + 名称 + 类型码，类型码 `9`=string、`3`=int64、`8`=bool、`12`=bytes、`#0`=message、`?`=optional）：

| 消息 | 字段号 | 名称 | 类型 | 含义 |
|---|---|---|---|---|
| **BidiPollRequest** | 1 | `request_id` | message `BidiRequestId` | 要轮询的会话 ID（`BidiRequestId.request_id` 是 field 1 string） |
| | 2 | `start_request` | optional bool | 首次轮询时置位，表示「这是我这一轮的起始请求」 |
| **BidiPollResponse** | 1 | `seqno` | int64 | 该响应片段在整个输出流中的序号 |
| | 2 | `data` | string | 数据片段 |
| | 3 | `eof` | optional bool | 流结束标记 |

**关键结构事实**：`RunPoll` 复用的就是 `BidiService` 那一套轮询类型（同一个 `bidi_pb.js` 模块导出的 `hD`/`xy`），而 `RunSSE` 的请求类型是 `c.$r` = **`BidiRequestId`，只有一个 `request_id` 字段**（`index.js @1807694` 的 `runSSE:{...,I:c.$r,O:y.Oy,...}`）。

### 8.2 官方客户端在什么条件下走 RunPoll —— **实际从未走**

**这是本轮最重要的负面结论：RunPoll 在本 build 里是纯声明，没有任何调用点。**

- 全文检索 `RunPoll`：**1 处命中**，即上面 @1807694 的方法声明本身。
- 全文检索 `runPoll(`（函数调用形态）：**0 处**。
- 全文检索 `methods.runPoll`：**0 处**。
- 跨 5 个版本目录（`.2026.10.14-941492e`、`.2026.10.22-27dcf5f`、`2026.03.18-f6873f7`、`2026.09.26-dd393fe`、`2026.11.22-e9042b2`）扫描所有 `.js/.mjs/.cjs/.node`：每个版本都只有 `index.js` 里 1 处 `RunPoll` + 1 处 `runPoll` + 2 处 `BidiPoll`，**没有任何版本存在调用点**。

**Run→RunSSE 的降级 mapper 也不包含 RunPoll**（`index.js @1817069`）：

```js
class N{map(t){if(t.name===w.methods.run.name)return{name:"RunSSE",I:c.$r,O:t.O,kind:u.I.ServerStreaming};throw new Error(`Unknown method: ${t.name}`)}}
```

即 HTTP/1.1 模式下官方只把 `Run` 重写成 `RunSSE`，其它方法一律抛 `Unknown method`。**官方 h1 回退路径里没有 RunPoll 这一档。**

**`http1_poll` 这个 transport mode 是个"空壳"**：

- `index.js @3468689`：`st=new Set(["http2","http1_sse","http1_poll","websocket"])` —— 只是 metrics 标签白名单（`function it(t){return void 0===t?"unknown":st.has(t)?t:"other"}`，供 `agent_client.stream.stall.count` 等指标用）。
- `index.js @3490665`：错误分类里 `if((a||"http1_poll"===e.transportMode)&&i===R.C.Unavailable&&s("Unexpected seqno"))return"poll_seqno_gap"` —— 说明**服务端确实会在 seqno 不连续时报 `Unexpected seqno`**，但这个分支在当前 CLI 里没有触发者。
- 除这两处外，全文再无 `http1_poll` / `PollStream` / `useHttp1Poll` 之类的实现。

**旁证：Poll 是一套通用约定，不止 Run**。`AiService` 里成对存在 `Xxx` / `XxxSSE` / `XxxPoll` 三胞胎，且 Poll 一律用同一对 `BidiPollRequest`/`BidiPollResponse`：

```js
// index.js @5672126
streamComposerEnhancer:{name:"StreamComposerEnhancer",I:n.d$v,O:n.Ftz,kind:s.I.BiDiStreaming},
streamComposerEnhancerSSE:{name:"StreamComposerEnhancerSSE",I:C.$r,O:n.Ftz,kind:s.I.ServerStreaming},
streamComposerEnhancerPoll:{name:"StreamComposerEnhancerPoll",I:C.hD,O:C.xy,kind:s.I.ServerStreaming},
// 同类：streamSttPoll @5671937 附近、streamBugBotAgenticPoll @5669036、streamUiBestOfNJudgePoll @5669319
```

这几个 `*Poll` 同样**各自只有 1 处命中（声明本身），无调用点**。结论：Poll 是 Cursor 后端提供的「Connect bidi 的服务端流等价物」通用通道，但**当前 CLI 版本完全不使用它**。

**调用频率与退避：未取到。** 既然没有调用点，就不存在间隔常量与退避策略可取证。**推测**：若服务端按 SSE 语义实现，一次 Poll 请求等价于一次「从现在开始的服务端流」，间隔应由客户端控制，官方未给参考值。

### 8.3 增量还是累计快照 —— 增量（seqno 语义）

`BidiPollResponse` 有 `seqno:int64`（field 1）+ `data` + `eof`。`seqno` 的存在本身表明响应是**按序号递增的增量片段**，而不是「自请求开始以来的累计快照」——累计快照不需要序号，只需要总长度或快照 ID。

更强的直接证据是服务端错误串 `Unexpected seqno`（`index.js @3490665`）：服务端**会校验 seqno 的连续性**，不连续即报 `Unavailable`。若响应是累计快照，重复轮询只会拿到重复数据，服务端没有理由对序号做连续性校验。

**同一 requestId 重复轮询是否重复返回**：**推测**（未取到直接证据）——按 seqno 语义，客户端应带上「已消费到的 seqno」，服务端返回该 seqno 之后的新片段；`BidiPollRequest` 里却**没有** `since_seqno` / `offset` 这类字段（只有 `request_id` 和 `start_request`），因此「续读位置」要么由服务端按 requestId 维护状态，要么通过 `start_request` 区分首轮/续轮。**这是 RunPoll 方案最大的未知点：协议里没有显式的读游标字段。**

### 8.4 客户端放弃下行后服务端是否继续生成 —— **未取到直接证据**

在 `index.js` 全文检索以下关键词，**均无与 agent run 生命周期相关的命中**：

| 关键词 | 命中数 | 命中内容 |
|---|---|---|
| `no subscriber` / `No subscriber` | 0 | — |
| `session closed` / `sessionClosed` | 0 | — |
| `generation stopped` / `run abandoned` / `orphan` | 0 | — |
| `abandoned` | 6 | 全部无关：`@2226205` 持久聊天目录改名 `.abandoned-`；`@4768961`–`@4771426` 是 `Oy` 类的懒加载缓存 `abandonedLoads`/`abandonLoad`；`@2298748` 见下 |
| `subscriber` | 1 | `@2341636` statsig 缓存订阅，无关 |

**唯一相关的间接线索**：statsig 开关 `agent_disable_abandoned_step_abort:!1`（`index.js @2298734`，默认 **false**，即「放弃步骤时中止」是**默认开启**的行为）。开关名 `abandoned_step_abort` 表明系统里存在「步骤被放弃 → 中止」的逻辑，但该开关在 bundle 内的使用点**未取到**（全文仅此 1 处，只在默认值表里出现）。

**推测**：结合 `index.js @3504563` 的重连逻辑——重连时构造 `ConversationAction{action:{case:"resumeAction",value:new n.qKo}}`——客户端恢复靠的是**应用层 resume（新开一次 Run/RunSSE 带上 resume 动作）**，而不是「原会话继续跑、我回来读」。这暗示服务端在客户端断开后**不保证继续生成**，否则不需要 resume 机制。但这是推断，**没有直接证据**。

### 8.5 RunSSE 请求体是否按流式多帧解析 —— **否，请求体只有一个字段**

`index.js @1807694`：`runSSE:{name:"RunSSE",I:c.$r,O:y.Oy,kind:u.I.ServerStreaming}`。

`c.$r` 指向 `index.js @6093111` 模块导出的 `o`：

```js
class o ... $(){return["BidiRequestId|1 request_id 9"]}
```

即 **RunSSE 的请求消息是 `BidiRequestId{request_id:string}`，全消息只有 1 个 string 字段，没有任何 repeated / 流式容器字段**。

再看官方 h1 客户端实际怎么发（`index.js @1821121` 起，`N` 类）：`stream()` 里先 `this.mapper.map(e)` 得到 RunSSE 方法，然后 `b=new c.$r({requestId:h})`、`_=(0,p.T$)([b])` —— 把这个**单条**消息编码成 **一个** Connect frame，作为 `v=this.innerTransport.stream(...)` 的请求体一次性交出；此后所有上行都走 `startAppendingInputs` → `bidiAppend`（独立 HTTP 请求）。

**结论**：官方实现里 RunSSE 的请求体是「一个 Connect frame 包着一个只含 request_id 的消息」，**发完即结束**。用 HTTP/1.1 chunked 请求体持续追加 frame 在**协议形状上不成立**——请求消息类型里没有任何字段能承载后续帧，追加的字节只会被当作「第二个消息」而 RunSSE 的请求类型不是流（ServerStreaming 的请求侧是单条消息）。Connect 规范也明确只有 bidi streaming 才允许请求流（见本报告 §1.3 引用的 connectrpc.com 原文）。

**附带说明**：`BidiAppend` 的 `data`/`data_binary`（field 1 / field 4）承载的是**序列化后的 `AgentClientMessage` 字节**，每帧独立编号（`append_seqno`，field 3），在途上限 16 条。也就是说「多帧」这件事在 Cursor 的 h1 设计里是**由 BidiAppend 的 append_seqno 承担**，而不是由 RunSSE 请求体承担。

### 8.6 BidiAppend 与 RunSSE 能否复用同一条 TCP —— **官方实现明确禁止**

证据在 `./src/utils/http-keep-alive.ts`（`index.js @2373271` 模块体，导出 `{Dc:()=>f, ne:()=>m}`）：

```js
const p=new Set([... "aiserver.v1.BidiService/BidiAppend", ...]);   // @2375072 幂等白名单，含 BidiAppend
const f=t=>async e=>{
  if(e.stream || !function(t){
      const{idempotency:e}=t.method;
      return e===a.p.NoSideEffects||e===a.p.Idempotent||p.has(`${t.service.typeName}/${t.method.name}`)
    }(e) || (0,c.QF)("agent_cli_http_keepalive_disabled",{disableExposureLog:!0}))
    return await(r=()=>t(e), d.run(!0,r));       // d = new AsyncLocalStorage
  var r;
  try{return await t(e)}catch(r){...}
}
```

配合同模块的 `m(t)`（`index.js @2373271` 内，导出名 `ne`）对 `http.Agent` 打补丁：

```js
e.addRequest=function(t,...e){
  if(!0!==d.getStore())return void r.call(this,t,...e);
  t.shouldKeepAlive=!1;                       // ← 该请求禁止 keep-alive
  const{freeSockets:n}=this;
  this.freeSockets=Object.create(null);       // ← 清空空闲连接池，强制新建 socket
  try{r.call(this,t,...e)}finally{this.freeSockets=n}
}
```

**推导链**：

1. `e.stream` 对 ServerStreaming 调用为 **true**（Connect 的流式调用都走 stream 路径），因此拦截器第一分支命中 → `d.run(!0, r)` → `addRequest` 里读到 `d.getStore()===true` → **`shouldKeepAlive=!1` 且清空 `freeSockets`**。即 **RunSSE 请求独占一条新建 TCP，用完即关，绝不进池、绝不复用**。
2. `BidiAppend` 的幂等性判定命中白名单 `p`（`"aiserver.v1.BidiService/BidiAppend"` 确实在集合里）→ 走正常分支 → 复用 `http.Agent` 连接池。
3. 两者因此**必然不在同一条 TCP 上**：RunSSE 的连接被显式排除在池外，BidiAppend 用的是池里的连接。这不是"可能不共享"，是**实现层面主动禁止共享**。

补充：h2 路径（默认）下同理——Run 是 `BiDiStreaming`，与 BidiAppend 的 Unary 在同一 `ClientHttp2Session` 上本就是不同 stream，但 h2 的连接池是 4 条 session 轮转（`index.js @2373271` 的 `http2_agent_connection_pool_config.poolSize` 默认 4），BidiAppend 也不保证与 Run 落在同一条 session 上。

### 8.7 对本项目的直接含义

1. **RunPoll 在协议层存在，但在客户端实现层完全不可用**：没有任何调用点、没有请求构造代码、没有 seqno 游标字段、官方 h1 回退只做 Run→RunSSE。若本项目要用 RunPoll，等于**从零逆向一个官方自己都不用的通道**，且缺 `since_seqno` 这类关键语义，风险最高。
2. **用 chunked 请求体在 RunSSE 上持续上行不可行**：请求消息只有 `request_id` 一个字段，协议形状不支持。
3. **BidiAppend 与 RunSSE 共享连接被官方显式禁止**（`shouldKeepAlive=!1` + 清空 `freeSockets`），所以「让心跳搭上下行那条 TCP」这条路在官方实现里就是**故意不做的**，不是遗漏。
4. 综合看，**RunPoll 不是一条低风险出路**：它的真实价值仅限于「若服务端确实在客户端断开后继续生成」，那么理论上可以用「RunSSE 断流 → RunPoll 续读」拼出长回复。但 §8.4 没有任何证据支持「服务端会继续生成」，且 bundle 里的 `resumeAction` 重连机制反向下注。**建议把 RunPoll 降级为"最后兜底"，优先级低于 §3.1 的宿主 h2 直通与 §3.2 的 `api2direct.cursor.sh`。**

