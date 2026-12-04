# Loon 出口链路「上行静默 30 秒被回收」取证报告

取证对象：Loon for Mac 的隧道扩展（system extension）与其依赖框架 LoonDepend。（本文件已做脱敏：代理节点域名/IP 以 `<node-host>` / `<node-ip>` 代替，不含任何订阅链接或密码。）
取证方式：静态反汇编 + 运行期取样。**未修改任何源码，未提交 git，未在 GUI 中点击，未接触 /Applications/Agent2API.app。**

环境事实（用户提供，本次复测一致）：

- Loon 主进程 pid 896，helper 528，隧道扩展 pid 1142。
- utun8：mtu 4000，本端 198.19.0.1，DNS 198.19.0.3；伪造网段为 198.0.0.0/15（实测连接形如 `198.19.0.1:61551 -> 198.0.1.240:443`）。
- 建连 5 ms、TLS 0.81–0.90 s → TCP/TLS 由 Loon 在本地终结，不是端到端直通。

扩展二进制路径：
`/Library/SystemExtensions/0742C327-A973-4568-948A-B669CCE3B18B/com.loon.Loon.LoonTunnelExtension.systemextension/Contents/MacOS/com.loon.Loon.LoonTunnelExtension`
（universal x86_64+arm64，7.7 MB，符号表已剥离，仅 1064 个全局符号）

依赖框架：
`.../Contents/Frameworks/LoonDepend.framework/Versions/A/LoonDepend`（26 MB，arm64，符号未剥离）

---

## 一、实测观察（运行期，本轮新增）

1. **普通 HTTP/1.1 请求正常完成后，本地连接在 5.1 秒空转后被 Loon 关闭。**
   探针：向 `example.com:80` 发 `GET / HTTP/1.1`（`Connection: keep-alive`），收到 909 B 完整响应后停止收发。
   时间线：`[0.7s] recv 909B` → `[5.8s] EOF after 5.1s idle`。
   EOF 而非 RST，说明是 Loon 侧主动 FIN。

2. **WebSocket 长连接在完全静默（零上行、零下行）下存活超过 55 秒，本轮未复现 30 秒回收。**
   探针：`probes/probe_ws_silent.py --url wss://ws.postman-echo.com/raw --budget 55`
   结果：`SURVIVED 55.26s down=4B client_pings=0 server_pings=0`。
   这与用户此前测到的「上行静默约 30 秒 EOF」不一致 → 说明 30 秒行为**不是恒定**的，与节点/协议/请求形态之一相关。

3. **系统日志里没有隧道扩展的 verbose 记录。**
   `log show --last 20m --predicate 'process CONTAINS "Loon"'` 只有主进程 896 每 30 秒一次的 CFNetwork `Task resuming, timeouts(60.0, 604800.0)` 与 `tcp_output [R.] state=CLOSED`（12:34:37 / 12:35:07 / 12:35:37 / 12:36:07）——这是主进程自身的连接（心跳/订阅），不是隧道数据面。扩展 pid 1142 没有任何 timeout 日志，说明 verbose 日志级别未开启。**因此「谁在哪一毫秒关闭了哪条连接」目前无法从日志侧直接读出。**

---

## 二、静态推断（反汇编证据）

方法表解析要点：ObjC 相对方法列表的 imp 偏移需要 **+8 校正**（真实 IMP = 表项地址 + ioff + 8），已用 `-[LNTunHTTPClient init] = 0x10014b634` 与 otool 自身解析值交叉验证；不校正会落到函数中间。

### 2.1 LNTunHTTPClient（TUN 侧本地 HTTP 客户端）——超时是 15/3 或 15/5 秒，不是 30

`-[LNTunHTTPClient init]` @ `0x10014b634` 全文只有三条指令：

```
0x10014b634  fmov d0, #15.0
0x10014b638  fmov d1, #3.0
0x10014b63c  b    objc_msgSend$initWithConnectTimeout:keepAliveTimeout:   ; 桩 0x10020cda0
```

即 init = (connectTimeout 15.0, keepAliveTimeout 3.0)。

另两处 `initWithConnectTimeout:keepAliveTimeout:` 调用：
- `0x100147f58` / `0x100147f5c` → (15.0, 3.0)
- `0x100173c40` / `0x100173c44` → (15.0, 5.0)

TUN 侧 `startKeepaliveTimeout:`（桩 `0x100224a00`）的唯一调用点在 `0x10014f1d4`（请求完成 finshedRequest 路径），前置 `0x10014f1cc  ldr d0, [x19, #0x48]` 读实例变量 → 传的就是 3.0 或 5.0。

**结论：TUN 本地 HTTP 客户端的 keepalive 是 3 秒或 5 秒，与实测第 1 条的 5.1 秒吻合；它不是 30 秒的来源。**

### 2.2 LoonDepend 的 LNHTTPClient —— 一次性 5 秒定时器 + 本地 closeConnection

`-[LNHTTPClient startKeepaliveTimeout]` @ `0x14932c`：

```
0x1493cc  mov  x1, #0xf200
0x1493d0  movk x1, #0x2a05, lsl #16
0x1493d4  movk x1, #0x1,    lsl #32      ; x1 = 0x1_2A05_F200 = 5,000,000,000 ns = 5 秒
0x1493e8  mov  x2, #-1                   ; 一次性
```

block `___-[LNHTTPClient startKeepaliveTimeout]_block_invoke` 内：`isFinished` 为真时调 `closeConnection`（`0x149460  bl objc_msgSend$closeConnection`）→ **关闭动作发生在 Loon 本地，是主动 FIN**。

### 2.3 各层 keepalive 常量一览（指令级）

| 组件 | 方法 | 常量 |
|---|---|---|
| LNTunHTTPClient | init | connect 15.0 / keepalive 3.0 |
| LNTunHTTPClient | initWithConnectTimeout:keepAliveTimeout: | (15.0, 3.0) 与 (15.0, 5.0) |
| LNH2DirectRemoteSocket | startH1keepaliveTimeout:（调用点 0x1000c7340） | **10.0** |
| LNHTTPSProxySocket / LNHTTPProxySocket | startKeepaliveTimeout: | 5.0（调用点 0x10018d650 / 0x1001ad258） |
| LNHTTPClient (LoonDepend) | startKeepaliveTimeout: | 5 秒一次性定时器 |

### 2.4 全量常量扫描：30.0 与「30 秒计时器」在数据面路径上不存在

- 全二进制 `fmov dN, #30.0` 仅 8 处：`0x10008f9a8`、`0x10008f9b4`、`0x1000a7c0c`、`0x1000b2ad4`、`0x1000b724c`、`0x1000ce784`、`0x1000ceb84`、`0x1001313a4`。
- `ldr d` 从数据段引用 double 30.0：**零命中** → 30.0 只以 `fmov` 立即数或整数形式出现。
- `mov wN, #0x1e`（整数 30）共 93 处，逐一按邻近 ObjC 方法归属后，全部落在包解析/长度/MTU/IPv6 邻居相关代码（`UDPPacket`、`IPPacket`、`LNVMNETIPv6*`、`IPAddress advance:` 等），**没有一处是计时器创建**。

也就是说：**数据面上并不存在一个「硬编码 30 秒」的超时定时器**。

### 2.5 唯一与「30 秒 + 写方向」同时吻合的常量：LNGCDSocket 的 socket 层超时

`-[LNGCDSocket initWithGCDAsyncSocket:delegateQueue:]` @ `0x10008f860`，在初始化尾部对被包装的 socket（ivar +0x58）连续设置三个超时：

```
0x10008f994  mov  x8, #0xc00000000000
0x10008f998  movk x8, #0x4072, lsl #48    ; 0x4072C00000000000 = 300.0
0x10008f99c  fmov d0, x8
0x10008f9a0  mov  x0, x21
0x10008f9a4  bl   0x100220b80             ; objc_msgSend$setReadingTimeout:   ← 300 秒
0x10008f9a8  fmov d0, #30.0
0x10008f9ac  mov  x0, x21
0x10008f9b0  bl   0x100223b80             ; objc_msgSend$setWritingTimeout:   ← 30 秒
0x10008f9b4  fmov d0, #30.0
0x10008f9b8  mov  x0, x21
0x10008f9bc  bl   0x10021b840             ; objc_msgSend$setConnectingTimeout: ← 30 秒
```

选择器桩解析（selref → 字符串）：

- `0x100220b80` → selref `0x10032b150` → `"setReadingTimeout:"`
- `0x100223b80` → selref `0x10032bd50` → `"setWritingTimeout:"`
- `0x10021b840` → selref `0x100329c80` → `"setConnectingTimeout:"`

`LNGCDSocket` 自己还暴露同名属性与转发器（`setReadTimeout:` → `setReadingTimeout:`、`writingTimeout`、`setConnectingTimeout:` 等）。**这是整个二进制里唯一一处「30 秒」且带「写方向」语义的应用层超时常量**，与用户观察到的「上行无字节 30 秒即被回收、下行不重置」在方向上完全一致。

需要说明的边界：这是"读写空闲计时"型语义所作的**最可能推断**，本轮没有拿到该定时器到期回调的调用链，也没有 verbose 日志佐证，因此不能称为已证实。

### 2.6 其它已登记但与本症状无关的超时

- `-[LNGCDSocket startHalfCloseTimeout:]` @ `0x100090670`：超时值由调用方以 double 传入（`d8`），内部 `d8 × 1e9 → fcvtzs → dispatch_time(0, ns)` 建一次性定时器；入口处 `fcmp d8, #0.0` + `b.le` 表示传 0 或负数直接不启用。相关符号：`halfCloseTimeout`、`endHalfCloseTimeout`、`didHalfCloseTimeout:`（LNRemoteSocket `0x1000da180`、LNProxySocket `0x10017f950`）、日志字符串 `"Half-Close timeout."` / `"Half Close Timeout."`。它由「半关闭」触发，不是静默触发。
- `-[LNAnyTLSRemoteSocket startIdleTimer]` @ `0x1000b5590`、`idleTimerout` @ `0x1000b570c`、`setIdleTimeout:` 调用点 `0x1000ce790`（`max(now+10, 30)`）、`0x100119e48`、`0x100162220`。字符串 `"anytls session:%llu idle timeout, close session."`。**但当前配置里没有 AnyTLS 节点，这组代码不在生效路径上。**
- `idleTimeoutForCurrentState` / `currentIdleTimeout` 只存在于 `LNUDPTunnel`（`0x100133540` / `0x100131c6c`），只影响 UDP 隧道，不影响 TCP。

---

## 三、逐条回答六个问题

**Q1「30 秒是立即数吗？」**
不是"一个 30 秒的定时器立即数"。反汇编里不存在这样的定时器常量（`fmov #30.0` 8 处与 93 处整数 30 全部可归因到包处理或无关分支）。唯一与 30 秒 + 写方向吻合的是 `LNGCDSocket` 初始化时对底层 socket 设置的 `setWritingTimeout:30.0`（以及 `setConnectingTimeout:30.0`、`setReadingTimeout:300.0`）。所以准确表述是：**30 秒是 socket 封装层的默认参数，不是一个手写的超时循环。**

**Q2「计时器语义是什么？」**
分三层，别混：
- HTTP 层 keepalive：请求**已完成**后开始计时，3 或 5 秒无新请求 → `closeConnection`。实测 5.1 秒 EOF 就是这一层。
- socket 层 reading/writing/connecting 超时：300 / 30 / 30 秒，按读写方向计时，与 HTTP 语义无关。
- half-close 定时器：仅在检测到半关闭时才启动，传 0 则不启用。

**Q3「谁关闭连接？」**
Loon 自己。关闭调用是 Loon 内部的 `closeConnection` / `disconnectWithError:` / `forceDisconnectWithError:`，发出的是本地 FIN（实测得到 EOF 而不是 RST）。不是节点踢人、也不是 macOS 的 TCP 栈行为。

**Q4「能不能配置？」**
不能（除改二进制外）。已核对的配置面：
- `~/Library/Mobile Documents/iCloud~com~ruikq~decar/Documents/loon_config.conf`（169 行）：唯一超时相关项是 `test-timeout = 2`，没有 keepalive/idle/timeout 键。
- `~/Library/Preferences/com.loon.Loon.plist`（74 键）：只有 `session_timeout_seconds = 1800`，以及 `kRemoteProxyUpdateOptionKey`、`RemoteProxyTableVersion`、`kShowTcpHandshakeDelayKey` 等 UI 项。
- `~/Library/Group Containers/group.com.loon.mac`：空。
结论：15/3/5/10/30/300 这些值都是写死在代码里的，配置文件无法调整。

**Q5「是否和节点有关？」**
部分有关，但当前证据不足以定论。当前配置的 4 个节点全部是 Shadowsocks，且全部指向同一台机器 `<node-host>`（解析为 <node-ip>，国内 IP）：

```
JP_BW    = Shadowsocks,<node-host>,18002,aes-256-gcm,...
US_RN    = Shadowsocks,<node-host>,18001,aes-256-gcm,...
CN_SS_01 = Shadowsocks,<node-host>,18000,aes-256-gcm,...
CN_SS_02 = Shadowsocks,<node-host>,12340,aes-256-gcm,...
```

Shadowsocks 本身没有内建的"上行保活"语义，所以节点侧不太可能精确按 30 秒、且只按上行方向回收；但本轮 WS 探针存活 55 秒未触发，说明**触发条件与请求形态/协议有关，而不是每次都会发生**。要判定"是否与节点有关"，需要用同一探针在不同节点上各跑一次（见第四节）。

**Q6「是否只针对境外？」**
规则面上是这样的：`[Rule]` 里 `GEOIP,CN,DIRECT`、`FINAL,🚀 Proxy`，国内目标走 DIRECT、其余走代理组。但要注意：**DIRECT 流量同样经过隧道扩展**（TUN 收包后由 Loon 直接以本机身份出站），所以"境外才出现 30 秒"不能简单归因为"只有被代理的流量才进扩展"。更可能是：被代理的连接由 LNTunHTTPClient + LNRemoteSocket 这套带 keepalive/读写超时的栈处理，直连连接走的是另一条更简单的路径。这一条需要实测对照才能确认（第四节第 3 步）。

---

## 四、还需要你手动做的验证（我这边权限不足）

1. **打开 Loon 的 verbose 日志**（GUI 内操作，按约定我不点），然后复跑一次静默探针，执行：
   ```
   log show --last 5m --predicate 'process == "com.loon.Loon.LoonTunnelExtension"' --info --debug | grep -iE "timeout|keepalive|idle|close"
   ```
   若能看到 `"Half-Close timeout."`、`"Connection timeout."`、`"[%d] httpclient keepAliveTimeout"` 之一，即可直接定位到具体的关闭点（这些字符串都在二进制里，只是当前日志级别没输出）。
2. **区分 30 秒 vs 5 秒**：分别做「请求未完成的长流」与「请求已完成」两种探针，各记录 EOF 时间。若前者 30 秒、后者 5 秒，则 30 秒属于 socket 层 writingTimeout，5 秒属于 HTTP keepalive，Q2 的分层结论即成立。
3. **同探针、换节点**（JP_BW / US_RN / CN_SS_01 各一次）确认 Q5；**同探针、换国内 DIRECT 目标**（如 mirrors.tuna.tsinghua.edu.cn）确认 Q6。
4. 需要我继续深挖时，最有价值的一步是把 `LNGCDSocket` 的 `setWritingTimeout:`→定时器→到期回调这条链完整反汇编出来（当前只确认了赋值点，未确认到期后的动作）。

---

### 附：可复现的取证命令

```bash
EXT=/Library/SystemExtensions/0742C327-A973-4568-948A-B669CCE3B18B/com.loon.Loon.LoonTunnelExtension.systemextension
lipo -thin arm64 "$EXT/Contents/MacOS/com.loon.Loon.LoonTunnelExtension" -output /tmp/loon_arm64
objdump -d /tmp/loon_arm64 > /tmp/loon_dis.txt
dyld_info -arch arm64 -fixups "$EXT/Contents/MacOS/com.loon.Loon.LoonTunnelExtension" > /tmp/loon_fixups.txt
# 定位 30 秒常量所在函数
grep -n "fmov.*#30.00000000" /tmp/loon_dis.txt
```
