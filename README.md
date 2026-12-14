# Halo Cursor

Agent2API WASM 插件仓库：https://github.com/postbiancheng/halo-cursor

用 Cursor 订阅账号转发对话、查询用量。Provider id：`halo-cursor`。

协议行为对照 Magpie 社区插件 [`@magpie-community/opencode-cursor-auth`](https://github.com/magpie-community/plugins/tree/main/packages/cursor)（MIT），Rust 干净重写，不搬 JS。

## 能力

| 能力 | 说明 |
|---|---|
| 登录 | 浏览器 Deep Control（PKCE + `/auth/poll`），或导入 Integrations API Key |
| 模型 | 登录后 `AiService/AvailableModels`；常规刷新间隔 10 分钟，保留最近一次成功目录最多 7 天 |
| 对话 | `AgentService/RunSSE` + `BidiService/BidiAppend`，走 WASM 宿主 HTTP |
| 用量 | 套餐窗口 + On-demand（`GetHardLimit`）+ 活动赠金 grants + Grok Bot Sand |
| 设置 | clientVersion、teamId、默认推理强度、断流续写上限（maxStreamContinues，默认 5，上限 5）、自动重试 Max Mode（autoMaxMode，默认关闭）、Grok Bot 用量查询（sandUsageLookup，默认关闭） |
| 错误 | 13 类统一错误码（`src/codes.rs`），区分鉴权、额度耗尽、瞬时限流、上游容量、协议违规与中途断流 |

## 转发行为

当前使用 Cursor 的 HTTP 兼容路径，上行发给 `BidiAppend`，下行读 `RunSSE`。Cursor 的原生 `AgentService/Run` 使用 HTTP/2 双向 Connect 流，接入它需要宿主在同一请求中持续写入和读取。

这两条流式 RPC 的传输协议版本由运行环境决定，插件无权选择，也无法感知或干预连接建立与切断。

**关于「约 30 秒断流」（历史问题 C-11，已定位并已消失）**：2026-11 至 2026-12 初，本机网络出口会在「同一条 TCP 连接上客户端→服务端应用层字节静默约 30 秒」时回收该连接（对端以无 TLS `close_notify` 结束，非空闲超时、非心跳饥饿），与 Cursor 服务端协议无关——独立 HTTP/1.1、HTTP/2、WebSocket 探针在多个上游主机上均复现，换代理客户端（Loon→Surge）与接入模式（TUN/HTTP 代理/SOCKS5）都不改变判据。网络出口修复后该现象不再出现：h1 SSE 零上行存活 300 s、`api2.cursor.sh` h2 无 PING 存活 300 s、原生单连接 40/60/120/300 s 四档各 3 次全部 `end_frame` 完成（见 `experiments/transport-probe/`）。历史取证与对照矩阵完整保留在该目录，不因问题消失而删除。下文「断流续写」仍是**异常兜底**，不是长流的必要条件。

- 对话优先读取账号缓存，模型发现由 `models.refresh` 执行。目录暂时不可用时仍可尝试最近一次成功的模型映射。
- 首个可交付增量到达时发送成功响应头。文本流按 Connect 结束帧判定成功。工具调用只认 Cursor 声明的批次计数收尾，绝不靠静默时间推断；调用方在下一次请求附上工具结果。流已经输出正文、推理或工具调用时发生错误，按部分输出失败处理。
- 支持 gzip Connect 帧和分片交付。请求正文限制为 4 MiB，图片等非文本内容返回请求错误。`tool_choice: none` 禁用本轮工具。`max_tokens`、`temperature`、`parallel_tool_calls`、指定工具及强制工具调用目前没有 Cursor 参数映射。
- RunSSE 不向宿主传 `timeout_ms`（该字段会给上游下载加硬性总期限，长流会被提前掐断）；BidiAppend 仍用 60 秒总期限。也不向 Cursor 发送 `connect-timeout-ms`。六类期限彼此独立：建连 15 秒、首包 60 秒（每次上游请求独立计时，续写后重新开始）、流空闲 90 秒、心跳间隔 5 秒、工具计数等待 30 秒、BidiAppend 60 秒。插件每次重新获得执行机会时，最多每 5 秒尝试发送一次 BidiAppend 空心跳，心跳失败独立记账、连续失败超过阈值才判流死，不再等同于业务失败；RunSSE 和 BidiAppend 的空块读取均采用 50ms 至 1 秒的指数退避，收到数据后恢复短间隔。若一次宿主 `response.read()` 持续阻塞，插件代码无法并发发心跳，因此此调整是保活尝试，不保证覆盖所有断流场景。
- 插件在已有输出且尚未开始工具调用时，遇到可识别的传输中断、宿主流空闲超时，或帧边界 EOF 且未报告回合结束，会启动新的 RunSSE 请求继续生成；次数由「断流续写上限」（`maxStreamContinues`，默认 5，上限 5，0 表示不续写）控制。这是将已输出文本（与已发出的推理）放回上下文后的生成级续接，**并非服务端断点恢复，也不是无损续传**：
模型可能重复或改写后续内容，插件只能做有界的跨增量去重（400 字节窗口、匹配长度至少 8 字节且 3 字符、持有最长 1.5 秒，
宁可多输出也不删真实内容）。客户端仍看到同一条流，各段已报告 token 用量合并返回；
诊断注释 `: halo-cursor-diagnostics {json}` 里的 `attempts`/`continues`/`replays`/`upstreamCuts`/`resumeDroppedBytes` 可以核对每次上游请求。
- 需要自动续期时，添加账号时选择「导入 Cursor API Key」，插件会用有效的 Key 兑换新令牌。浏览器授权到期或被 Cursor 拒绝后，需要重新授权。
- 浏览器登录时，插件按令牌的 `exp` 记录到期时间，最长 90 天。无法读取时按 60 天估算。Cursor 可能提前拒绝令牌。升级不会改写已有账号的到期时间，重新授权后才会按新规则计算。

## 文档

| 文档 | 内容 |
| --- | --- |
| [docs/01-baseline-audit.md](docs/01-baseline-audit.md) | 基线审查：构建测试基线、模块职责、主链路、宿主能力限制 C-01–C-08 |
| [docs/02-issue-register.md](docs/02-issue-register.md) | 问题清单：33 个问题的证据行号、需求条款、修法与状态 |
| [docs/09-architecture.md](docs/09-architecture.md) | 架构说明：分层、数据流、状态类型、结束判定、资源约束、修改指南 |
| [docs/10-real-request-report.md](docs/10-real-request-report.md) | 真实请求报告：真实宿主 + 真实账号冒烟、A/B 对照、未覆盖路径 |
| [docs/11-test-report.md](docs/11-test-report.md) | 测试报告：149 单测 + 91 集成测试、真实工具/客户端/并发验证、测试有效性审计 |
| [docs/13-open-issues.md](docs/13-open-issues.md) | 未解决问题与第三方能力限制清单（A/B/C/D 四类） |
| [docs/15-stability-report.md](docs/15-stability-report.md) | 长期稳定性报告：任务成功率、首字延迟、断流率、续接成功率、错误分布 |
| [docs/16-resource-limits.md](docs/16-resource-limits.md) | 资源上限与内存语义：每处缓冲的上限、实测线性内存、能证明什么与不能证明什么 |
| [docs/17-openai-parameters.md](docs/17-openai-parameters.md) | OpenAI 参数兼容策略：完全支持 / 部分支持 / 允许降级 / 显式拒绝四类 |
| [experiments/transport-probe/](experiments/transport-probe/README.md) | 传输层独立调查（不进安装包）：C-11 根因与对照实验、网络恢复前后对比、h2 可行性、RunPoll 与 WebSocket Bridge 结论 |
| [CHANGELOG.md](CHANGELOG.md) | 版本变更 |
| [docs/archive/](docs/archive/README.md) | 历史阶段报告（0.1.13–0.2.2 过程记录，结论已被取代） |

## 构建
本地、CI 和打包统一使用 rustup，Rust 版本、工具和 WASM target 由 `rust-toolchain.toml` 固定。macOS 同时装有 Homebrew Rust 时，将 `~/.cargo/bin` 放在 Homebrew 的 bin 之前。

```bash
rustup toolchain install --no-self-update
./scripts/pack.sh
```

产物：`dist/agent2api-wasm-halo-cursor-<version>-wasm32-unknown-unknown.zip`（含 `assets/logo.svg`），另有 `.sha256` 校验文件和 `.build-info` 构建记录。

## 冒烟

本机 Agent2API（默认 `127.0.0.1:3065`）已安装当前版本、且有可用 Cursor 账号时：

```bash
./scripts/smoke-local.sh
```

脚本默认使用 `cursor/auto`，该路由组应仅包含 Halo Cursor 的 `auto` 模型。可用 `HALO_CURSOR_SMOKE_MODEL` 指定实例上对应的路由组。

冒烟分两段，语义不同：

- **原生单连接长流**：临时把 `maxStreamContinues` 设为 0，逐个目标断言插件 `attempts==1`、`continues==0`、宿主未重试、`endReason=end_frame`、`partial=false`。目标由 `HALO_CURSOR_NATIVE_DURATIONS` 指定（默认 `40 60 120 300`，显式传空串可跳过）。网络恢复后实测 12/12 PASS（单连接 64–444 s），另有 4500 字长任务 3/3 在一次上游生成内完成。
- **生成级续接**：把上限设为 5，报告是否发生切断、续接次数和最终完成状态。

退出码：0 全通过、1 硬失败、3 原生单连接长流未达成（如实标记）。

其他真实环境脚本：

```bash
node scripts/tool-call-test.mjs      # 真实工具调用：单/多/多轮/大参数/取消等 12 个用例
./scripts/client-check.sh            # 真实客户端任务：OpenCode 在隔离目录完成 10 个任务
node scripts/concurrency-test.mjs    # 1/2/4/8 并发：请求串扰、诊断归属、用量查询并发
node scripts/stability-test.mjs      # 长期稳定性：规模可配置并有请求上限
```

离线回归可用 `cargo test --locked`，构建 WASM 后运行 `node --test tests/forward-wasm.mjs`。

## 安装

在 Agent2API 的「插件 → 更多操作 → 从 GitHub 仓库安装…」中输入 `postbiancheng/halo-cursor`。也可以从 [GitHub Releases](https://github.com/postbiancheng/halo-cursor/releases) 下载以 `-wasm32-unknown-unknown.zip` 结尾的安装包，在插件页面导入或通过本机 API 安装。

仓库使用 `agent2api-plugin` 主题参与[社区自动收录](https://github.com/aimod-cc/Agent2API/blob/main/docs/plugin-development.md)。社区目录由 Agent2API 定期同步。

```bash
# 示例：通过本地 API 安装（需 AGENT2API_API_KEY）
python3 - <<'PY'
import base64, json, urllib.request, os
key = os.environ["AGENT2API_API_KEY"]
with open("pack.json") as f:
    pack = json.load(f)
zip_path = f"dist/{pack['id']}-{pack['version']}-wasm32-unknown-unknown.zip"
body = json.dumps({"packB64": base64.b64encode(open(zip_path, "rb").read()).decode()}).encode()
req = urllib.request.Request(
    "http://127.0.0.1:3065/api/plugins/install",
    data=body,
    headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
    method="POST",
)
print(urllib.request.urlopen(req, timeout=60).read()[:200])
PY
```

## 发布

对齐 `Cargo.toml`、`Cargo.lock` 和 `pack.json` 的版本。候选包通过真实短对话和至少 40 秒的长流冒烟后，再提交、推送并打标签。发行工作流会先检查标签对应的提交，再上传 ZIP、`.sha256` 和 `.build-info`。

```bash
version=$(node -p "require('./pack.json').version")
git tag -a "v$version" -m "Halo Cursor $version"
git push origin "v$version"
```

## 版本摘要

- **0.2.10**：默认 `clientVersion` 跟到 `2026.11.22-e9042b2`（当前主流 cursor-agent）；设置里仍可手动覆盖。
- **0.2.9**：断流续写默认从 2 次增加到 5 次。已有显式设置保持不变，设为 0 可关闭续写。
- **0.2.8**：修复浏览器授权可能在 24 小时后提前失效的问题。对话和用量查询遇到浏览器凭据失效时会提示重新授权。
- **0.2.7**：措辞修正。续接预算用尽时的提示不再宣称「上游每条约 30 秒结束一次连接」（那是 2026-12-07 已修复的本机出口故障 C-11，不是 Cursor 的固有行为），改为只说明「需要的续接次数超过当前上限」；`src/stream.rs` 7 处注释同步修订。**无代码行为变化**，触发条件、上限数值与建议动作均未动。
- **0.2.6**：单点修复。修掉上游「模型先发起工具调用、随后放弃」时的误判：上游发 `7 writing → 2 started → 3 completed` 且无 exec，旧守卫要求「已 writing 且未 started」，把这条 `completed` 丢掉，导致正文已完整交付却被判 `partial=true` + `cursor_tool_batch_incomplete`。现按上游显式声明结算该批次，并让纯被放弃的批次继续读到结束帧，按正常回复收尾；真正缺帧仍照旧报错。实测取证：真实调用路径从不发字段 3，放弃路径必发。新增 5 个单测（共 148），WASM 集成测试 87 项全过。
- **0.2.3**：输出正确性、请求成本与模型兼容。修掉两个 P0：GPT 系列的工具结果回传（上游工具 id 含换行，旧实现把换行改成 `__`，回传后上游匹配不到结果）与纯推理回合被冷重放（思考超过 30 秒的请求必然失败且重复计费）；续接去重改为跨增量的有界过滤；诊断补到 attempt 级并修正「把最终失败数当断流数」的口径；OpenAI 参数逐项声明支持边界；`chat.rs` 按职责拆出 `request.rs`/`tools.rs`/`recovery.rs`/`resume.rs`。真实验证：输出完整性 6/6、多模型矩阵 74/74、工具调用 11/0/1、OpenCode 任务 10/10、稳定性 31/32，续接上限阶梯证明默认值 2 是第一个可靠档位。共 113 单测 / 81 集成。
- **0.2.2**：生产稳定性完善。复核 25 项整改并修掉 8 个新缺陷（4 个 P0）：宿主错误分类枚举越界、工具批状态被重置、零产出断流直接失败（改为重放同一请求）、MCP 握手被计为被拒工具调用；另有续接预算死配置、诊断在真实宿主不可读（改为随调用方流下发）、结构化输出被续接、续接正文重复。资源上限统一为 `cursor_plugin_resource_limit`，故意中止不再被改写成 `cursor_partial_stream`。新增真实工具调用（12 用例）、OpenCode 客户端任务（10 项）、1/2/4/8 并发、可配置规模长期稳定性四个脚本，冒烟拆成原生/续接两段。新增 83 个单测与 64 个 WASM 集成测试。
- **0.2.1**：修复宿主契约违例——`classify` 的 `upstream_code` 此前输出 gRPC 状态**名字**（空串时触发宿主 `invalid type: string "", expected i64`，整条分类被丢弃、真实错误被覆盖并重试 3 次），现改为数字码或 `null` 并透传 `reset_at`；启用单次生成 10 分钟时间预算，仅作续接闸门、绝不当下载超时；打包脚本改为可复现 zip。新增 62 个单测与 45 个 WASM 集成测试。
- **0.2.0**：稳定性整改版，不加功能。流式状态拆为五类类型化状态（会话/单次尝试/续接/工具调用/用量），首包超时改为每次上游请求独立计时，心跳失败独立记账不再等同业务失败；六类期限彼此独立，结束原因收敛为 11 种枚举经单一决策函数判定，不再用补发 `[DONE]` 掩盖异常；续接上限默认 32→2、上限 5，续接前校验请求体大小并按增量回填上下文；工具批只认声明计数、参数解析失败不再回退 `{}`、工具 ID 确定性生成；proto 字段号集中管理，单实例内存上界经编译期断言；错误码收敛为 13 类 21 个常量；模型不再静默替换（未知模型原样转发并附 `notice`），Max Mode 与 Grok Bot 用量查询改为显式设置（默认关闭），JWT 过期判断降级为提示并以 401 为权威；用量查询区分「未查询」「查询失败」「额度耗尽」；新增请求级诊断环 `admin.action: diagnostics.recent`；新增 59 个单测与 44 个 WASM 集成测试。
- **0.1.13**：断流续写上限改为可配置设置（`maxStreamContinues`，默认 32，范围 0–256，0 表示不续写），续写判定纳入宿主流空闲超时，断流错误附带 request_id、耗时、字节数与心跳诊断。
- **0.1.12**：统一 Rust 1.100.0 和锁定构建，改用 `time` 解析用量与限流时间，CI 增加 WASM、安装包校验及标签触发的发布。
- **0.1.11**：修复流式响应状态、工具批次收尾、BidiAppend 退避、EOF 续写及用量合并；修复登录轮询卡住、空模型目录覆盖缓存及上下文变体选择。
- **0.1.10**：断线续写复用历史消息哈希和工具定义，区分宿主计算额度与账号用量；冒烟测试走独立路由，移除账号开关操作。
- **0.1.9**：长思考空读采用指数退避并限制为每秒一次，收到上游数据后恢复短间隔，避免长流耗尽 WASM fuel。
- **0.1.8**：移除额度展示中的 Free usage 和 Total 冗余条目，保留免费额度可用性判断。
- **0.1.7**：整理共享代码与额度参数结构，修复冒烟账号恢复窗口，并加强格式、静态检查及版本一致性 CI。
- **0.1.6**：RunSSE 空块读取增加短暂退避，避免忙等耗尽 WASM 燃料窗口。
- **0.1.5**：模型目录明确声明不支持图片，与文本请求校验保持一致，避免图片请求被错误路由到 Cursor。
- **0.1.4**：目录顶层声明 `supportsToolCall` 与 token 上限，避免路由组因「工具调用能力未声明」剔空成员。
- **0.1.3**：修复流结束判定和 Max Mode 重试，支持跨帧工具批次与 gzip，移出对话中的网络目录刷新；增加 RunSSE 中途断开后的生成级续接；并加强重试、冒烟和构建校验。
- **0.1.2**：对话按 `legacySlug` / GetUsableModels 选稳定 variant；`cli-` 客户端版本；早发响应头与 Max Mode 重试；错误 details 解析；`auto` 冒烟脚本。
- **0.1.1**：用量补齐 On-demand、活动赠金 grants、Grok Bot（`get-sand-usage-status`，aside）。
- **0.1.0**：首版——Deep Control / API Key 登录、模型目录、用量、RunSSE 对话转发与错误分类。

## 维护模式

2026-12-08 起，七阶段稳定性整改专项与 C-11 网络断流专项**正式关闭**，进入**实际使用与缺陷驱动的维护模式**：

| 项 | 约定 |
| --- | --- |
| 何时开发 | 只在发现**明确、可复现**的缺陷或真实功能需求时。不再做大规模重构，不重复已完成的调查（RunPoll、WebSocket Bridge、出口对照等路线均已终止并归档在 [experiments/transport-probe/](experiments/transport-probe/README.md)） |
| 保留的能力 | 生成级续接、纯推理续接、ResumeFilter、StopFilter、无进展保护、工具调用状态机全部保留；`maxStreamContinues` 默认 5 次，可设为 0～5 次 |
| 首字延迟（TTFT） | **性能观察指标**，不是缺陷指标也不是门禁。只有在控制住模型、推理强度、账号、网络四项变量、并能证明插件自身引入排队时才按缺陷处理 |
| 官方 Cursor 客户端对照 | **可选事项**，不作为发布门禁（`cursor-agent` 非交互认证不可用，见 docs/13 C-13） |
| HTTP/2 宿主支持 | **长期优化**（docs/13 C-15），不是当前稳定版本的必要条件 |
| DSH 桌面端人工验收 | 长上下文、多轮任务、用户取消三项仍需人工点击，清单见 [docs/13](docs/13-open-issues.md) J.4 |

## 许可

本项目以 **AGPL-3.0-only** 发布，完整文本见 [LICENSE](LICENSE)，与 `Cargo.toml` 的 `license = "AGPL-3.0-only"` 一致（此前仓库只声明了 SPDX 标识而没有许可正文，0.2.2 补齐）。

插件依赖的 `agent2api-wasm-sdk` 与 Agent2API 宿主是第三方组件，不在本仓库内、也未做任何修改；它们各自的许可与使用条款以其发布方为准。
