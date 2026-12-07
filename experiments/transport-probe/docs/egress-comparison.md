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
