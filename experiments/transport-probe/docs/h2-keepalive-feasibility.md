# RunSSE + HTTP/2 PING 可行性核查

调查对象：现有插件发出的 `agent.v1.AgentService/RunSSE` 请求**是否已经在 HTTP/2 上**，以及宿主/SDK 是否有任何现成开关可以让它在 h2 上并启用 `http2_keep_alive_*`。

结论先写：**当前宿主根本没有编译 HTTP/2 支持，插件侧也没有任何 ABI 能要求 h2。所以「在 RunSSE 同一条连接上发 PING」这条路今天不成立，但不是不可行——需要宿主加三样东西，而一旦加上，很可能连 PING 都不需要（见第四节）。**

---

## 一、宿主二进制证据：reqwest 编译时没有 http2 feature

宿主二进制：`/Applications/Agent2API.app/Contents/MacOS/agent2api`（117,980,560 B）。

```bash
BIN=/Applications/Agent2API.app/Contents/MacOS/agent2api
grep -a -c -F 'hyper-1.11.1/src/proto/h2' "$BIN"   # 0
grep -a -c -F 'h2::client'                  "$BIN"   # 0
grep -a -c -F 'http2_keep_alive'            "$BIN"   # 0
grep -a -c -F 'http2_prior_knowledge'       "$BIN"   # 0
grep -a -c -F 'http2_adaptive_window'       "$BIN"   # 0
grep -a -c -F 'http2_only'                  "$BIN"   # 0
grep -a -c -F 'http2 feature is not enabled' "$BIN"  # >0
grep -a -c -F 'hyper-1.11.1/src/client/conn/http1.rs' "$BIN"  # >0
```

解读：

- `hyper-1.11.1/src/proto/h2` 与 `h2::client` **零命中** → hyper 的 h2 协议模块没有被链接进来。reqwest 未启用 `http2` feature 时，RLS 会把 `hyper::client::conn::http2` 整块去掉，与观察一致。
- `http2_keep_alive_interval` / `_timeout` / `_while_idle` 三个 reqwest 方法名**零命中** → 编译产物里连这些 API 的字符串都不存在，说明不是「有 API 但没配置」，而是「没有这份代码」。
- `http2 feature is not enabled` 这条字符串正是 reqwest 在 h2 未编译时给出的 panic 文案，它存在，与上一条互为印证。
- 只有 `conn/http1.rs`（以及 `hyper-rustls-0.27.9/src/connector.rs`）→ ALPN 只声明 `http/1.1`。

**推论：插件通过 `http.open` 发出的每一个请求（包括 RunSSE）都只能是 HTTP/1.1。**

## 二、行为侧交叉证据：这条连接不可能是 h2

如果 RunSSE 真跑在 h2 上，服务端持续下发 DATA 会耗尽客户端连接级窗口（h2 默认初始窗口 64 KiB），客户端必须回 `WINDOW_UPDATE`。而 `WINDOW_UPDATE` 正是**上行字节**，足以重置 §出口链路的静默计时。

实测却相反：历史 90 条切断样本中，下行已收到 0.94–1.11 MB 之后仍在 `since_req≈30.0 s` 被切（`docs/transport-architecture.md` §1 A 组；6 次复测方差 4 ms）。1 MB 下行在 h2 上必然触发多次 `WINDOW_UPDATE`，连接就不会因「上行静默」被回收。

所以二进制证据与行为证据一致：**RunSSE 当前是 HTTP/1.1。**

## 三、SDK 与宿主 RPC 都没有协议开关

`agent2api-wasm-sdk` rev b35b163（第三方，不可改）：

| 位置 | 内容 |
| --- | --- |
| `sdk/src/http.rs:184-187` | `fn raw_params(...)` → `open_params("http.open", json!({ "method", "url", "headers", "body" }), timeout_ms)` |
| `sdk/src/http.rs:216-219` | `fn open_params(...)` 只在 `Some` 时补 `params["timeout_ms"]` |
| `sdk/src/http.rs:21 / :59` | `open` / `open_raw` 的 body 是 `Option<&Value>` / `Option<&[u8]>`，一次性给全 |

即 SDK 传给宿主的参数固定是 `{method,url,headers,body[,timeout_ms]}`，**没有 protocol / alpn / keepalive 任何字段**。

宿主 JS 侧（`script.http.open` 调用点，二进制内两处实现相同，偏移 38116330 与 94871824）：

```js
const opening = rpc("script.http.open", { id, url, method, headers: requestHeaders, body: encoded, proxy: context.proxy ?? null, trace, provider: context.provider })
```

参数集合是 `{id,url,method,headers,body,proxy,trace,provider}`，同样没有协议层开关。返回值只有 `{id,status,url,headers,headers_raw}`，**不回传实际协商到的 HTTP 版本**，所以插件连「我这条是不是 h2」都无法自证——这也是必须由宿主回传 `protocol` 的原因。

## 四、上游其实支持 h2（所以只差宿主这层）

```bash
echo | openssl s_client -connect api2.cursor.sh:443 -servername api2.cursor.sh -alpn h2,http/1.1 2>/dev/null | grep -E 'Protocol *:|ALPN protocol|Verify return code'
# Protocol: TLSv1.3
# ALPN protocol: h2
# Verify return code: 0 (ok)
```

上游 `api2.cursor.sh` 在 ALPN 里接受 `h2`。当前之所以落到 h1，纯粹是宿主 reqwest 没有编译 h2，ALPN 只报了 `http/1.1`。

## 五、如果宿主开了 h2，还需要 PING 吗？——多数情况不需要

本仓库已完成的对照实验（`results/transport-matrix-20261204-115935.log`）：

| 组 | 条件 | 结果 |
| --- | --- | --- |
| C | h2，不发 PING，只靠服务端 DATA 触发的 `WINDOW_UPDATE` | **SURVIVED 45.08/45.05/45.00 s**，`pings=0`，下行 1.65–1.77 MB |
| D | h2，PING 每 10 s | SURVIVED 65.13/65.06/65.02 s |
| G | `api2.cursor.sh`，PING 每 10 s | SURVIVED 65.86/65.75/65.69 s；另有一次 **300.35 s / pings=29**，status=200 |

也就是说：

- **只要下行还有数据**，h2 的流控反馈本身就构成有效上行，静默计时被不断重置；
- 真正需要 PING（或 `http2_keep_alive_while_idle`）的只有**下行长时间无任何帧**的空窗——例如慢思考阶段、长工具执行阶段。

对 RunSSE 这种持续吐字的场景，h2 很可能直接解决问题，不需要改协议、不需要 PING、不需要动工具调用与请求体构造逻辑；而空窗期仍建议打开 `keep_alive_while_idle` 兜底。

## 六、最小宿主功能需求（交给第三方作者，不改宿主源码）

按「默认行为不变、失败可回退」的原则，最小集合是三条：

1. **R1 编译期启用 h2**
   `reqwest` features 增加 `http2`（连带 `hyper/client/http2` 与 `h2` crate）。hyper-rustls 的 connector 会自动把 ALPN 设为 `["h2","http/1.1"]`，无需额外代码。

2. **R2 暴露协议选择（向后兼容）**
   `script.http.open` 增加可选字段 `protocol: "auto" | "h2" | "h1"`，缺省 `auto`；SDK 侧同步增加可选参数（如 `http.open_raw_protocol(...)`）。缺省时行为与今天完全一致，老插件不受影响。
   - `auto`：交给 ALPN 协商（reqwest 默认 h2 优先）。
   - `h2`：要求 h2，协商不到即报错（避免静默退回 h1 又踩 30 s）。

3. **R3 保活参数**
   宿主配置（kv 或 provider 设置）暴露 `http2KeepAliveIntervalSeconds` / `http2KeepAliveTimeoutSeconds` / `http2KeepAliveWhileIdle`，映射到 `ClientBuilder::http2_keep_alive_interval / _timeout / _while_idle`；或允许 per-request 传 `keepalive_ms`。推荐值：interval 10 s、timeout 10 s、while_idle=true。

4. **R4 可观测（建议，非必需）**
   `script.http.open` 返回值增加 `protocol: "h2" | "http/1.1"`，让插件能把实际协商结果写进请求级诊断，避免以后再靠二进制反推。

**验收标准**（必须由宿主侧改完后实测）：在同一 Loon 网络、同一账号、同一模型、禁用生成级续接的条件下，单条 RunSSE 连接稳定达到 40 / 60 / 120 / 300 s，且 `protocol` 回报为 `h2`。

## 七、现状与边界

- **今天无法在插件里实现**：没有 h2、没有协议参数、没有连接级写法。任何声称「插件内部已用 h2 PING 保活」的说法都是假的。
- **宿主改好之前，现有降级机制（生成级续接）仍是唯一可用手段**，不应删除。
- **h2 是否真能承载 Cursor 的 Connect ServerStreaming 长流，尚未实测**：本机没有可用的 Cursor 授权凭据（`cursor-agent -p` 报 `Authentication required`，`CURSOR_API_KEY` 未设置），因此本轮只做到「协议形状 + 宿主能力」层面的确认，没有伪造 h2 + RunSSE 的实测结果。这一点在获得合法凭据后应作为第一优先验证项。
