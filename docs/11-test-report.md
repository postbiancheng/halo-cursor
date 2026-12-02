# 测试报告（0.2.2）

## 一、总览

| 层级 | 数量 | 结果 | 命令 |
| --- | --- | --- | --- |
| Rust 单元测试 | 83 | 全通过 | `cargo test --locked --all-targets` |
| WASM 集成测试 | 64 | 全通过 | `node --test tests/forward-wasm.mjs` |
| 格式检查 | — | 通过 | `cargo fmt --all -- --check` |
| 静态检查（host） | — | 0 warning | `cargo clippy --locked --all-targets -- -D warnings` |
| 静态检查（wasm32） | — | 0 warning | `cargo clippy --locked --target wasm32-unknown-unknown -- -D warnings` |
| 真实工具调用 | 12 个用例（11 通过 / 1 跳过） | 通过 | `node scripts/tool-call-test.mjs` |
| 真实客户端任务 | 10 | 10 通过 | `./scripts/client-check.sh` |
| 真实并发 | 1/2/4/8 并发 + 8 并发用量查询 | 通过 | `node scripts/concurrency-test.mjs` |
| 真实长流冒烟 | 原生 4 个目标 + 续接 1 段 | 见第五节 | `./scripts/smoke-local.sh` |
| 长期稳定性 | 100 短 + 20 长 + 并发 | 见 `docs/15-stability-report.md` | `node scripts/stability-test.mjs` |

基线：0.1.13 为 14 个单测 + 1 个 WASM 集成测试；0.2.0 为 45/43；0.2.1 为 62/45；0.2.2 为 **83/64**。

## 二、单元测试分布（83）

| 模块 | 数量 | 覆盖重点 |
| --- | --- | --- |
| `src/stream.rs` | 35 | 六类期限独立、结束判定全分支、续接预算与退避、结构化输出禁续接、零产出重启、去重裁剪、工具批语义、用量下限 |
| `src/errors.rs` | 9 | retry-after、鉴权/额度/内容分类、宿主四变体映射（`host_kind`/`host_view`）、gRPC 名字映射 |
| `src/proto.rs` | 8 | 帧长/批次越界、wire 标志、半帧保留、字段号越界、变长整数截断、非 UTF-8 替换、零长结束帧 |
| `src/usage.rs` | 6 | 套餐窗口、On-demand、赠金、Grok Bot、可选来源失败记账 |
| `src/diagnostics.rs` | 6 | 记录往返、环有界、`output_ms`、快照形状、旧记录兼容 |
| `src/models.rs` | 5 | 目录解析、variant 选择、未知模型标记 unlisted |
| `src/codes.rs` | 5 | 每个码归入已知分类、前缀与唯一性、kind 映射 |
| `src/chat.rs` | 5 | 参数解析拒绝非法 JSON、六类期限独立、续接判定不被转成失败、401 刷新只一次且只在首字节前 |
| `src/client.rs` | 3 | JWT 过期提示钳制、已过期不被推入未来、无有效载荷返回空 |
| `src/auth.rs` | 1 | 公开账号视图不泄露密钥 |

## 三、WASM 集成测试（64）

通过自建宿主桩（`hostRun`）在**真实 WASM 二进制**上跑完整转发路径。0.2.2 新增 4 项资源上限用例，另有 0.2.2 之前累计的 60 项（续接/重启、工具批、MCP 握手、诊断通道、结构化输出、退避等）。

| 主题 | 代表用例 |
| --- | --- |
| 资源上限（新增） | 5 MiB 请求体 → 413 `cursor_plugin_resource_limit` 且不发上游；帧头声明 2 MiB+1 → 资源上限；9 MiB 正文 → 缓冲上限；连续 3 个大请求线性内存不增长 |
| 断流与重启 | 零产出切断重放同一请求（`attempts=2, continues=0`）、仅推理切断不续接、工具调用已发出后不重放 |
| 续接 | 上限跟随配置、去重裁剪、退避序列 `[250, 500]`、结构化输出禁续接 |
| 工具批 | MCP 握手不计入已应答、只有握手就断流时重放、批次未完成不提前结束 |
| 诊断 | 成功/失败两条路径都把记录放在 SSE 注释里、记录不含 prompt 与凭据、切断后仍有记录 |
| 协议 | 结束帧后仍有数据报错、gzip 帧、半帧保留、空读退避 |

## 四、真实环境测试

### 4.1 真实工具调用（`scripts/tool-call-test.mjs`）

模型 `cursor/auto`，全部工具有副作用为零（只回显入参）。最近一次运行：**11 通过 / 0 失败 / 1 跳过**。

| 用例 | 证据 |
| --- | --- |
| 单工具调用 | `200, calls=1, finish="tool_calls"` |
| 同回合双工具 | `calls=2`，id 不同、参数各自正确 |
| 结果回传后作答 | 第二轮 `finish="stop"` |
| 二轮连续工具 | `rounds=2` |
| 中文/换行/引号参数 | 参数原样到达工具 |
| 大参数（1 775 字符） | 未截断（含 `END-MARKER-9f3a`） |
| 正文 + 工具混合 | 正文与 `tool_calls` 同帧到达 |
| 工具执行失败 | 失败结果回传后回合正常结束 |
| 未声明工具 | 不编造（`calls=0`） |
| 双结果 ID 关联 | 结果按 id 回到对应调用 |
| 用户取消 | 取消后下一次请求正常 |
| 批内断流 | 跳过：真实上游的切断时机不可注入，确定性覆盖在 `tests/forward-wasm.mjs` |

### 4.2 真实客户端任务（`scripts/client-check.sh`，OpenCode v2.1.4）

隔离目录 `/tmp/halo-client-run`，按**任务结果**判分而不是按 HTTP 状态：**10/10 通过**。

| 任务 | 判定依据 |
| --- | --- |
| 普通问答 | 回复 261 字节 |
| 长文（4 975 字节） | 需要多次上游请求，客户端仍拿到完整回复 |
| 长代码 | `fib.js` 打印 20 行 |
| 创建文件 | `notes.md` 含 alpha..gamma |
| 修改文件 | 第二行替换、第一行保留 |
| 多文件改动 | `math.js` + `main.js`，`node main.js` 输出 5 |
| 跑测试并读结果 | `node --test test/` 通过 |
| 按失败结果修复 | 预置错误实现，修复后套件转绿 |
| 同一会话第二轮工具调用 | 追加 `multiply` + 用例，套件仍绿 |
| 用户取消 | 取消后下一次请求被正常服务 |

### 4.3 真实并发（`scripts/concurrency-test.mjs`）

| 并发 | 完成 | 诊断记录 | 唯一 requestId | 首字节 |
| --- | --- | --- | --- | --- |
| 1 | 1/1 | 1 | 1/1 | — |
| 2 | 2/2 | 1+1 | 2/2 | p50 2 956 ms / p95 3 519 ms（全阶段） |
| 4 | 4/4 | 1+1+1+1 | 4/4 | |
| 8 | 8/8 | 每条 1 个 | 8/8 | |
| 8 并发用量查询 | 8/8 | — | — | 56 ms 总耗时 |

结论：并发下没有请求串扰、没有诊断记录丢失或互相覆盖（requestId 全唯一、每条记录只出现一次）。

## 五、真实长流冒烟（`scripts/smoke-local.sh`）

分两段，语义不同：

### 5.1 原生长流（禁用续接，`maxStreamContinues=0`）

| 目标 | 客户端跨度 | 插件 attempts | continues | 宿主 attempts | 结论 |
| --- | --- | --- | --- | --- | --- |
| 40 s | 23.0 s | 1 | 0 | 1 | 上游 30.0 s 断开连接（CUT） |
| 60 s | 18.5 s | 1 | 0 | 1 | 同上 |
| 120 s | 17.8 s | 1 | 0 | 1 | 同上 |
| 300 s | 2.8 s | 1 | 0 | 1 | 同上 |

四次全部在 ~30.0 s 被 `peer closed connection without sending TLS close_notify` 切断，插件侧 attempts=1、continues=0、无插件超时、宿主未重试。**因此原生单连接长流在 40 s 以上无法验证**，脚本以退出码 3（SMOKE INCOMPLETE）如实报告，而不是打印通过。

### 5.2 生成级续接（`maxStreamContinues=5`）

`attempts=5, continues=4, 6 779 字符, partial=false, endReason='end_frame'`：真实切断被 4 次续接修复，客户端拿到完整回复。同时也说明默认上限 2 只能覆盖约 3 次上游请求（见 `docs/13` 的 B 类取舍）。

## 六、测试有效性审计

用户 §2 要求「不得靠改测试预期掩盖实现缺陷」。本轮改动全部有记录：

| 被改的预期 | 原因 | 是否掩盖缺陷 |
| --- | --- | --- |
| 零产出 EOF 断言 `attempts === 1` → 显式设置 `maxStreamContinues: 0` | 零产出现在会重放（N-04），默认预算下 attempts 不再固定为 1 | 否，新断言更严格（明确「不续写正文」） |
| `stream_idle_after_tool_semantics_never_continues` 期望 `STREAM_IDLE` → `PARTIAL_STREAM` | 有输出时错误码若仍报「流空闲」会误导 | 否，错误码更准确 |
| 单工具用例从 502 变为 200 | N-09 修的是插件缺陷（MCP 握手被计数） | 否，属于修复后应有行为 |
| 续接上限历史默认 32 → 2、后按配置派生 attempts | N-05：配置 5 曾只给 3 次 | 否，新测试断言配置真的生效 |

新增测试均先在有缺陷的构建上失败、修复后通过（N-09 的 MCP 握手用例、N-03 的批次语义用例、N-04 的重放用例）。

## 七、未覆盖与限制

- **真实上游的批内断流**：无法注入切断时机，只能由 `tests/forward-wasm.mjs` 覆盖（跳过项已在报告中标注）。
- **DSH 桌面客户端任务**：本机没有可脚本化的 `dsh` CLI，桌面端只能人工验收；同一 HTTP 契约已由 OpenCode 与两个脚本覆盖。记为 `docs/13` 的 C 类。
- **跨平台 wasm 哈希差异**：aarch64-darwin 与 x86_64-linux 生成代码不同，校验以 `.build-info` 的 git_commit 与 `.sha256` 为准。
- **宿主 RSS**：插件无法读取，`docs/16` 只给出自身缓冲上限与实测线性内存，不称为内存占用测试。
