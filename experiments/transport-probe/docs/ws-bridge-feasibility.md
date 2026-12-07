# WebSocket Bridge 可行性（2026-12-07 实测）

> 任务书：`m09701` 第一条。目标不是「再加一条兜底路径」，而是在不改宿主、不改第三方 SDK 的前提下，判断
> **插件 → 用户合法自建/自授权的 WSS Bridge → Cursor 原生 h2 Connect BiDi** 这条链路能否成立、值不值得做。
> 全部结论来自真实宿主调用（实验构建 0.2.7 / 0.2.8 / 0.2.9 / 0.3.0 / 0.3.1，**从未进正式包**），
> 原始输出见 `results/ws-bridge-20261207.log`。

## 一句话结论

**传输能力成立，架构不成立。** SDK 的 WebSocket 确实能做全双工文本 + 二进制（已实测），但
(1) 出站白名单是**安装期静态声明**、不允许通配符，用户自建 bridge 的域名无法在运行时加入；
(2) 宿主只信任**公网 CA**，回环 bridge 必须配一个指向 127.0.0.1 的真域名证书；
(3) 插件必须把 Cursor access token 交给 bridge，托管式 bridge 等于把全体用户令牌集中到一台服务器。
三条叠加后，这条路线**只能作为技术用户自建的实验装置**，不作为产品路径，也不进 v0.2.5 之后的正式插件。

## 实测矩阵

| 组 | 目标 / 条件 | 结果 |
| --- | --- | --- |
| 0 | `origins` 里写 `http://127.0.0.1:9444` | **安装被拒**：`Wasm 网络权限必须是明确的 HTTPS 来源，不允许通配符或路径` |
| 0 | `origins` 里写 `https://127.0.0.1:9443` | **安装通过**（0.2.9 ready） |
| 1 | `ws://127.0.0.1:9444`（未声明） | `forbidden` / `插件请求地址未获网络授权`，openMs=0 |
| 1 | `wss://127.0.0.1:9443`（未声明） | 同上 forbidden |
| 1 | `wss://api2.cursor.sh/`（已声明） | **放行**，openMs=1007，TLS 完成，`WebSocket 握手失败：HTTP 200`（该端点不是 WS） |
| 1 | `wss://echo.websocket.events/`（未声明） | forbidden |
| 2 | `wss://127.0.0.1:9443`，自签证书当叶子证书 | `invalid peer certificate: Other(OtherError(CaUsedAsEndEntity))`，openMs=11 |
| 3 | `wss://127.0.0.1:9443`，自建 CA 签发的真叶子证书（CA:FALSE + serverAuth + SAN IP） | `invalid peer certificate: UnknownIssuer`，openMs=3 |
| 3 | `wss://echo.websocket.org/` | **成功**：openMs=1166，textEcho=true，binaryEcho=true，`binary[b64_len=8]`，pendings=0 |
| 3 | `wss://ws.ifelse.io/` | **成功**：openMs=920，textEcho=true，binaryEcho=true |
| 4 | 静默保持 300 s（不发任何上行） | **29.70 s 被切**，事件 `{"type":"error"}`，无 code / 无 reason |
| 5 | 每 15 s 发一帧、保持 300 s | **306.43 s 存活**，无 close、无 error，20 帧收发对称 |
| 6 | 已声明 https origin 上改用明文 `ws://` | forbidden（不接受明文降级） |

## 七点核查

### 1. origin 白名单与宿主安全策略

- 宿主 WASM 出站策略名为 `https_exact_origins_no_redirects`；**WS 与 HTTP 共用 manifest `origins`**，没有独立的 WS 白名单。
- 安装期校验要求每条 origin 是「明确的 HTTPS 来源」：通配符、路径、明文 `http://` 一律拒绝（组 0 实测）。
- 运行期未声明 origin 直接 `forbidden`，且 openMs=0 —— 连 TCP 都没发出去，说明是策略层拦截而非网络失败。
- **关键限制：`origins` 是安装包里 `wasm.json` 的静态字段，宿主没有运行时增补 origin 的接口。** 用户想连自己的服务，必须改 `wasm.json` 并重新打包安装。

### 2. 本地 / 用户自部署 WSS 服务

- 回环地址**可以**写进 `origins`（`https://127.0.0.1:9443` 安装通过），连接也确实发起到了本机。
- 失败只发生在证书校验：宿主二进制里有 `DigiCert Global Root`、`ISRG Root X1`、`Amazon Root CA`、`GlobalSign Root` 等根证书名，**没有** `Security.framework`/`SecTrust` 相关字符串 → 倾向判断为内置 webpki-roots（不读系统钥匙串）。这是**推测**，未拿到直接证据。
- 若推测成立：回环 bridge 想被信任，只能用一个**公网 CA 签发、域名解析到 127.0.0.1** 的证书（自备域名 + DNS-01 + `/etc/hosts` 或 A 记录）。否则必须让宿主信任自建 CA —— 那是改宿主信任库，任务书禁止。
- 由此，「本地一键 bridge」的部署门槛被抬到：自备域名 + ACME + 改 hosts + 重新打包插件。**不值得**。

### 3. 双向二进制帧

- 已实测成立：文本与二进制都能发、能收（`send_text` / `send_bytes` / `read` → `binary` 带 base64）。
- 对 Cursor Connect 帧（HDLC 风格 5 字节头 + protobuf）来说，二进制帧是唯一合适的载体 —— 这一点不是障碍。

### 4. 心跳、取消、背压、异常关闭

| 能力 | SDK 现状 | 对 bridge 的影响 |
| --- | --- | --- |
| WS ping 控制帧 | **没有接口** | 只能靠应用层帧保活；服务端 ping 是否被宿主自动回 pong **未验证** |
| 读超时 / 精细调度 | **没有**；`read()` 阻塞，静默时约 **20 s** 才返回 `pending`（实测 20024 / 20664 ms） | 保活节奏粒度约 20 s，离 30 s 阈值余量很小 |
| 取消 | `Drop` → `ws.close`，无 close code | bridge 侧只能看到「连接断了」，无法区分正常结束与用户取消 |
| 异常关闭上报 | 只有 `{"type":"error"}`，**无 code / reason / 错误链** | 诊断能力明显弱于现有 HTTP 路径（后者有完整 reqwest/rustls 错误链） |
| 背压 | 无发送队列可见性，无水位接口 | 下游 8 MiB 缓冲上限要靠插件自己数（现有 `charge_output` 可复用） |

### 5. 凭据安全与服务认证

- bridge 必须以**用户身份**调用 `api2.cursor.sh`，所以插件必须把 access token 交给 bridge（header 或首帧）。SDK 的 `WebSocket::open` 支持自定义 header，技术上可行。
- 于是只剩两种形态：
  - **用户自建自控**（本机或用户自己的 VPS）：令牌交给用户自己的机器，可以接受。
  - **项目/第三方托管**：全体用户的 Cursor 令牌经过同一台服务器 —— 与任务书「不合理凭据传递」判定一致，**不可接受**。
- bridge 侧认证：SDK 无 mTLS，只能用 header 里的共享密钥 + 网络层限制；没有更强手段。

### 6. 能否完全不改宿主与 SDK

- **能**：`websocket.v1` 是既有能力，探针只用了 `sdk::websocket`，宿主与 SDK 一行未改。
- 但「用户自建 bridge」必须改 `wasm.json` 的 `origins` 并重新打包 —— 这属于改插件自身（任务书允许），对普通用户不现实。

### 7. 部署成本 vs 收益

| 项 | 自建 bridge 路线 | 等宿主支持 h2（C-15） | 换出口（本机 Loon 之外） |
| --- | --- | --- | --- |
| 用户成本 | VPS/域名/证书/服务端程序/监控 + **重打包插件** | 升级宿主 | 换代理客户端或网络 |
| 凭据暴露面 | 令牌多一跳（用户自控） | 不变 | 不变 |
| 维护责任 | 用户自己 | 宿主维护者 | 无 |
| 能解决的范围 | 只解「本机出口 30 s 回收」 | 治本（单连接可 300 s） | 可能治本，取决于新出口 |

结论：**部署成本高、收益与「换出口」重叠、且必须重打包**，不值得作为产品能力。保留为技术用户实验装置，正式建议仍是 C-15（宿主开 h2）+ 生成级续接兜底。

## 对 C-11 的意义（重要）

WS 不是「免保活的长连接」。组 4 的 29.70 s 证明：**换协议不改判据——判据是「该连接上有没有客户端→服务端的上行字节」**。
组 5 的 306.43 s 证明：只要插件每 15 s 发一帧，WS 也能撑住。这与 h1 SSE「每 25 s 写 4 字节就存活」是同一条规律。
所以 WS bridge 的价值不在 WS 本身，而在于**把 h2 上游挪到 Loon 之外**（bridge 自己连 Cursor，不经本机隧道）。

## 复现

```bash
# 1) 实验构建（不进正式包）：/private/tmp/halo-runpoll，分支 experiment/runpoll
#    wasm.json 需含 websocket.v1；origins 按被测目标逐个声明（静态、安装期校验）
# 2) 本地回声服务（自建 CA + 叶子证书）
cd /private/tmp/wsprobe && python3 server.py     # ws://127.0.0.1:9444, wss://127.0.0.1:9443
# 3) 打包安装实验版本
cd /private/tmp/halo-runpoll && bash scripts/pack.sh
# 4) 触发探针（最后一条 user 消息为 JSON）
#    {"wsProbe":true,"targets":["wss://echo.websocket.org/"],"budgetMs":6000,"holdMs":300000,"holdSendMs":15000}
```
