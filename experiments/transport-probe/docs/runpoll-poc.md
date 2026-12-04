# RunPoll 替代路径：协议层结论与 PoC 状态

目标：在**只能改插件、不能改宿主**的约束下，评估用 `RunPoll` 短轮询替代 `RunSSE` 长连接，绕开出口链路的「上行静默约 30 s 回收」。

结论先写：**RunPoll 在协议上确实存在、确实是 ServerStreaming、确实用同一个 `BidiRequestId` 与现有请求关联，因此「短轮询把长任务拆成多条短连接」在形状上成立。但本机没有可用的 Cursor 授权凭据，所有涉及真实上游的行为（是否重复生成、是否重复计费、是否支持多轮工具调用、能否 300 s）都未实测，本文件只给协议事实与待验证清单，不给结论性成功判断。**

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
- 因此 RunPoll 的 URL 与现有 RunSSE 同源：`POST https://api2.cursor.sh/agent.v1.AgentService/RunPoll`，宿主 `origins` 白名单**不需要新增域名**。
- 补充修正：`aiserver.v1.BidiService` 只有一个方法 `bidiAppend`（Unary）。之前流传的「BidiService 只有 bidiAppend」是对的，但 `BidiPollRequest/Response` 这两个消息**被 RunPoll 复用**，不是死代码。

### 1.2 输入输出类型

minified 导出表反解：`bidi_pb.js` 的导出映射为 `{$r:()=>o, Qd:()=>c, hD:()=>l, xy:()=>d, yq:()=>u}`，其中 RunSSE 的输入 `c.$r`、RunPoll 的输入 `c.hD`、输出 `c.xy` 都来自该模块。

消息定义（客户端里的 php-style 描述符）：

```
BidiRequestId|1 request_id 9                        # string
BidiAppendRequest|1 data 9|2 request_id #0|3 append_seqno 3|4 data_binary 12
BidiPollRequest|1 request_id #0|2 start_request 8?  # BidiRequestId + bool
BidiPollResponse|1 seqno 3|2 data 9|3 eof 8?        # uint64 + string + bool
```

对照现有插件代码（`v0.2.5`）：RunSSE 请求体就是一个 `BidiRequestId{1 request_id}`（`src/chat.rs` 的 `http::open_raw` 分支），请求正文由 `BidiAppend{data, request_id, append_seqno}` 追加。**RunPoll 的会话关联键就是同一个 `BidiRequestId`**，不需要新概念。

### 1.3 官方客户端从未调用它

`grep -c 'runPoll' index.js` = 1，即只有服务描述符那一处声明，**没有任何调用点**。所以「RunPoll 现在能不能用」完全取决于服务端是否实现，客户端侧没有可参考的用法。

## 二、按任务书九问逐条回答（协议层能答的部分）

| # | 问题 | 协议层结论 | 依据 |
| --- | --- | --- | --- |
| 1 | 如何与 BidiAppend 建立会话关联 | 同一个 `BidiRequestId.request_id` 字符串。Append 用它写，Poll 用它读 | `BidiAppendRequest.request_id` / `BidiPollRequest.request_id` 同类型 |
| 2 | 是否能持续读同一个生成任务 | 形状上可以：ServerStreaming，一次调用可持续读；`start_request` 疑似用于「尚未启动时启动」 | 服务描述符 + 字段语义 |
| 3 | 是否支持增量数据 | 是：每条 `BidiPollResponse.data` 是一段增量，`seqno` 递增 | `BidiPollResponse|1 seqno 3|2 data 9` |
| 4 | 没有显式读游标怎么管理消费状态 | **请求里没有游标字段**（只有 request_id + start_request）。响应里的 `seqno` 只能用于客户端去重/统计，无法回传给服务端要求「从 N 继续」 | 同上；字段集中无 cursor/offset |
| 5 | 是否存在服务端游标 | 未知。响应带 `seqno`，但请求无回填位置 → 若成立，只能是**服务端有状态、单消费者顺序读**。这会直接影响「断流后重连能否续读」 | 推断，未验证 |
| 6 | 是否会重复生成 / 重复计费 | **未知，是最大的风险点**。若服务端把每次 RunPoll 当新任务，就会重复生成并重复计费 | 无凭据，未实测 |
| 7 | 是否支持多轮工具调用 | 未知。工具调用由客户端读帧后另发 append 回填，理论上与读法无关；但服务端是否在 poll 模式下继续接受 append 未验证 | 推断 |
| 8 | 是否支持任务取消 | 未知。RunSSE 的取消 = 关连接；poll 模式关哪条连接才是「取消任务」没有文档 | 推断 |
| 9 | 能否用短轮询完成 >300 s 任务 | **形状上可以**（每条 poll 是独立短请求，每次上行都会重置出口静默计时），但前提是第 4–6 条成立 | 推断，未实测 |

## 三、为什么这条路径值得保留

- 它不需要宿主提供 h2、不需要请求体流式写、不需要 WebSocket——现有 SDK 的 `http.open_raw` + `Response::read()` 就够用（ServerStreaming 是「一个请求体、一条响应流」）。
- 它与出口链路的关系是「结构性的」：每条 poll 都是一次新的上行写入，天然不触发「上行静默回收」，因此不依赖任何本机代理配置。
- 失败面可控：poll 之间本来就是独立的 HTTP 请求，插件可以按自己的节奏重连，不需要「续接」语义去补一个被切断的连接。

## 四、PoC 状态

- **已完成**：`probes/runpoll_codec.py` —— 离线编解码探针，能生成 RunPoll 的 Connect 请求帧、解析 `BidiPollResponse` 流、并对帧边界/空片/eof/截断做自检。**不联网、不需要凭据**，用于在拿到授权后第一时间发出真实请求。
- **未完成（缺凭据）**：真实 RunPoll 调用。本机 `cursor-agent -p` 报 `Authentication required`，`CURSOR_API_KEY` 未设置，`~/.cursor` 无 auth 文件。按任务书要求，**没有伪造任何实测结果**，也没有尝试提取宿主加密凭据。

## 五、拿到授权凭据后的验证清单

按顺序做，每步只改一个变量，每组至少 3 次：

1. **基线**：RunSSE 单体连接，记录被切时间（预期 ≈30 s）。
2. **关联验证**：发起 RunSSE → 立刻用同一 `request_id` 调 RunPoll（`start_request` 两种取值各一组），观察是否返回同一回合的增量。
3. **去重与计费**：按 `seqno` 去重后统计正文长度；对比 `usage.query` 前后的额度变化，判断是否重复计费。
4. **长任务**：每 20 s 一次 poll，目标 300 s，记录总时长、切流次数、是否出现重复内容。
5. **工具调用**：多轮工具任务在 poll 模式下跑通一次（读工具调用帧 → append 工具结果 → 继续 poll）。
6. **取消**：中途停止 poll，确认服务端是否终止任务（观察后续 poll 是否还有新数据）。
7. **并发保护**：两个 poll 同时读同一 `request_id`，确认不会重复生成或错乱。

任一步出现「重复生成」或「无法续读」，RunPoll 就只能作为**低价值兜底**，不能替代生成级续接。

## 六、边界声明

- 本文件不改变插件现有行为；`v0.2.5` 仍是稳定基线。
- RunPoll 的可行性与 C-11 根因（出口链路回收）是两件事：即使 RunPoll 可用，也只说明「换了一种读法绕过出口限制」，不代表原生单连接长流问题被解决。
- 所有「未知」项都按未知记录，没有用推断冒充实测。
