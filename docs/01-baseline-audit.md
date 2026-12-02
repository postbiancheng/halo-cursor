# 基线审查报告（阶段一）

> 版本基线：`0.1.13`（commit `04e8fbb`）  
> 审查日期：2026-12-02  
> 范围：`halo-cursor` 插件全部源码 / 配置 / 测试 / 构建脚本  
> 不包含：Agent2API 宿主与 Agent2API WASM SDK（第三方，只读）

## 1. 审查方法与边界

本次审查逐行通读 `src/` 全部 9 个文件共 4466 行，并对照 SDK 源码确认宿主能力边界。所有结论均标注具体行号（0.1.13 基线），未经验证的推测一律标记为“待实测”，不写入缺陷清单。

三条硬边界：

1. 不修改宿与 SDK。宿主只暴露 `sdk::host(method, params)` 单一通道，SDK 源码路径 `/Users/yuanzhen/.cargo/git/checkouts/agent2providers-68c30a5ed6c5204b/b35b163/wasm/sdk/src/`。
2. 不虚构接口。需要宿主未提供的能力时，只能记录为能力限制并给出降级方案，不得在代码里假装实现。
3. 不假定风险已发生。需求文档列出的风险点，若源码中无对应实现，按“未命中”归档而不是伪造修复。

## 2. 构建与测试基线

| 项 | 基线值 |
| --- | --- |
| rustc / cargo | 1.100.0 (0ef1bc386 / 3acc79c0c) |
| `cargo test --locked --all-targets` | 14 passed / 0 failed |
| crate-type | `cdylib` |
| 优化配置 | `opt-level="s"`, `lto=true`, `strip=true`, `panic="abort"` |
| wasm 内存上限 | `memory_mib: 128`，`concurrency: 8` |
| 入口 | `halo-cursor.wasm`，`abi: 1` |

现有单测分布（共 14 个）：

| 文件 | 数量 | 覆盖内容 |
| --- | --- | --- |
| `src/errors.rs:404-506` | 4 | 错误分类、retry_after 解析、宿主资源上限独立分类 |
| `src/models.rs:557-671` | 4 | 模型目录映射、context 变体、runId 解析 |
| `src/usage.rs:619-811` | 5 | 用量时间戳、included pools、on-demand、grants、Grok Bot |
| `src/auth.rs:368-385` | 1 | 匿名公开 ID 抹除旧 token 前缀 |
| `src/chat.rs` | 0 | —— |
| `src/proto.rs` | 0 | —— |

关键缺口：`chat.rs`（1205 行，流式核心）与 `proto.rs`（336 行，编解码核心）零单测，而这正是需求 3.x / 5.x / 7.x 三项风险最集中的地方。

## 3. 模块职责与数据流

### 3.1 文件职责

| 文件 | 行数 | 职责 |
| --- | --- | --- |
| `src/lib.rs` | 163 | 宿主方法分发 `handle()`、`metadata()` 能力声明 |
| `src/chat.rs` | 1205 | RunSSE 流式转发、BidiAppend 上行、工具调用、生成级续接 |
| `src/usage.rs` | 811 | 订阅用量查询与规范化 |
| `src/models.rs` | 671 | 模型目录拉取 / 缓存 / picker→runId 映射 |
| `src/errors.rs` | 506 | 上游错误分类、错误码、重试策略、Connect 结束帧解析 |
| `src/auth.rs` | 385 | OAuth / API Key 认证、凭证归一化 |
| `src/proto.rs` | 336 | 手写 protobuf 编解码、Connect 帧解码器 |
| `src/client.rs` | 277 | HTTP 基础封装、UUID、JWT exp 解析、空读退避 |
| `src/config.rs` | 112 | 设置 schema、client version、续接上限读取 |

### 3.2 对话转发主链路

```
lib.rs handle("conversation")
  -> sdk::take_body()
  -> chat::forward(body)                       src/chat.rs:616
       -> http::json_exceeds(body, 4MiB)        正文超限拒绝
       -> tools_of(body)                        提取工具声明
       -> conversation_blobs(body, tools)        OpenAI messages -> Connect proto blob
       -> models::resolve_run(model_raw, account) picker id -> runId + maxMode
       -> loop {
            context.build_run(...)              组装 RunRequest
            run_attempt(...)                     单次上游尝试
          }
```

`conversation_blobs`（`src/chat.rs:118-259`）把每条消息序列化为 JSON 字节后按 SHA-256 内容寻址存入 `blobs`（`src/chat.rs:281-287`），消息列表只保存 32 字节摘要。上游通过 KV 回调（`handle_kv`，`src/chat.rs:1036-1076`）按摘要回取内容，命中 `turn_blobs` 或 `blobs`，未命中则回复 `blob not found`。这是本插件与 Cursor 通信的核心协议特征，任何改动都必须保住“内容寻址 + 按需回取”语义。

### 3.3 单次尝试内部结构

`run_attempt`（`src/chat.rs:802-1034`）是稳定性的重心，当前结构：

1. `http::open_raw` 建连，刻意**不传** `timeout_ms`（`src/chat.rs:812-820`），避免宿主把它当作整体下载截止时间。
2. `bidi_append` 发送首帧（seq 从 0 开始）。
3. 主循环：每轮依次检查工具批静默、首包超时、流空闲、心跳，然后 `response.read()`。
4. 分帧后按 `message.num` 分发：`1` 为更新流（文本 / 推理 / 工具状态 / 用量），`2` 为 exec，`4` 为 KV 回调。

## 4. 宿主与 SDK 能力边界（第三方限制清单）

这些是需求中反复提到、但**在宿主侧就不具备**的能力，后续所有方案都必须在此前提下设计：

| 编号 | 限制 | 证据 | 影响的需求 |
| --- | --- | --- | --- |
| C-01 | 无并发读接口 | `sdk/src/http.rs:246-253`，`Response::read` 内部调 `host("http.read", {id})`，单连接串行阻塞读 | 3.3（真异步心跳） |
| C-02 | 无日志类 host 方法 | SDK 方法表中无 log/emit 通道 | 十三（请求级诊断日志） |
| C-03 | 无法控制 host fuel | 空读不补充 fuel 窗口，只能靠退避降频 | 3.3（busy-poll 烧 fuel） |
| C-04 | 无服务端会话恢复接口 | RunSSE 每次都是新的 generation 请求 | 4.x（只能做“生成级续接”） |
| C-05 | 无 JWT 验签能力 | 插件内无法验证签名，只能读 `exp` | 九（认证安全） |
| C-06 | 无并发写同一流接口 | BidiAppend 是独立 HTTP 请求，可并发但与读共享 fuel 预算 | 3.3 |
| C-07 | `session.*` 无需在 `requires` 声明 | 核对 `wasm/sdk/src/lib.rs:107-111` 与同级插件（halo-codex 0.2.9、trae 0.1.3）确认属 ABI 基础通道 | 十三（诊断环存储） |
| C-08 | 登录 `allowed_hosts` 与 `origins` 语义不同 | `origins` 约束插件自身 HTTP 请求；`allowed_hosts` 交给宿主登录 UI 约束外部浏览器跳转，二者不可互相推导 | 九（域名最小权限） |

**结论：需求 3.3 要求的“真正异步心跳”在本 SDK 上不可实现。** 当前实现是在读循环间隙发心跳，属于“串行插入式心跳”，必须在文档中如实标注为降级方案，不得声称已实现异步心跳。

## 5. 结论

代码整体质量良好：分层清楚，错误分类有框架，续接与工具批处理都有意设计过。但需求点名的风险几乎全部真实存在，尤其是流式状态耦合（`StreamOut` 跨 attempt 共享 `started`）、心跳失败即断流、工具批静默推断结束这三处，属于会在长流场景真实丢数据的缺陷。

详细问题清单见 `docs/02-issue-register.md`。
