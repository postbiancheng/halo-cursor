# RunPoll 替代路径：协议事实与实机验证结果

目标：在**只能改插件、不能改宿主**的约束下，评估用 `RunPoll` 短轮询替代 `RunSSE` 长连接，绕开出口链路的「上行静默约 30 s 回收」。

结论先写：**RunPoll 服务端真实存在、可调用，但它是控制/保活通道，不是数据通道。**
- 它能返回心跳（`UPDATE_HEARTBEAT`，字段 13）与 KV 请求，**从不返回模型正文或推理内容**（20 次连续 poll、多个配置下 `textBytes` 恒为 0）。
- 更严重：**用同一个 `request_id` 调用 RunPoll 会让该 id 上的 RunSSE 正文彻底消失**（同 id 3/3 次正文 0 字节；换成独立 request_id 3/3 次正文 688–734 字节并正常 `turnEnded`）。
- 因此 **RunPoll 不能替代 RunSSE，也不能用于断流后的正文续读**。这条路线按任务书要求**立即停止**。

---

## 一、协议事实（来自 `cursor-agent` 客户端产物）

取证对象：`~/.local/share/cursor-agent/versions/2026.11.22-e9042b2/index.js`（8.6 MB，官方 CLI 打包产物，纯静态读取）。

### 1.1 RunPoll 的真实归属

```
{typeName:"agent.v1.AgentService",methods:{
  run:{name:"Run",I:y.KS,O:y.Oy,kind:u.I.BiDiStreaming},
  runSSE:{name:"RunSSE",I:c.$r,O:y.Oy,kind:u.I.ServerStreaming},
  runPoll:{name:"RunPoll",I:c.hD,O:c.xy,kind:u.I.ServerStreaming},
  nameAgent:{...}, updateConversationMetadata:{...}, ...}}
```

- RunPoll 与 RunSSE **同属 `agent.v1.AgentService`**，都是 ServerStreaming；Run 是 BiDiStreaming。
- RunPoll 的 URL 与现有 RunSSE 同源：`POST https://api2.cursor.sh/agent.v1.AgentService/RunPoll`，宿主 `origins` 白名单**不需要新增域名**。
- `aiserver.v1.BidiService` 只有一个方法 `bidiAppend`（Unary）；`BidiPollRequest/Response` 被 RunPoll 复用，不是死代码。

### 1.2 输入输出类型

```
BidiRequestId|1 request_id 9                        # string
BidiAppendRequest|1 data 9|2 request_id #0|3 append_seqno 3|4 data_binary 12
BidiPollRequest|1 request_id #0|2 start_request 8?  # BidiRequestId + bool
BidiPollResponse|1 seqno 3|2 data 9|3 eof 8?        # uint64 + string + bool
```

`BidiPollResponse.data` 是 **hex 字符串**，解码后与 RunSSE 帧体是同一套 protobuf 消息。

### 1.3 官方客户端从未调用它

`grep -c 'runPoll' index.js` = 1，只有服务描述符那一处声明，**零调用点**。

---

## 二、实机验证方法

### 2.1 实验构建

按任务书要求在隔离环境进行，正式插件源码零改动：

| 项 | 值 |
| --- | --- |
| worktree | `/private/tmp/halo-runpoll` |
| 分支 | `experiment/runpoll`（基于 tag `v0.2.5`） |
| 版本号 | `0.2.6`（与正式的 0.2.5 并存于宿主，可随时切回） |
| 探针模块 | `src/runpoll_probe.rs`（实验专用，不进 main） |
| 触发方式 | 最后一条 user 消息是 JSON 且 `probe:true` |
| 认证 | 复用宿主已授权账号（`auth::credentials(false)`），**不提取、不导出、不打印、不持久化任何凭据** |
| 凭据脱敏 | trace 输出中 `authorization` 恒替换为 `Bearer <redacted>` |

### 2.2 探针参数

`probe`(必须)、`append`、`prompt`、`polls`(0–64)、`pollMs`、`gapMs`、`startRequest`、`initialDelayMs`(0–600000)、`pollBeforeAppend`、`openSse`、`sseFirst`、`sseMs`、`requestId`、`pollRequestId`、`model`、`probeTrace`。

### 2.3 必须先修正的探针缺陷（否则结论不可信）

早期探针全部显示「只有心跳与 KV、无正文」，**其中一部分是探针自身缺陷造成的假象**。逐项修正后才得到可对照的结果：

| # | 缺陷 | 后果 | 修正 |
| --- | --- | --- | --- |
| 1 | 漏发 `x-request-id` 头 | 服务端无法把流与 request_id 关联 | 与正式路径一致，append 前设置该头 |
| 2 | append `seq` 从 0 开始 | KV 回复与首个 append 同 seq，服务端当作重放 | 改为从 `1` 开始（与 `src/stream.rs:240` 一致） |
| 3 | 未统计 KV 命中率 | 无法排除「服务端等 blob」 | 自写 `serve_kv` 统计 `kv_found`/`kv_missing` |
| 4 | 开流顺序未隔离 | 无法区分「先 SSE 后 append」与反序 | 增加 `sseFirst` 开关 |
| 5 | `BidiPollResponse.data` 未 hex 解码 | 只看到 hex 噪声 | `hex::decode` 后按 protobuf 解析 |

修正后纯 SSE 对照组恢复正常：**4.2–5.9 s 拿到 519–705 字节正文并 `turnEnded=true`**。

### 2.4 首帧字节级一致性验证

探针与正式路径的首帧都是 **261 字节**，逐字节 diff 只有 8 段差异，全部落在 request_id UUID 与 state blob 哈希字段，**帧结构完全一致**。因此后续差异不来自请求编码。

---

## 三、实测结果

所有请求经 `http://127.0.0.1:3065/v1/chat/completions` 发往宿主，模型 `claude-sonnet-4-6`。

### 3.1 RunPoll 服务端确实实现且可调用

```
{"probe":true,"append":false,"polls":1,"pollMs":15000,"startRequest":true}
```

→ `httpStatus=200`，`openMs=1066`，`reads=2`，`frames=1`，`seqFirst=seqLast=0`，`dataBytes=8`，`endFrame="{}"`，`eof=false`，无错误。

**结论：无生成任务时 RunPoll 立即返回一帧空数据 + Connect 结束帧。协议链路通。**

### 3.2 有生成任务时 startRequest=false → 长轮询，不返回响应头

Append 成功后立刻 poll（`startRequest=false`）：

```
poll-0: httpStatus=0, reads=0, frames=0, openMs=30001
  open: error sending request ... → connection error →
  peer closed connection without sending TLS close_notify
```

→ **有生成任务时 RunPoll 不返回响应头**（长轮询语义），连接被出口链路在约 30 s 切断。

### 3.3 30 s 切点锚定在上行字节，不是连接年龄

Append 后延迟 D 秒再 poll（`pollMs=40000`）：

| D (s) | poll tOpen | poll tClose | 结果 |
| --- | --- | --- | --- |
| 0 | 257 ms | 30318 ms | openMs=30061，被切 |
| 10 | 11127 ms | 31044 ms | openMs=19917，被切 |
| 20 | 20262 ms | 51032 ms | openMs=30770，被切 |
| 25 | 26002 ms | 32154 ms | openMs=6152，被切 |

→ **切点始终落在 Append 后约 30.0–31.0 s**，与该 poll 自己存活多久无关。重复运行同样复现（11111→31064、20273→51037、26050→48285）。

### 3.4 startRequest=true → 立即 200，但只有心跳与 KV

```
{"probe":true,"append":true,"polls":3,"pollMs":10000,"gapMs":300,"startRequest":true}
```

```
poll-0: st=200 openMs=278 fr=2 seq=0..1 text=0 hb=1 kv=1/1
poll-1: st=200 openMs=248 fr=1 seq=2    text=0 hb=0 kv=1/1
poll-2: st=200 openMs=396 fr=2 seq=0..3 text=0 hb=1 kv=1/1
```

- 每条 poll 的 `seqno` **从 0 重新开始**，不是跨 poll 递增 → **`seqno` 是单条连接内的帧序号，不是服务端消费游标**。
- 正文 `textBytes` 恒为 0。

### 3.5 20 次连续 poll 仍无正文

```
{"probe":true,"append":true,"polls":20,"pollMs":3000,"gapMs":150,"startRequest":true}
```

→ 20 条 poll 全部 `st=200`、`fr=1`（心跳）、`text=0`、`eof=false`，`totalMs=10690`。
单帧内容确认：`dataBytes=196`，`textBytes=0`，`reasoningBytes=0`，`kvKeys=[538aa160…8525a]`。

### 3.6 决定性对照：同 id 的 Poll 会夺走 RunSSE 的正文

| 组 | 配置 | RunSSE 正文 | turnEnded | 结果 |
| --- | --- | --- | --- | --- |
| same_1 | poll 用同一 request_id | 0 B | false | 被切 30810 ms |
| same_2 | 同上 | 0 B | false | 被切 30027 ms |
| same_3 | 同上 | 0 B | false | 被切 30025 ms |
| diff_1 | poll 用独立 request_id | 734 B | true | 正常 7786 ms |
| diff_2 | 同上 | 711 B | true | 正常 7023 ms |
| diff_3 | 同上 | 688 B | true | 正常 7055 ms |

→ **同 id 3/3 正文消失，独立 id 3/3 正文正常。这是 RunPoll 不能用于本路径的决定性证据。**

### 3.7 Poll 先于 Append 也会破坏后续 SSE

```
{"probe":true,"pollBeforeAppend":true,"startRequest":true,"append":true,"openSse":true,"sseFirst":true}
```

→ poll-pre `st=200`（心跳 1 帧），append ok，SSE `fr=5 text=0 turnEnded=false`。

**即使 Poll 发生在 Append 之前，只要用了同一 request_id，后续 SSE 也拿不到正文。**

### 3.8 生成结束后用 RunPoll 续读：失败

先跑一次 6 s 的 SSE（`requestId=aaaa…eeee`，正常拿到 705 字节正文并 turnEnded），2 s 后用同一 id 发起 `startRequest=false` 的 4 次 poll：

```
poll-0: st=0 openMs=27860 fr=0 text=0
poll-1: st=0 openMs=30779 fr=0 text=0
poll-2: st=0 openMs=30751 fr=0 text=0
poll-3: st=0 openMs=5899  fr=0 text=0
```

→ **全部无响应头、被切。RunPoll 无法在断流后读回已生成内容。**

### 3.9 对照组：不跑 Poll 时 SSE 完全正常

| 组 | 配置 | 正文 | turnEnded | 耗时 |
| --- | --- | --- | --- | --- |
| w1 | append → SSE（sseFirst=false），polls=0 | 551 B | true | 5977 ms |
| w3 | SSE → append（sseFirst=true），polls=0 | 585 B | true | 6226 ms |
| rp_repro | 同上，重复 | 519 B | true | 5478 ms |
| w2 | 同上但加 1 次同 id poll | 0 B | false | 31045 ms |

→ **唯一变量是「是否用同一 id 跑了 Poll」，结论唯一。**

---

## 四、按任务书十二问逐条回答

| # | 要求 | 实测结论 | 证据 |
| --- | --- | --- | --- |
| 1 | 隔离分支、不改正式插件 | 已完成：`experiment/runpoll` worktree，main 零改动 | 见 2.1 |
| 2 | 复用 auth/client/proto/request/tools | 已复用，未重写协议编码 | `src/runpoll_probe.rs` |
| 3 | 用现有认证、不导出凭据 | 复用宿主账号，输出全程脱敏 | 见 2.1 |
| 4 | 正常安装机制、隔离版本与设置 | 以 0.2.6 安装，与 0.2.5 并存 | 见 2.1 |
| 5 | RunPoll 是否真实可调用 | **是**。HTTP 200 + Connect 结束帧 | 见 3.1 |
| 6 | start_request 语义与调用顺序 | `true`=立即建/附着并返回控制帧；`false`=长轮询等数据。两种顺序都不给正文 | 见 3.2/3.4/3.7 |
| 7 | 同一 request_id 跨多次 Poll 续读 | **不能**。seqno 每条连接重置为 0，正文恒 0 | 见 3.4/3.5 |
| 8 | 主动结束 Poll 后服务端任务是否继续 | **无法确认**。Poll 从未读到正文，任务状态不可观测 | 见 3.5 |
| 9 | seqno 连续性、丢帧/重复帧/隐式游标 | seqno 是**单连接内**帧序号，每条 poll 从 0 重开；无隐式服务端游标可回填 | 见 3.4 |
| 10 | 重连是否重新生成/额外计费 | **未验证**（无法读到正文，无从比对计费）。但同 id Poll 会破坏流，风险已足够判停 | 见 3.6 |
| 11 | 多轮工具调用、结果回传、取消、并发 | **未验证**。Poll 通道不承载正文，工具链路无法在其上成立 | 见 3.5 |
| 12 | 40/60/120/300 s 逻辑任务持续能力 | **未测**，按任务书「基础语义不成立即停止」终止 | 见下 |

### 三个持续时间概念的区分（任务书强制要求）

| 概念 | 本实验观测 |
| --- | --- |
| 原生单连接持续时间 | 同 id Poll 场景下 RunSSE 连接在约 30 s 被出口链路切断；未获得任何 >30 s 的成功单连接 |
| 同一个服务端生成任务持续时间 | **不可观测**。Poll 不返回正文，无法判断任务是否仍在推进 |
| 客户端完整响应持续时间 | 对照组（不跑 Poll）4.2–6.2 s 完成；跑同 id Poll 则 30 s 中断且无正文 |

**本实验没有、也不能声称「通过多条短连接完成了 300 秒任务」。** 恰恰相反，实测证明 RunPoll 无法承载正文。

---

## 五、停止该路线的依据（任务书触发条件）

任务书规定：若「服务端不支持 RunPoll」「关闭 Poll 会终止生成任务」「存在不可接受的重复计费及数据丢失风险」任一成立，立即停止。实测命中其中两条：

1. **服务端不支持作为数据通道**：20 次 poll、多种配置下正文恒 0 字节，只有心跳与 KV。
2. **关闭/使用 Poll 会破坏生成流**：同 request_id 的任意一次 Poll（无论先于还是后于 Append）都会让 RunSSE 正文消失（6/6 复现）。

因此 RunPoll 路线终止，不再投入。

---

## 六、对 C-11 的影响

- RunPoll **不是** C-11 的解法：它既读不到正文，又会破坏原有流。
- C-11 的根因（出口链路对「上行静默约 30 s」的回收）不因 RunPoll 而改变：Poll 连接同样在约 30 s 被切（见 3.2/3.3）。
- **HTTP/2 宿主能力需求保留**：真正的治本方向仍是让宿主提供 h2（或请求体流式写），使插件能在单连接上维持有效上行。这属于第三方能力，等宿主维护者支持。

---

## 七、环境恢复记录

实验结束后已恢复：

- 插件版本回到 **v0.2.5**（`GET /api/plugins` → `version 0.2.5, enabled true, ready true`）。
- `maxStreamContinues` = **2**（`effective` 与 kv 表一致）。
- 正式路径冒烟：14 个 delta / 61 字正文正常返回。
- 实验构建保留在 `/private/tmp/halo-runpoll`，**不进 main、不进安装包**。

---

## 八、边界声明

- 本文件不改变插件现有行为；`v0.2.5` 仍是稳定基线。
- RunPoll 的不可用与 C-11 根因是两件事。
- 所有「未知」项按未知记录，没有用推断冒充实测；未能验证的第 8、10、11 项已明确标注原因。
