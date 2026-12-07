# 网络出口对照实验（Loon / Clash-Mihomo / sing-box）

> 任务书：`m09701` 第二条。目的：把 C-11 的「30 s 回收」在**出口客户端**这个维度上分离出来 ——
> 是 Loon 的实现问题，还是同一个 Shadowsocks 节点/线路的问题。
> 约束：不在本机擅自安装软件、不改用户代理配置；需要人工操作的部分只给步骤与判据。

## 已完成：Loon 基线（2026-12-07，3 次）

| 次 | 目标 | 结果 |
| --- | --- | --- |
| 1 | `stream.wikimedia.org/v2/stream/recentchange`，零上行 | EOF `since_req=30.01 s`，下行 1 196 320 B |
| 2 | 同上 | EOF `since_req=30.01 s`，下行 1 499 726 B |
| 3 | 同上 | EOF `since_req=30.02 s`，下行 1 283 508 B |

原始记录：[results/egress-baseline-20261207.log](../results/egress-baseline-20261207.log)。
与 2026-12-04 的 11 组矩阵（同目标、同判据）完全一致：**下行流量不重置计时，只有上行应用层字节重置**。

## 已完成：Surge 出口对照（2026-12-07，用户把 Loon 换成 Surge for Mac 后重做）

### 出口确认（先证明真的换了客户端）

| 项 | Loon 基线（2026-12-07 09:17） | Surge 组（2026-12-07 09:47 / 10:53） |
| --- | --- | --- |
| 默认路由 | `utun8`（Loon TUN） | `utun8`，`inet 198.18.0.1`（Surge fake-IP 段 198.18.0.0/15） |
| 代理进程 | Loon 主进程在跑 | **Loon 主进程已退出**，仅剩 `com.loon.Loon.LoonHelper`（pid 528）残留 helper；Surge 6.12.0 pid 73270 + helper 73533 + 系统扩展 78717 |
| 系统扩展 | LoonTunnelExtension 启用 | Surge NE 5.0/40 `[activated enabled]`；LoonTunnelExtension 仍标 enabled 但无进程 |
| 系统代理 | 无 HTTP/HTTPS 代理 | `HTTPProxy=127.0.0.1:6152`、`SOCKSPort=6153`（skip-proxy 含 127.0.0.1） |
| DNS | 198.18.0.2 fake-IP | 同段，全部目标解析为 `198.18.1.x` |
| 出口 IP | 未单独测 | **<exit-ip>**（DMIT，Los Angeles US，AS906）；直连 / 6152 / 6153 三路径一致 |

**变量不一致（必须记录）**：Loon 基线节点是 `JP_BW`（日本），Surge 实际出口经 ipinfo 判定为洛杉矶 DMIT，对应配置里的 `US_DM`。
所以 Surge 组相对 Loon 基线是「**代理客户端 + 出口节点**」双变量，不能单独把差异归因给客户端。

### 主矩阵（`run-surge-matrix.sh`，09:47:55–10:17:47，每组 3 次，目标 300 s）

| 组 | 场景 | 结果 |
| --- | --- | --- |
| A | HTTP/1.1 SSE 零上行 | **EOF 30.26 / 30.01 / 30.01 s**，下行 1.48 / 1.08 / 1.20 MB，alpn=http/1.1 |
| E | WebSocket 客户端不发 ping（但会自动回 pong） | RST 93.32 s ×1；SURVIVED 300.02 / 301.00 s ×2 |
| G1 | `api2.cursor.sh` HTTP/2 acks-only（无 PING） | **EOF 30.22 / 30.22 / 30.22 s**，下行 0 B，alpn=h2 |
| G2 | `api2.cursor.sh` HTTP/2 客户端 PING 每 10 s | SURVIVED 300.15 / 300.32 / 300.77 s，pings=29 |

### 补充矩阵（`run-surge-supplement.sh`，10:53:13–10:57:52，每组 3 次，目标 300 s）

| 组 | 场景 | 结果 |
| --- | --- | --- |
| E′ | WebSocket `WS_NO_PONG=1`（客户端一字节不发） | **EOF 29.60 / 29.62 / 29.65 s**，server_pings=1 |
| H | HTTP/1.1 SSE 经 Surge HTTP 代理 `127.0.0.1:6152` | **EOF 30.01 / 30.01 / 30.02 s** |
| I | HTTP/1.1 SSE 经 Surge SOCKS5 `127.0.0.1:6153` | **EOF 30.01 / 30.01 / 30.01 s** |

原始记录：[results/surge-matrix-20261207-094754.log](../results/surge-matrix-20261207-094754.log)、
[results/surge-supplement-20261207-105311.log](../results/surge-supplement-20261207-105311.log)。

### 与 Loon 的对照结论

| 判据 | Loon | Surge | 是否变化 |
| --- | --- | --- | --- |
| h1 SSE 零上行切断点 | 30.01 / 30.01 / 30.02 s | 30.26 / 30.01 / 30.01 s | **无变化** |
| 同判据经代理端口接入 | 未测 | 30.01 s（http 与 socks5 完全一致） | — |
| WS 真静默（客户端不发任何字节） | 29.55 s | 29.60 / 29.62 / 29.65 s | **无变化** |
| h2 acks-only（无 PING） | 30.31 / 30.40 / 30.23 s | 30.22 s ×3 | **无变化** |
| h2 带 10 s PING | 300.35 s（单次） | 300.15 / 300.32 / 300.77 s | 均存活 |

### 正式插件原生单连接验收（禁用生成级续接）

条件：正式 **v0.2.5**，`maxStreamContinues` 临时置 0，真实网关请求，`scripts/smoke-local.sh` 原生段。
判定要求（任务书第 9 条）：插件 attempts=1、插件 continues=0、宿主 attempts=1、`endReason=end_frame`、
`partial=false`、输出完整、上游连接持续达到目标。

| 目标 | 客户端正文跨度 | 插件 attempts | continues | 宿主 attempts | endReason | 判定 |
| --- | --- | --- | --- | --- | --- | --- |
| 40 s | 20.2 s | 1 | 0 | 1 | `transport_cut` | **UNMET** |
| 60 s | 20.6 s | 1 | 0 | 1 | `transport_cut` | **UNMET** |
| 120 s | 0.0 s | 1 | 0 | 1 | `transport_cut` | **UNMET** |
| 300 s | 22.9 s | 1 | 0 | 1 | `transport_cut` | **UNMET** |

四次切断的插件自记连接寿命：29 455 / 29 5xx / （120 s 档首包前即断）/ 29 525 ms，空闲 17–21 ms（切断时数据仍在流动），
错误链末端恒为 `peer closed connection without sending TLS close_notify`。
同一轮里续接段（预算 5）以 3 次 attempt、2 次续接跑完 78.2 s、5046 字符、`end_frame`，
说明**插件本身的读写与续接链路是正常的**，断的是上游单连接。

原始记录：[results/native-acceptance-surge-20261207.log](../results/native-acceptance-surge-20261207.log)。

**判定：换代理客户端不解决 C-11。** 判据依旧是「该 TCP 连接上是否有客户端→服务端的上行应用层字节」，
与客户端实现、接入模式（TUN / HTTP 代理 / SOCKS5）、协议（h1 / h2 / WS）都无关；
只有注入上行字节（PING、WS ping、应用层 `\r\n`）才能续命。
这也再次说明它不是插件缺陷：插件用 HTTP/1.1 + Connect 帧，宿主 reqwest 未启用 h2，
插件在 SDK 能力内**无法**主动注入 HTTP/2 PING（见 C-15）。

## 待人工执行：同一 SS 节点的换客户端对照

### 变量控制（缺一不可）

| 变量 | 要求 |
| --- | --- |
| 账号/节点 | **同一个 Shadowsocks 节点**（同一服务器、端口、加密方式、密码），只换客户端程序 |
| 目标 | 同一 URL 与同一探针：`probes/probe_h1_silent.py`，`--budget 45`，零上行 |
| 宿主机 | 同一台机器、同一网络（同一 Wi-Fi/有线）、同一时段 |
| 其他代理 | 测 A 客户端时必须关掉 B 客户端的 TUN/系统代理，**不允许嵌套隧道** |
| 次数 | 每组 ≥ 3 次 |

节点参数请从 **Loon App 的节点详情**里人工抄录（本仓库与本文档都不记录服务器地址、密码等凭据）。

### A. Clash / Mihomo

1. 安装：任选其一 —— `brew install mihomo`（CLI）、或 Clash Verge Rev / ClashX Meta 桌面端。**本机当前没有安装，需人工决定是否安装。**
2. 建最小配置 `/tmp/egress-mihomo.yaml`（把 `<...>` 换成从 Loon 抄来的同一节点参数）：

```yaml
mixed-port: 7890
allow-lan: false
mode: rule
log-level: info
proxies:
  - name: same-node
    type: ss
    server: <SS_SERVER>
    port: <SS_PORT>
    cipher: aes-256-gcm
    password: <SS_PASSWORD>
    udp: false
proxy-groups:
  - name: PROXY
    type: select
    proxies: [same-node]
rules:
  - MATCH,PROXY
```

3. 只在本进程内生效（不开 TUN、不写系统代理）：`mihomo -d /tmp/mihomo-data -f /tmp/egress-mihomo.yaml`
4. 让探针走它：`https_proxy=http://127.0.0.1:7890 python3 probes/probe_h1_silent.py ...`
   （`probe_h1_silent.py` 目前是裸 socket + TLS，**不支持 http 代理**；要么改用 `--budget` 的 SOCKS 直连变体，要么给 mihomo 开 `tun` 并停掉 Loon 的 TUN。二选一，不能同时开。）
   → 最省事的做法：**停掉 Loon 的 TUN**，让 mihomo 开 TUN，然后原样跑探针。
5. 记录：`python3 probes/probe_h1_silent.py "https://stream.wikimedia.org/v2/stream/recentchange" --budget 45` × 3。

### B. sing-box

1. 安装：`brew install sing-box` 或 `sing-box` 官方 pkg。**本机当前没有安装。**
2. 最小配置 `/tmp/egress-singbox.json`（同样替换 `<...>`）：

```json
{
  "log": { "level": "info" },
  "inbounds": [{ "type": "tun", "tag": "tun-in", "address": ["172.19.0.1/30"], "auto_route": true, "strict_route": true }],
  "outbounds": [{
    "type": "shadowsocks",
    "tag": "same-node",
    "server": "<SS_SERVER>",
    "server_port": <SS_PORT>,
    "method": "aes-256-gcm",
    "password": "<SS_PASSWORD>"
  }],
  "route": { "final": "same-node" }
}
```

3. 停掉 Loon TUN → `sudo sing-box run -c /tmp/egress-singbox.json` → 原样跑探针 × 3。
4. 退出后立刻恢复 Loon TUN。

### C. 对照组：同客户端、换节点（最便宜的判别器）

不需要装任何软件，只要在 **Loon** 里把 `🚀 Proxy` 依次切到 `JP_BW` / `US_RN` / `CN_SS_01` / `CN_SS_02`，
每个节点跑 3 次同样的探针。**如果某个节点不 30 s 被切，说明问题在「节点/线路」而不是客户端实现。**

## 判据与决策

| 观察 | 判定 | 下一步 |
| --- | --- | --- |
| 换客户端后仍 3/3 在 ≈30 s 被切 | 与客户端实现无关，问题在节点/线路上游 | 走 C 组换节点；或换网络出口；否则只能靠生成级续接 + 等宿主 h2 |
| 换客户端后 3/3 存活 ≥300 s | **Loon 实现是根因** | 立即回正式 v0.2.5、把 `maxStreamContinues` 设 0，跑原生单连接 40/60/120/300 s 验收 |
| 只有部分节点可存活 | 节点侧策略 | 记录可用节点特征，给出「推荐节点/出口」而不是改代码 |
| 探针本身报错/连不上 | 实验无效 | 修通再算，不做结论 |

### 换客户端成功后的正式验收（禁用生成级续接）

```bash
# 1) 恢复并确认正式插件 v0.2.5、续接预算 0
GET  /api/plugins/provider-settings            # 记下 revision
PATCH /api/plugins/provider-settings {"provider":"halo-cursor","revision":<rev>,"values":{"maxStreamContinues":0}}
# 2) 用真实网关请求跑 40 / 60 / 120 / 300 s 四档（每档 ≥ 3 次），只看 endReason
#    end_frame = 原生单连接跑完；transport_cut = 仍被切（则该出口不算修好）
# 3) 验收完成后把 maxStreamContinues 恢复 2
```

**纪律**：只有「禁用续接后 end_frame 且时长达到目标」才算解决；不得靠加续接次数、改测试预期或延长客户端超时来凑。

## 已完成：出口修复后的复测（2026-12-07 14:06 起）

用户侧网络出口问题解决后（代理客户端仍是 Surge 6.12.0、默认路由仍是 utun8、系统代理仍是 127.0.0.1:6152，**配置未变**），
用同一批探针重跑，结论反转：

| 组 | 场景 | 修复前（Surge） | 修复后 |
| --- | --- | --- | --- |
| A | h1 SSE 零上行 300 s ×3 | EOF 30.26 / 30.01 / 30.01 s | **SURVIVED 300.12 / 300.11 / 300.01 s**（down 13.8 / 13.2 / 12.2 MB） |
| B | api2.cursor.sh h2 无 PING（acks-only）300 s ×3 | EOF 30.22 s ×3 | **SURVIVED 300.50 / 300.52 / 300.52 s**（pings=0） |
| C | WS `WS_NO_PONG=1`（客户端一字节不发）300 s ×3 | EOF 29.60 / 29.62 / 29.65 s | EOF 31.99 / 32.01 / 32.02 s |
| C2 | WS 正常回 pong 300 s ×3 | — | **SURVIVED 300.09 / 300.04 / 300.10 s**（server_pings=0） |

**C 组的 32 s EOF 不是出口策略**：C2 组证明该回声服务器本身不发 ping，32 s 是它自己的空闲策略；
客户端回不回 pong 在这一组里不构成变量，故 C 组不能作为出口判据。A/B 两组才是出口判据。

大文件完整性（`probes/probe_download.py`，同 URL 用 262144 与 8192 两种分块各下一次，字节数与 SHA-256 双重比对）：

| 档 | 结果 | 字节数 | SHA-256 |
| --- | --- | --- | --- |
| 10 MiB | MATCH | 10 485 760 | `dd2881660e1039ab…` |
| 50 MiB | MATCH | 52 428 800 | `fc733e3aa0f1fa75…` |
| 100 MiB | MATCH | 104 857 600 | `20492a4d0d84f8be…` |

100 MiB 首跑时 `speed.cloudflare.com` 返回 **HTTP 403 + 1 字节错误体**；脚本原判据「两次哈希一致即 MATCH」会把两个等长截断误报为完整，
已修为 `ok = same and ok_a and ok_b`，任一截断输出 `SHORT/ERROR-BODY`。换 `https://proof.ovh.net/files/100Mb.dat` 后通过。

**正式插件原生验收**（v0.2.5，`maxStreamContinues=0`，`bash scripts/native-acceptance.sh`，每档 3 次）：

| 目标 | 结果 | 单连接 attemptMs |
| --- | --- | --- |
| 40 s | 3/3 PASS | 64 195 / 68 821 / 75 758 ms |
| 60 s | 3/3 PASS | 76 642 / 89 537 / 80 111 ms |
| 120 s | 3/3 PASS | 148 364 / 172 337 / 145 607 ms |
| 300 s | 3/3 PASS | 308 367 / 443 808 / 388 097 ms |
| 4500 字任务 | 3/3 PASS | 123 098 / 102 027 / 98 226 ms |

全部 `pluginAttempts=1`、`continues=0`、`hostAttempts=1`、`endReason='end_frame'`、`partial=False`。
**C-11 在当前网络下关闭为「已消失」**，历史取证全部保留在本目录。

原始日志：`results/network-baseline-20261207-140609.log`、`results/network-supplement-20261207-144024.log`、
`results/native-acceptance-20261207-132313.log`、`results/native-acceptance-20261207-1618.log`（0.2.6 重跑）。

