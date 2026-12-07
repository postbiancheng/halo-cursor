# transport-probe — 传输层独立调查

这个目录**不参与插件构建，也不会进入安装包**（`pack.json` 只引用 `halo-cursor.wasm`；`*.wasm` 与 `/dist/` 已被 `.gitignore` 忽略）。它存在的唯一目的，是用可复现的实验回答一个问题：

> 为什么插件与 Cursor 上游的单条连接大约 30 秒就被切断，根因在哪一层？

## 结论摘要

1. **根因在本机网络出口**：客户端→服务端的应用层字节一旦静默约 30 秒，连接就被本地隧道回收；下行流量再多也不重置计时。与 Cursor 协议无关——同一网络下打 `chatgpt.com` 的 HTTP 流同样在 30.0 s 被切，而同一宿主上的 WebSocket 能跑 84 s。
2. **不是宿主的超时**：宿主 4 个超时（connect/headers/streamIdle/body）实测都是 300 s；宿主二进制里唯一的 30 s 常量是代理分支的 socket timeout。
3. **HTTP/2 传输层可以活到 300 s**：只要上行持续有字节（h2 的 `WINDOW_UPDATE` 或 `PING`），h2 连接在 `api2.cursor.sh` 上实测 300.35 s / 200 OK。
4. **但当前宿主没有 HTTP/2**：reqwest 未编译 `http2` feature，插件也没有任何 ABI 能要求 h2 或发 PING。所以要治本，需要宿主侧改动（见 §h2 文档的最小需求）。
5. **WebSocket Bridge 技术可行但不值得做**：WS 文本+二进制全双工实测通过、每 15 s 发一帧可保持 306.43 s；但 `origins` 是安装期静态声明（用户自建域名无法运行时加入）、宿主只信任公网 CA（回环需真域名证书）、且令牌必须交给 bridge。详见 [docs/ws-bridge-feasibility.md](docs/ws-bridge-feasibility.md)。
6. **换代理客户端（Loon → Surge）不解决 C-11**：Surge 下 h1 SSE 零上行 30.26/30.01/30.01 s、经 HTTP 代理与 SOCKS5 均 30.01 s、WS 真静默 29.60/29.62/29.65 s、h2 acks-only 30.22 s ×3，与 Loon 同量级；只有 h2 带 10 s PING 才存活 300 s。判据是「该连接上是否有客户端→服务端上行应用层字节」，与客户端实现和接入模式无关。
7. **RunPoll 实机验证后判定不可用**：它是**控制/保活通道，不是数据通道**——只返回心跳与 KV，正文恒 0 字节；用同一 `request_id` 调用还会**夺走 RunSSE 的正文**（6/6）。路线已终止，详见 [docs/runpoll-poc.md](docs/runpoll-poc.md)。

8. **网络出口修复后 C-11 已不复现（2026-12-07）**：h1 SSE 零上行 300.12/300.11/300.01 s 存活、`api2.cursor.sh` h2 无 PING 300.50/300.52/300.52 s 存活、正式插件 v0.2.5 零改动下原生单连接 40/60/120/300 s 四档各 3 次全部 `end_frame` 完成、4500 字长任务 3/3 一次生成内完成。上面的 1–7 条因此应读作**故障网络时期的历史取证**，它解释了那段时间的全部现象，但不再是当前网络的常态。

详见：[transport-architecture.md](docs/transport-architecture.md)（根因与对照矩阵）。

## 目录

| 文件 | 内容 |
| --- | --- |
| [docs/transport-architecture.md](docs/transport-architecture.md) | C-11 根因分析：阈值实验、11 组传输对照矩阵、候选架构判定（**从这里开始读**） |
| [docs/protocol-research.md](docs/protocol-research.md) | Cursor 协议逆向：Connect/gRPC 形状、BidiAppend 语义、是否存在 WebSocket 对话端点（结论：没有） |
| [docs/h2-keepalive-feasibility.md](docs/h2-keepalive-feasibility.md) | 「RunSSE + HTTP/2 PING」可行性：宿主是否走 h2、有无 keepalive 开关、最小宿主功能需求 |
| [docs/runpoll-poc.md](docs/runpoll-poc.md) | RunPoll 替代路径：协议事实 + **实机验证结论（控制通道，不可替代 RunSSE）** |
| [docs/loon-egress.md](docs/loon-egress.md) | Loon 隧道扩展的静态反汇编 + 运行期取样：30 s 常量归属、谁在关连接、能否配置 |
| [docs/ws-bridge-feasibility.md](docs/ws-bridge-feasibility.md) | WebSocket Bridge 可行性：origin 白名单、回环证书、二进制帧、心跳/取消/背压、凭据面、部署成本（结论：**技术可行、架构不值得**） |
| [docs/egress-comparison.md](docs/egress-comparison.md) | 网络出口对照：Loon 基线 + **Surge 实测矩阵（换客户端不解决 C-11）** + Clash/Mihomo/sing-box 人工步骤与判据 |
| [probes/probe_h1_silent.py](probes/probe_h1_silent.py) | HTTP/1.1 静默探针（记录被切时间、下行字节、EOF/RST） |
| [probes/probe_h2_silent.py](probes/probe_h2_silent.py) | HTTP/2 静默探针（可开关 PING，记录 `since_req`/conn_age/窗口更新） |
| [probes/probe_ws_silent.py](probes/probe_ws_silent.py) | WebSocket 静默探针（可关掉自动 pong，验证服务端 ping 与回收的关系） |
| [probes/runpoll_codec.py](probes/runpoll_codec.py) | RunPoll 离线编解码（Connect 帧 + `BidiPollRequest/Response`），带自检，**不联网** |
| [probes/runpoll_scan.py](probes/runpoll_scan.py) | 官方 CLI bundle 只读扫描：`AgentService`/`BidiService` 方法表与 Bidi 消息描述符 |
| [results/transport-matrix-20261204-115935.log](results/transport-matrix-20261204-115935.log) | 11 组 × 3 次的原始对照记录 |
| [results/ws-bridge-20261207.log](results/ws-bridge-20261207.log) | WebSocket Bridge 六组探针原始输出（含安装期 origin 校验、回环证书、300 s 保持） |
| [results/egress-baseline-20261207.log](results/egress-baseline-20261207.log) | Loon 出口基线 3 次（30.01 s 复现） |
| [results/surge-matrix-20261207-094754.log](results/surge-matrix-20261207-094754.log) | Surge 主矩阵：h1 SSE / WS / h2 acks-only / h2 PING 各 3 次 |
| [results/surge-supplement-20261207-105311.log](results/surge-supplement-20261207-105311.log) | Surge 补充矩阵：WS 真静默 / HTTP 代理 6152 / SOCKS5 6153 各 3 次 |
| [probes/probe_h1_proxy.py](probes/probe_h1_proxy.py) | h1 静默探针的代理变体：支持 `--proxy http://…` 与 `socks5://…`（CONNECT / SOCKS5 握手自实现） |
| [run-matrix.sh](run-matrix.sh) | 重跑对照矩阵的驱动脚本（Loon 时期） |
| [run-surge-matrix.sh](run-surge-matrix.sh) | Surge 主矩阵驱动脚本（A/E/G1/G2） |
| [run-surge-supplement.sh](run-surge-supplement.sh) | Surge 补充矩阵驱动脚本（E′/H/I） |
| [probes/probe_download.py](probes/probe_download.py) | 大文件下载完整性探针：同一 URL 用两种分块各下一次，比对字节数与 SHA-256（两种分块都完整才算 MATCH） |
| [run-network-baseline.sh](run-network-baseline.sh) | **网络恢复后**基线：h1 SSE 零上行 300 s ×3、h2 无 PING 300 s ×3、WS 真静默 ×3、10 MiB 下载 ×3 |
| [run-network-supplement.sh](run-network-supplement.sh) | **网络恢复后**补充：WS 正常回 pong 300 s ×3、50/100 MiB 下载各 2 次 |
| [results/network-baseline-20261207-140609.log](results/network-baseline-20261207-140609.log) | 恢复后基线原始输出（A/B/C/D 组） |
| [results/network-supplement-20261207-144024.log](results/network-supplement-20261207-144024.log) | 恢复后补充原始输出（C2/D2 组，含 50 MiB 与 100 MiB 的 SHA-256） |
| [results/native-acceptance-20261207-132313.log](results/native-acceptance-20261207-132313.log) | 正式插件原生单连接长流验收 12/12 PASS（40/60/120/300 s ×3 + 4500 字 ×3） |

## 复现

```bash
cd experiments/transport-probe
python3 probes/runpoll_codec.py --selftest      # 纯离线，随时可跑
python3 probes/runpoll_scan.py                  # 读本机 cursor-agent bundle（只读）
./run-matrix.sh                                 # 需要网络，约 20 分钟，会写 results/
```

## 敏感信息

- 不含任何 API key、Cookie、账号标识、订阅链接或代理密码。
- 代理节点域名与 IP 已脱敏为 `<node-host>` / `<node-ip>`。
- 脚本里的路径用 `os.path.expanduser` / 相对路径，不写死用户名。

## 边界

- 这些探针是**实验代码**，不是插件代码，也不代表插件行为；插件源码在本轮调查中一行未改。
- 未做过的实验一律写「未验证」，包括：宿主开启 h2 后的 RunSSE 长流、官方 Cursor 客户端对照（需人工登录）。不把推断写成实测。
- RunPoll 已在隔离的 `experiment/runpoll` worktree（实验版本号 0.2.6，与正式发版 0.2.6 无关）里完成实机验证，复用宿主已授权账号，全程不打印不落盘任何凭据；实验结束后宿主已恢复 v0.2.5 与 `maxStreamContinues=2`。