# 真实请求报告（累计至 0.2.9）

本报告记录整改后插件在**本机真实 Agent2API 宿主 + 真实 Cursor 账号**上的运行结果，不是模拟或桩数据。

> **历史口径说明（2026-12-08）**：0.2.5 及更早章节中出现的「上游 30 秒断流 / 每连接约 30 秒寿命」，其真实原因是**当时本机网络出口的故障**（C-11），已于 2026-12-07 随出口修复消失，**不是 Cursor 上游的固有行为**。这些章节保留原始测量与当时的判断作为历史记录；当前结论见本文「0.2.6 实测记录」与 `docs/13` 的 C-11。

## 环境

| 项 | 值 |
| --- | --- |
| 宿主 | Agent2API，`http://127.0.0.1:3065` |
| 插件 | `agent2api-wasm-halo-cursor` 0.2.0（由 `dist/agent2api-wasm-halo-cursor-0.2.0.zip` 安装） |
| 账号 | 1 个已启用的 `halo-cursor` 账号 |
| 模型路由 | `cursor/auto` |
| 日期 | 2026-12-02 |

## 冒烟结果（`./scripts/smoke-local.sh`）

```
PROGRESS: 15.0s, 226 content deltas, 908 chars
PROGRESS: 30.0s, 668 content deltas, 2733 chars
PROGRESS: 45.1s, 923 content deltas, 3679 chars
OK: plugin 0.2.0 ready
OK: /v1/models has 50 halo-cursor models; auto present
OK: models.refresh completed
OK: enabled halo-cursor account found
OK: usage available=34.59 windows=2 credits=True
OK: short cursor/auto chat, TTFT=2.80s, 1 content deltas
OK: cursor/auto long chat: 41.5s one stream, 1069 content deltas, 4281 chars
SMOKE PASS
```

### 逐项解读

| 检查项 | 结果 | 说明 |
| --- | --- | --- |
| 插件安装态 | 0.2.0 / ready | 新包可被宿主正常加载，`wasm.json` 的 ABI、能力声明与收紧后的 origins 均被接受 |
| 模型目录 | 50 个模型，`auto` 在列 | 登录态模型发现链路未被改动破坏 |
| 目录刷新 | 成功 | `models.refresh` 正常 |
| 账号 | 1 个启用账号 | 账号规范化未受影响 |
| 用量 | available=34.6，2 个窗口，credits=True | 用量聚合仍可用；`sandUsageLookup` 默认关闭后报告结构未变 |
| 短对话 | TTFT 2.80 s，1 个增量 | 首包路径正常，未触发 60 s 首包超时 |
| 长对话 | 41.5 s 单条流，1069 增量，4281 字符 | **关键项**：超过 40 s 仍未断开，说明心跳与流空闲判定未误杀长流 |

长流是本次整改最需要真实验证的一项：阶段二把心跳失败从「立即失败」改成「独立记账 + 阈值」，阶段三删掉了 30 秒静默收尾。如果这两个改动有误，41.5 秒的长流会最先暴露（要么心跳计数误判流死，要么被静默兜底提前收尾）。实测单条流跑满 41.5 秒、1069 个增量、无断流无提前结束，两项改动在真实环境成立。

## 未覆盖的部分

以下路径在本次冒烟中**未被触发**，只能依赖单元测试与 WASM 集成测试的桩覆盖，如实记录：

| 路径 | 为何未覆盖 | 现有保障 |
| --- | --- | --- |
| 断流续接（Continue 分支） | 长流 41.5 s 未断，未进入续接 | 集成测试 `repeated EOFs stop at the default continuation limit of 2` 等 6 项 |
| 首包超时 / 流空闲超时 | 上游正常返回 | 集成测试 2 项 + `stream.rs` 单测 3 项 |
| 工具调用批次 | 冒烟请求未带工具 | 集成测试 4 项 + `stream.rs` 单测 5 项 |
| 401 强制刷新 | 令牌有效 | `chat::tests::a_401_refreshes_at_most_once_and_only_before_the_first_byte` |
| Max Mode 自动重试 | 未触发该上游错误 | 集成测试 3 项（含 `autoMaxMode: true` 场景） |
| Grok Bot 用量查询 | 默认关闭 | `usage::tests::a_failed_optional_source_is_reported_not_silently_empty` |
| 取消（499） | 冒烟未取消 | 集成测试 `a cancelled upstream read never starts continuation` |
| 并发多实例 | 单请求串行执行 | 宿主按 `concurrency: 8` 起多实例；单实例内并发不在契约内 |

真实环境无法稳定复现上游异常（31 秒 close_notify 是概率性的，本次 41.5 秒未触发）。把「已真实验证」与「仅桩验证」分开记录，避免把降级或桩覆盖说成真实环境已验证。

## 产物

| 文件 | 大小 | SHA256 |
| --- | --- | --- |
| `dist/agent2api-wasm-halo-cursor-0.2.0.zip` | 216 KiB | 见下方说明（随重新打包变化） |
| `dist/halo-cursor.wasm` | 532 KiB | `7f4ee03bf89062902c4150db5c5db34654a57e23a585ce54a06d9602e1e62279`（恒定） |

构建来源记录在 `dist/agent2api-wasm-halo-cursor-0.2.0.zip.build-info`（含 `git_commit`、`worktree`、`wasm_sha256` 三行）。

> **关于可复现性**：`scripts/pack.sh` 用 `zip -X` 打包，但 zip 仍会记录各条目的文件修改时间，因此**每次重新打包 zip 的 SHA256 都会变化**，而 `halo-cursor.wasm` 的 SHA256 恒定。校验产物完整性时以 **wasm 哈希 + build-info 里的 `git_commit`** 为准；zip 哈希只用于校验某一次具体分发（`dist/` 被 `.gitignore` 忽略，产物本身不进版本库）。这是构建脚本的已知限制，未在本轮修改——改动 `pack.sh` 会让已发布产物的校验方式变化，超出本次整改范围，已列入「未解决问题」。

## 复现方式

```bash
./scripts/pack.sh          # 构建并打包
# 安装 dist/agent2api-wasm-halo-cursor-0.2.0.zip
./scripts/smoke-local.sh   # 真实短对话 + 至少 40 秒长流
```

## 用量窗口数的 A/B 复核（2 与 3 的差异已查清）

首次 A/B 冒烟时 0.1.13 报 `windows=2`、0.2.0 报 `windows=3`，怀疑是回归。复核结论：**不是回归，是上游数据瞬时波动**。

证据链：

1. `git diff 04e8fbb -- src/usage.rs` 显示 `parse()`、`push_percent_window()`、`on_demand_of()`、`sand_window()` 与 0.1.13 **逐字节相同**；阶段四只改了 `query()` 外层（加 `partial`/`failedSources`/`skippedSources` 三个字段）。
2. 窗口只由 `parse()` 里四处 `push_percent_window` 产生：`Cursor Models`（恒有）、`Other Models`（恒有）、`On-demand`（仅 `OnDemand::Fixed` 且 `limit_dollars > 0` 时）、Grok Bot（仅 `sand_window` 返回 Some 时）。`sandUsageLookup` 默认关闭只会让窗口**更少**，不可能更多。
3. 复测宿主 `/api/accounts/usage/snapshot`：halo-cursor 账号的 `usage.windows` 现为 2 项（`Cursor Models` 34.59%、`Other Models` 94.09%），`quotaSources` 同样 2 项，`raw.sandUsage: null`、`skippedSources: ["sandUsage"]`。
4. 该账号 `raw.hardLimit.noUsageBasedAllowed = true`，按 `src/usage.rs:212-213` 判定为 `OnDemand::Disabled`，因此 **On-demand 窗口本就不该出现**。

也就是说：2 是稳定值，3 是某次快照里 On-demand 分支短暂成立（上游 `hardLimit` 与 `spendLimitUsage` 之间存在最终一致性延迟）造成的瞬时结果。同一账号同一时段两次读取 `available` 几乎相同（34.594 vs 34.596）也印证是同一份上游数据的轻微变动，而非插件逻辑差异。

**结论**：用量链路在 0.2.0 与 0.1.13 之间无语义变化，无需修复。本报告后续以复测值 `windows=2` 为准。

## 最终安装验证（提交后重新构建的产物）

提交 `24f2133` 后在干净工作区重新打包（`worktree=clean`、`git_commit=24f2133ed6ab6a60489a7ff75945da8cce99005e`），装进宿主并跑第三次冒烟：

```
PROGRESS: 15.1s, 318 content deltas, 1129 chars
PROGRESS: 35.6s, 765 content deltas, 2948 chars
OK: plugin 0.2.0 ready
OK: /v1/models has 50 halo-cursor models; auto present
OK: models.refresh completed
OK: enabled halo-cursor account found
OK: usage available=34.59 windows=2 credits=True
OK: short cursor/auto chat, TTFT=2.66s, 1 content deltas
OK: cursor/auto long chat: 43.6s one stream, 1142 content deltas, 4409 chars
SMOKE PASS
```

三次 0.2.0 冒烟汇总：TTFT 2.80 / 2.42 / 2.66 s；长流 41.5 / 49.0 / 43.6 s，均为单条流、无断流、无提前收尾。用量稳定为 2 个窗口。

这证明**最终发布的产物本身**（而非仅开发中途的构建）在真实宿主 + 真实账号上可安装、可认证、可列模型、可查用量、可转发长短对话。

## 最终交付产物（HEAD = b8dfe18）

| 项 | 值 |
| --- | --- |
| git commit | `b8dfe18ac0ce2e1cd77f70f8b99eaf4db9683ef2` |
| worktree | `clean` |
| 包文件 | `dist/agent2api-wasm-halo-cursor-0.2.0.zip`（216 KiB，6 个条目） |
| zip SHA256 | `832b2565e512eb1271f27a317b2e50431c23ec8ced445423de01979af2a491cb` |
| wasm 文件 | `dist/halo-cursor.wasm`（532 KiB） |
| wasm SHA256 | `7f4ee03bf89062902c4150db5c5db34654a57e23a585ce54a06d9602e1e62279` |
| zip 内容 | `pack.json`、`wasm.json`、`halo-cursor.wasm`、`assets/logo.svg`、`assets/halo-cursor.svg` |
| 完整性 | `unzip -tq` 无错误 |

**校验建议**：以 `wasm_sha256` + `build-info` 里的 `git_commit` 为权威标识；zip 的 SHA256 会随重新打包时的文件时间戳变化，仅用于校验这一次具体分发。

## 交付产物的最终冒烟（HEAD = b8dfe18，即交付版本）

```
PROGRESS: 15.0s, 334 content deltas, 1242 chars
PROGRESS: 36.7s, 782 content deltas, 3117 chars
PROGRESS: 54.2s, 1212 content deltas, 4780 chars
OK: plugin 0.2.0 ready
OK: /v1/models has 50 halo-cursor models; auto present
OK: models.refresh completed
OK: enabled halo-cursor account found
OK: usage available=34.58833333333334 windows=2 credits=True
OK: short cursor/auto chat, TTFT=1.90s, 1 content deltas
OK: cursor/auto long chat: 46.8s one stream, 1212 content deltas, 4780 chars
SMOKE PASS
```

四次 0.2.0 冒烟汇总：TTFT 2.80 / 2.42 / 2.66 / **1.90** s；长流 41.5 / 49.0 / 43.6 / **46.8** s，全部为单条流、无断流、无提前收尾；用量稳定 2 窗口。

交付产物本身（`git_commit=b8dfe18`、`worktree=clean`）已在真实宿主 + 真实账号上完成安装、认证、模型列举、目录刷新、用量查询、短对话与 46.8 秒长流转发。

## 发版记录（v0.2.0）

| 项 | 值 |
| --- | --- |
| 推送 | `git push origin main` → `04e8fbb..dec30dd` |
| 标签 | `git tag -a v0.2.0 -m "Halo Cursor 0.2.0"`，已推送 |
| CI 运行 | Check `46855350670`（main push）、release `46855366486`（tag push），均 `success` |
| Release 页 | https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.0 |
| 状态 | 非 draft、非 prerelease |

### 发布产物（GitHub 下载实测）

| 文件 | 大小 | 校验 |
| --- | --- | --- |
| `agent2api-wasm-halo-cursor-0.2.0.zip` | 222 079 B | SHA256 `8ed546595d4210c4f1a62c1107dc03042a48db696facd80ec5cdf73cf978277a`，`shasum -c` 通过 |
| `agent2api-wasm-halo-cursor-0.2.0.zip.sha256` | 103 B | — |
| `agent2api-wasm-halo-cursor-0.2.0.zip.build-info` | 144 B | `git_commit=dec30dd`、`worktree=clean` |

zip 内容 6 项（`pack.json`、`wasm.json`、`halo-cursor.wasm`、`assets/`、`assets/logo.svg`、`assets/halo-cursor.svg`），`unzip -tq` 无错误。

### 跨平台构建差异（如实记录）

| 构建环境 | wasm SHA256 |
| --- | --- |
| 本地 macOS（rustc 1.100.0 aarch64-apple-darwin） | `7f4ee03bf89062902c4150db5c5db34654a57e23a585ce54a06d9602e1e62279` |
| CI ubuntu-latest（GitHub Actions） | `bbd116150dffab542698de9245777e21828d8e91c7e9c83e2d80e1cb9d79604a` |

两者**不是同一份字节**，因为 Rust 的 wasm32 后端在 aarch64-darwin 与 x86_64-linux 上产生的代码不完全相同（构建路径、LLVM 版本与目标三元组差异）。这不影响功能：两个产物都通过同一套 59 单测 + 44 集成测试，且都已在本机宿主实测通过。

**结论**：Release 上的产物以 `build-info` 里的 `git_commit` 与 `.sha256` 为准，跨平台哈希不要求一致。本报告前面记录的本机哈希对应本地构建，与 Release 产物哈希不同属预期。

### Release 产物实测

从 GitHub 下载的 `agent2api-wasm-halo-cursor-0.2.0.zip`（CI 构建，wasm 哈希 `bbd1161…`）装进本机宿主后冒烟：

```
PROGRESS: 15.0s, 281 content deltas, 1010 chars
PROGRESS: 30.1s, 725 content deltas, 2764 chars
PROGRESS: 45.1s, 966 content deltas, 3715 chars
OK: plugin 0.2.0 ready
OK: /v1/models has 50 halo-cursor models; auto present
OK: models.refresh completed
OK: enabled halo-cursor account found
OK: usage available=34.58583333333334 windows=2 credits=True
OK: short cursor/auto chat, TTFT=2.74s, 1 content deltas
OK: cursor/auto long chat: 46.7s one stream, 1233 content deltas, 4640 chars
SMOKE PASS
```

**发布的产物本身**（而非本地构建）已验证：可安装、可认证、可列模型、可查用量、可转发短对话与 46.7 秒长流。跨平台哈希差异不影响功能。

## 0.2.1 实测记录（2026-12-02 18:30–18:33）

装 0.2.1 到本机宿主（`POST /api/plugins/install` 返回 200，落盘 `~/.agent2api/plugins/agent2api-wasm-halo-cursor/0.2.1/`，`pack.json` 的 version 为 `0.2.1`）后运行 `./scripts/smoke-local.sh`：

```
PROGRESS: 15.0s, 249 content deltas, 921 chars
PROGRESS: 30.0s, 691 content deltas, 2747 chars
PROGRESS: 45.4s, 692 content deltas, 2748 chars
OK: plugin 0.2.1 ready
OK: /v1/models has 50 halo-cursor models; auto present
OK: models.refresh completed
OK: enabled halo-cursor account found
OK: usage available=34.483333333333334 windows=2 credits=True
OK: short cursor/auto chat, TTFT=2.61s, 1 content deltas
OK: cursor/auto long chat: 47.4s one stream, 990 content deltas, 4223 chars
SMOKE PASS
```

### classify 契约修复的验证程度（如实记录）

- **可验证的部分**：`classify` 的返回信封已由两层测试锁定 —— Rust 单测 `classification_envelope_matches_the_host_types` 断言 `upstream_code`/`reset_at` 只为整数或 `null`；WASM 集成测试 `classify returns the host envelope types, never a string code` 走真实 ABI 导出调用同一方法。宿主二进制内 `struct RawClassification with 5 elements`、字段名 `upstreamCoderesetAtcredentialScoperetryAfterSecs`、以及宿主内置参考实现里的 `upstream_code: typeof code === "number" ? code : null` 共同确认契约。
- **无法按需复现的部分**：那次 502 由真实上游错误触发（`row_id=8059`，`cursor/auto`，135 552 ms）。上游错误是概率性的，本地无法稳定制造；尝试用非法工具名等构造上游 400 时，上游直接忽略并正常返回 200，不进入错误分类路径。
- **可观测的旁证**：装 0.2.1 后宿主 `requests` 表新增若干 200 记录；全表 `error like '%分类%'` 仍只有两条历史记录（`8059` halo-cursor、`6942` halo-codex），均为修复前产生，安装后无新增。

### 发布记录（v0.2.1）

- 提交 `28021ba`，tag `v0.2.1`；CI：Check `46862287650` success、release `46862294721` success。
- Release https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.1 ：非 draft、非 prerelease。
- 资产：`agent2api-wasm-halo-cursor-0.2.1.zip` 222 231 B（`shasum -c` 通过、`unzip -tq` 无错、6 个条目）、`.zip.sha256` 103 B、`.zip.build-info` 144 B（`git_commit=28021ba13b00c239f4b36d933b43ff4d1df6f12c`、`worktree=clean`、`wasm_sha256=9c538d06e3237c282db41d8790c819e103278c94628175de8605c13bd79e55d5`）。
- 本机同一提交的构建 wasm 哈希为 `5b6b38c6…`，与 CI 的 `9c538d06…` 不同，原因同 0.2.0 记录的跨平台代码生成差异；zip 可复现性指**同平台同提交**两次打包一致。
- 把**下载的 Release 包**装进本机宿主（HTTP 200，`pack.json` version 0.2.1）后冒烟：

```
PROGRESS: 45.1s, 864 content deltas, 3300 chars
OK: plugin 0.2.1 ready
OK: /v1/models has 50 halo-cursor models; auto present
OK: models.refresh completed
OK: enabled halo-cursor account found
OK: usage available=34.48166666666667 windows=2 credits=True
OK: short cursor/auto chat, TTFT=2.88s, 1 content deltas
OK: cursor/auto long chat: 46.6s one stream, 1225 content deltas, 4551 chars
SMOKE PASS
```

## 0.2.2 实测记录（2026-12-02 20:05–20:45）

0.2.2 的真实环境证据分散在四个脚本里，下表是每一次运行的结论。全部走真实宿主 `http://127.0.0.1:3065` + 真实账号 + `cursor/auto`。

| 脚本 | 规模 | 结果 | 关键数字 |
| --- | --- | --- | --- |
| `scripts/tool-call-test.mjs` | 12 个工具用例 | 11 通过 / 0 失败 / 1 跳过 | 单工具 7.7 s 成功；双工具 `calls=2`；大参数 1 775 字符不截断；取消后仍可用 |
| `scripts/client-check.sh`（OpenCode v2.1.4） | 10 个任务 | **10/10 通过** | 长文 4 975 字节；`fib.js` 打印 20 行；多文件 `node main.js` 输出 5；失败测试修复后转绿；同会话第二轮工具调用；取消后可用 |
| `scripts/concurrency-test.mjs` | 1/2/4/8 并发 + 8 并发用量查询 | 全部通过 | 每条请求 1 个诊断记录、requestId 全唯一；首字节 p50 2 956 ms / p95 3 519 ms |
| `scripts/stability-test.mjs` | 100 短 + 20 并发 + 20 长（140 次） | 138/140（98.6%） | 长请求 49 次上游请求、2 次续接预算耗尽（如实失败）；TTFT p50 2 142 ms；资源上限命中 0 |
| `scripts/stability-test.mjs`（对照） | 上限 5，7 次 | 7/7（100%） | 4 个长回复共 4 次续接全部修复 |
| `scripts/smoke-local.sh`（0.2.2 产物） | 原生 20 s + 续接段 | SMOKE PASS | 原生 23.3 s 单连接 `end_frame`（attempts=1/continues=0/宿主 attempts=1）；续接段 4 次上游请求、3 次续接、5 118 字符 `end_frame` |

原生 40/60/120/300 s 四个目标在 0.2.1 构建上的实测（全部 30.0 s 被上游切断）见 `docs/11` 第五节；该结论对 0.2.2 同样成立，因为差异不在插件侧。

### 打包与安装（0.2.2）

- `./scripts/pack.sh` 连续两次产出一致：`8a2fee79…`（同提交、同平台），换上 clean 的 build-info 后为 `2e5340322e765f745f5c3c43780cd4fe4f0e76def8422a483b901a29ae2d036d`；zip 内 wasm 与 `target/wasm32-unknown-unknown/release/agent2api_halo_cursor.wasm` 同为 `c6aa4a29c223bc5d11e19f0ebdeca25f36df75a8f9f47dc240db4c4b260d6f51`。
- 安装到本机宿主返回 200，落盘 `~/.agent2api/plugins/agent2api-wasm-halo-cursor/0.2.2/`。

### 发布记录（v0.2.2）

- 提交 `8958ac1`，tag `v0.2.2`；CI：Check `46884020582` success、release `46884038477` success。
- Release https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.2 ：非 draft、非 prerelease，创建于 `2026-12-02T12:43:46Z`。
- 资产：`agent2api-wasm-halo-cursor-0.2.2.zip` 225 762 B（sha256 `9cf6a8accfb788e92bd71bac3077ccc79f5a244df9058be668a6144d6d55b4e0`，`shasum -c` 通过、`unzip -tq` 无错）、`.zip.sha256` 103 B、`.zip.build-info` 144 B（`git_commit=8958ac10f5ac753c8214b1b4d87cdf09f35daa59`、`worktree=clean`、`wasm_sha256=aceb52e8911a18a1b1b940ad344e212988763bbfb14f3496b241db5dd04334d3`）。
- 把**下载的 Release 包**装进本机宿主（HTTP 200）后冒烟：原生 20 s 目标在 24.7 s 被上游切断（`transport_cut`，插件 attempts=1、continues=0、宿主 attempts=1），续接段由 2 次续接修复到 `end_frame`（5 612 字符、attempts=3）。脚本因此以退出码 3 报告「原生单连接长流未验证」，其余检查全部通过——这与 `docs/11` 第五节记录的第三方 30 秒连接寿命一致，不是该产物的缺陷。

## 0.2.3 实测记录（2026-12-03 10:20–11:52）

本轮所有数字都来自真实宿主、真实账号、`cursor/auto`（除多模型矩阵与推理强度用例）发出的真实请求。

| 套件 | 规模 | 结果 |
| --- | --- | --- |
| `scripts/output-integrity.mjs` | 6 个结构校验用例 | **6/6**，其中 Markdown 用例用了 2 次续接仍通过 |
| `scripts/recovery-matrix.mjs` 短任务 | 5 档 × 4 任务 × 3 次 = 60 次 | cap 0：11/12（article 3 次里 1 次不可恢复）；cap 1/2/3/5：12/12 |
| `scripts/recovery-matrix.mjs` 长文（4 500 字） | 5 档 × 2 次 | 0/2 全档失败：当时本机出口 30 秒回收连接（C-11），无法产出该长度；网络恢复后 3/3 一次生成内完成 |
| `scripts/recovery-matrix.mjs` 中长文（2 600 字） | 4 档 × 3 次 = 12 次 | cap 0/1 各 0/3；**cap 2 3/3**；cap 3 3/3 但多消耗 |
| `scripts/model-matrix.mjs` | 7 批、17 个模型/配置 | 74/74 通过（含 GPT 家族、Claude、Gemini、Grok、GLM、Kimi、推理强度、Max Mode） |
| `scripts/tool-call-test.mjs` | 12 用例 | 11 通过 / 0 失败 / 1 跳过 |
| `scripts/client-check.sh`（OpenCode v2.1.4） | 10 个编程任务 | **10/10** |
| `scripts/stability-test.mjs` | 20 短 + 4 并发 + 8 长 = 32 次 | 31/32（96.9%），断流 9 次、续接修复 88% |
| `scripts/version-probe.mjs` | 3 个 `x-cursor-client-version` × 2 次 | 全部在 30.07–30.12 秒被切断 |
| 慢推理探针 | 1 次（`claude-opus-5-5` + `reasoning_effort=max`） | 答案正确，`attempts=1`、无切断 |
| `./scripts/smoke-local.sh` | 原生 40 秒 + 续接 1 段 | 原生如实报 UNMET（30.0 秒被切断）；续接段 `attempts=3/continues=2` 修复到 `end_frame` |

### 关键结论（与 0.2.2 的差别）

1. **默认续接上限 2 现在有数据依据**：2 600 字任务在 cap 0/1 上三次全部失败、在 cap 2 上三次全部完成，
   cap 3 同样完成但上游请求从 7 次涨到 9 次、端到端 p50 从 60.2 秒涨到 77.0 秒。
2. **跨增量重复已被真正拦住**：去重过滤器在有界窗口内跨 delta 匹配，`resumeDroppedBytes` 上报实际删除字节，
   集成测试断言「合法短重复不被删」「超过窗口的内容宁可多输出」。
3. **断流统计口径修正**：同一规模下 0.2.2 报「切断 2 次」，0.2.3 按 attempt 报「切断 9 次」——被续接修好的切断此前从未被计入。
4. **GPT 家族的工具结果回传修好了**：N-10 之前上游工具 id 里的换行被替换成 `__`，回传后上游匹配不到结果；
   修复后 gpt-5.1/5.4/5.5/5.6-sol 的多轮工具任务全部通过。
5. **原生长流问题定性完成**：三个 `clientVersion` 都在 30 秒左右被切断，说明寿命与插件声明版本无关；
   官方客户端对照因非交互认证不可用、宿主凭据加密而无法进行（C-12、C-13），已如实记录。

### 打包与安装（0.2.3）

- `./scripts/pack.sh` 产出 `dist/agent2api-wasm-halo-cursor-0.2.3.zip` 232 836 B（sha256 `b4573cd0640683a22a5918743b82e4f4ecfbc62207374af4a906343df56b2e0d`）；
  `target/wasm32-unknown-unknown/release/agent2api_halo_cursor.wasm`、`dist/halo-cursor.wasm` 与 zip 内 wasm 三者同哈希 `00be8bfcbe3174cf3afd43645127397bbfce07233f3dd0c3a48d74fba1ea4eba`；zip 内 `pack.json` 的 `version` 为 `0.2.3`。
- 安装到本机宿主返回 200，落盘 `~/.agent2api/plugins/agent2api-wasm-halo-cursor/0.2.3/`。

### 发布记录（v0.2.3）

- 提交 `a1b232e`，tag `v0.2.3` → `0f03a70`；CI：Check `47031295704` success、release `47031426287` success。
- Release https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.3 ：非 draft、非 prerelease，创建于 `2026-12-03T03:56:02Z`。
- 资产：`agent2api-wasm-halo-cursor-0.2.3.zip` 233 294 B（sha256 `888ce728a2b64c981fb6031b57b313c9e70f6faed8cf0c88ab40cbe391206f4e`，`shasum -a 256 -c` 通过、`unzip -tq` 无错、6 个条目）、`.zip.sha256` 103 B、`.zip.build-info` 144 B（`git_commit=a1b232e351e16363fd98549dbc59f7b33e11ee10`、`worktree=clean`、`wasm_sha256=667ffc045eddab1202f8182c60b8d91233c1933022f58df64aaf27fb894a52a3`）。
- 跨平台构建差异（同 0.2.0/0.2.1 结论）：本机 aarch64-darwin 构建的 wasm 为 `00be8bfc…`、zip 为 `b4573cd0…`，CI 的 x86_64-linux 构建为 `667ffc04…`；校验以 `.build-info` 的 `git_commit` + `.zip.sha256` 为准，不跨平台比对 wasm 哈希。
- 把**下载的 Release 包**装进本机宿主（HTTP 200）后冒烟：原生 40 秒目标在输出 23.9 秒后被上游切断（`transport_cut`，插件 attempts=1、continues=0、宿主 attempts=1，非插件超时）；续接段由 2 次续接修复到 `end_frame`（1 530 增量、5 956 字符、plugin attempts=3/continues=2、66.9 秒）。脚本以退出码 3 报告「原生单连接长流未验证」，其余检查全部通过——与 `docs/13` C-11 记录的第三方 30 秒连接寿命一致，不是该产物的缺陷。

## 0.2.4 实测记录（2026-12-04 08:47–09:00）

插件 0.2.4 用宿主自己的安装接口装入（`POST /api/plugins/install`，body `{"packB64": "<zip 的 base64>"}`），没有用文件覆盖的方式手工替换。安装后 `/api/plugins` 显示 `version=0.2.4`、`startup.phase=ready`、启动耗时 11 ms。

| 项 | 值 |
| --- | --- |
| 宿主 | Agent2API，`http://127.0.0.1:3065` |
| 插件 | `agent2api-wasm-halo-cursor` 0.2.4（`dist/agent2api-wasm-halo-cursor-0.2.4.zip`，231 KB） |
| 模型 | `cursor/auto`（宿主可列 52 个 halo-cursor 模型） |
| 账号 | 1 个已启用 `halo-cursor` 账号，`usage available=34.22 windows=2 credits=True` |
| 区间请求数 | 71 次 halo-cursor 请求：67 × 200、1 × 408（用户取消）、3 × 400（本轮新增的显式拒绝） |

### 冒烟（`./scripts/smoke-local.sh`）

- `plugin 0.2.4 ready`、`/v1/models` 含 52 个 halo-cursor 模型且 `auto` 存在、`models.refresh` 完成、账号可用、用量可读。
- 短对话 TTFT 1.91 s，宿主未重试；线上诊断 `attempts=1 continues=0 endReason='end_frame'`。
- **原生长流四项（40/60/120/300 s）全部 UNMET**：上游分别在 20.6/16.6/2.2/11.9 s 先关连接（`endReason='transport_cut'`，插件 `attempts=1 continues=0`，无插件侧超时）。这是 C-11（上游每条连接约 30 s 寿命）的既有事实，冒烟如实报「未达成」，不是本轮回归。
- **续接段通过**：一次真实切断由 3 次生成级续接修复，长 5 672 字符，`endReason='end_frame'`、`partial=False`。

### 真实工具调用（`node scripts/tool-call-test.mjs`）

11 通过 / 0 失败 / 1 跳过（跳过项需要在批内注入切断，由 `tests/forward-wasm.mjs` 确定性覆盖）。覆盖：单个调用、同回合两个调用 id 不冲突、工具结果回填、第二轮、含中文/换行/引号的参数、大参数不截断、正文与调用并存、失败结果、未声明工具不臆造、结果按 id 配对、取消后仍可用。

### 真实客户端任务（`bash scripts/client-check.sh`，OpenCode v2.1.4，隔离目录）

10/10 通过：普通提问、长文、长代码、新建文件、修改文件、多文件改动、运行测试并读结果、按失败测试继续修复、同一会话第二轮工具调用、用户取消后仍可用。全部按磁盘上的结果判定，不看 HTTP 状态码。

### 输出完整性（`node scripts/output-integrity.mjs`）

6/6：编号序列 40 行连续、标记长文（3 150 字符跨标记，2 次 attempt、1 次续接）、可执行代码 33 行可解析、Markdown（6 409 字符、13 标题、2 代码块、1 次续接）、多语言标记顺序正确无重复、Python 括号平衡。

### §5 参数策略的真实上游验证

| 请求 | 结果 |
| --- | --- |
| `stop: ["3"]` + 「输出 1 到 5，每行一个」 | content `"1\\n2\\n"`、`finish_reason="stop"`、**不含 4/5** —— 输出侧确实被截断 |
| `n: 2` | 400 `cursor_request_invalid`，消息说明每次生成只返回 1 个 choice |
| `logprobs: true` | 400 `cursor_request_invalid`，消息说明上游不返回 token 概率 |
| `response_format.json_schema.strict: true` | 400 `cursor_request_invalid` |
| `response_format: {"type":"json_object"}` | **200**，正常返回 JSON，说明拒绝范围没有扩大 |

宿主会在插件错误消息前加上 `Cursor 上游请求失败：` 前缀（宿主生成，非插件文案），因此本地参数校验的 400 也会带这个词，属可读性瑕疵，不影响状态码与错误码。

### DSH 客户端

- 历史证据：`requests` 表中 `client=deepseek-harness` 且 `provider=halo-cursor` 共 **227 次**，最近一次 2026-12-03 13:59，说明 DSH GUI → 宿主 → 本插件的链路本身可用。
- **0.2.4 下的 DSH 桌面任务未在本次自动化里跑**：本机没有可脚本化的 `dsh` 命令行（`app.asar` 内无 CLI 入口），桌面 GUI 需要在模型选择器里人工切换。如实标为待人工验证，不用 OpenCode 的结果代替 DSH。
  人工验证只需一步：在 DSH 模型选择器里选 `agent2api/cursor/auto` 跑任意一次带工具的任务，再查 `requests` 表里 `client=deepseek-harness, provider=halo-cursor` 的新记录。
- **0.2.6 补充（2026-12-07）**：用 DSH 子代理在隔离工程跑「多文件读取 → 代码修改 → 执行测试 → 按失败修复」链路两次：
  - `/private/tmp/dsh-accept2`（初始 2 tests pass）：读四文件 → 在 `src/jsonlite.py` 新增 `to_query(pairs)`（key 升序、`urllib.parse.quote` 编码值、空 dict 返回 `""`）→ 补 3 个测试 → pytest **5 passed** → `to_query({'b':'2','a':'x y'})` 得 `a=x%20y&b=2`；磁盘内容已核验。该次经 `relay/gpt-5.6-sol-1m`，宿主 `requests` 记录 **`provider=halo-cursor`** → 有效 DSH 证据。
  - `/private/tmp/dsh-accept`（同类任务，新增 `stdev` 并补测试，pytest 4 passed）：该次实际落到 **workbuddy** 渠道，**不算本插件证据**。
  - **判定纪律**：DSH 验收是否有效必须先查宿主 `requests` 的 `provider` 字段，不能只看模型名——`relay/kimi-k3-1m` 进 trae、`relay/deepseek-v4.1-flash-1m` 有 66 次进 halo-cursor 但 36 次进 trae。
  - 仍未在桌面端人工验收：长上下文会话、用户取消、多轮任务。


## 0.2.4 发布记录（2026-12-04 09:04）

| 项 | 值 |
| --- | --- |
| tag | `v0.2.4`（annotated，指向 `58b3144`） |
| Release | https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.4 |
| 安装包 | `agent2api-wasm-halo-cursor-0.2.4.zip`，236 863 B |
| SHA256 | `6a55188c9696012638868a258443b87535a0276ab272c0250037a245d0594eca` |
| build-info | `git_commit=58b3144573f150f406523a0ec31bf7ad5f3ab690`、`worktree=clean`、`wasm_sha256=2b9ca68c423b4ea97fe948ae3bc6c8c008bbb18eaf05cbf0e9ee76f44720e632` |

产物核验：从 Release 下载的 zip 与本地打包字节一致（同一 SHA256），包内 6 个文件（`halo-cursor.wasm` 583 053 B、`pack.json`、`wasm.json`、`assets/` 两个图标、目录项）。安装到宿主后 `/api/plugins` 显示 `version=0.2.4`、`startup.phase=ready`。

**CI 说明**：本次 push（`58b3144`）与 tag（`v0.2.4`）未触发 GitHub Actions —— 当时 GitHub 状态页报「Partially Degraded Service」，仓库侧 workflows 均为 `active`、权限 `enabled=true`，refs 已确认在远端（`git ls-remote` 可读到 `v0.2.4`），属平台侧未投递事件。因此发布由本地 `./scripts/pack.sh` + `gh release create` 完成。等 Actions 恢复后，`.github/workflows/release.yml` 会发现该 tag 的 Release 已存在且三个资产齐全，按既有逻辑跳过发布（不会产生重复资产）。

**CI 补验（0.2.5 期间核对，2026-12-04 09:44）**：GitHub Actions 恢复后补投了 v0.2.4 的事件，`release` workflow（run `47241418533`）实际执行完成，结论 `success`：

| job | 步骤 | 结论 |
| --- | --- | --- |
| `check / test` | fmt、clippy（host + wasm32）、`cargo test`、`./scripts/pack.sh`、`node --test tests/forward-wasm.mjs`、包元数据校验 | 全部 `success` |
| `release` | `Check release` | `success` |
| `release` | `Pack`、`Publish GitHub Release` | `skipped` —— 检测到 Release 已存在且 ZIP / `.sha256` / `.build-info` 三资产齐全 |

即：手工发布没有留下需要清理的重复资产，幂等守卫按设计生效；「远程 CI 未验证」这一项在 0.2.5 关闭。

## 0.2.5 实测记录（2026-12-04 09:36–09:47）

宿主 `http://127.0.0.1:3065`，插件 `agent2api-wasm-halo-cursor` **0.2.5**（`startup.phase=ready`，attempt 9，loading 3 ms / registering 15 ms），账号与模型同前。

### 冒烟（`./scripts/smoke-local.sh`）

| 项 | 结果 |
| --- | --- |
| 插件版本与就绪 | `OK: plugin 0.2.5 ready` |
| 模型目录 | 52 个 halo-cursor 模型，`auto` 在列 |
| `models.refresh` | 完成 |
| 账号 | 找到启用的 halo-cursor 账号 |
| 用量 | `available=33.95`、2 个窗口、credits 可用 |
| 短对话 | TTFT 2.06 s，1 个增量，**无宿主侧重试**，`attempts=1 continues=0 endReason=end_frame` |
| 生成级续接 | 客户端跨度 68.6 s、1 529 增量、5 794 字符；插件 `attempts=3 continues=2`，`endReason=end_frame`，`partial=False` |
| 设置还原 | `maxStreamContinues` 用后还原为 2 |

原生单连接长流段（40/60/120/300 s）本次按 `HALO_CURSOR_NATIVE_DURATIONS=""` 跳过，脚本如实打印 `WARN: ... the single-connection claim is NOT covered by this run`；该项仍是 C-11 的既有事实，不因本轮修复改变。

### 真实工具调用（`node scripts/tool-call-test.mjs`）

11 通过 / 0 失败 / 1 跳过，与 0.2.4 一致：单调用完整、两个调用 id 不冲突、工具结果回合、第二轮调用、中文与换行参数、大参数不截断（1 775 字符）、正文与调用同帧、失败结果不破坏回合、未声明工具不臆造、结果按 id 匹配、取消后仍可用。

### 输出完整性（`node scripts/output-integrity.mjs`）

6/6：编号 40 行连续、标记长文 2 942 字符（下限 1 200）、可执行代码 26 行可解析、Markdown 5 168 字符（2 代码块 / 12 标题）、多语言 4 标记顺序正确无重复、Python 55 行括号平衡。本轮 6 个用例都是单次 attempt 完成（`continues=0`），未触发续接。

### stop 参数专项（真实宿主）

| 请求 | 结果 |
| --- | --- |
| `stop: ["10"]`，要求「1 到 30，每行一个」 | 流式：content 截止 `"1\\n2\\n…9\\n"`（18 字符）、`finish_reason=stop`、结束帧恰好 1 个、`[DONE]` 恰好 1 个，**不含 `10`** |
| 同一请求不带 `stop` | 80 字符，正常输出到 30 |
| 17 个标记 | 400 `cursor_request_invalid`，消息「最多支持 16 个 stop 停止序列，本次请求给了 17 个」 |
| 单个 257 字节标记 | 400，「单个 stop 停止序列最长 256 字节，本次请求最长的一条为 257 字节」 |
| 16 × 128 字节标记 | 400，「累计最长 1024 字节，本次请求共 2816 字节」 |
| `stop: [7, "END"]` | 400，「数组中的非字符串元素无法作为停止序列」 |
| `stop: {"a": 1}` | 400，「其他类型无法作为停止序列」 |

注意：宿主会在插件错误消息前加 `Cursor 上游请求失败：` 前缀（宿主生成），因此本地校验的 400 也带这个词；状态码与错误码不受影响。

### 取消与结束帧

由 `tests/forward-wasm.mjs` 的两个新用例确定性覆盖（真实上游无法按需在指定时刻注入取消）：宿主写 499 与上游读 499 两种形态都不交付扣留正文、不发结束帧；失败路径交付扣留的尾字节；命中停止序列只收尾一次且不续接。

## 0.2.5 发布记录（2026-12-04 09:52–09:57）

| 项 | 值 |
| --- | --- |
| tag | `v0.2.5`（annotated，指向 `2236e95`） |
| 提交 | `544c1ae` 修复五类边界缺陷，`2236e95` 记录文档 |
| Release | https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.5 |
| 发布方式 | **由远程 CI 自动完成**（0.2.4 是本地手工发布，因为当时 GitHub 未投递事件） |
| CI run | `47247205634`（release，push tag）：`check / test` 54 s + `release` 33 s，全部 success |
| 发布产物 ZIP | `agent2api-wasm-halo-cursor-0.2.5.zip`，239 223 B，SHA256 `215979a243ffe24c9661120d682bfeff6b3db1dd51e86693b64aeb2ed9b742ef` |
| build-info | `git_commit=2236e950…`、`worktree=clean`、`wasm_sha256=e55465ab…` |

### 本地构建与 CI 构建的哈希差异

本地 `./scripts/pack.sh` 产物 SHA256 为 `5076f8cc…`（238 335 B，`wasm_sha256=18e815d0…`），与 CI 产物的 `215979a2…` 不同。原因是两者在不同主机上编译：本地是 `aarch64-apple-darwin`，CI 是 `x86_64-unknown-linux`，`scripts/pack.sh:35-38` 的注释已写明「跨平台哈希仍会不同，因为 wasm 字节本身在不同 toolchain target 之间就有差异」。**已发布的包以 CI 产物为准**，它自身的 `.sha256` 与 ZIP 一致（下载回来重算相符）。

### 已发布产物的实机验证

从 Release 下载 ZIP 后重新安装到宿主（`POST /api/plugins/install`，`packB64` + `fileName`），再跑完整验证，确认发布出去的那份二进制本身可用，而不是只验证本地构建：

| 验证 | 结果 |
| --- | --- |
| 安装 | 200，`/api/plugins` 显示 `version=0.2.5`、`startup.phase=ready`（attempt 11） |
| 冒烟 `smoke-local.sh` | **SMOKE PASS**：52 模型含 auto、usage 可用、短对话 TTFT 2.80 s 且 `attempts=1`、续接段 58.1 s / 1 308 增量 / 4 870 字符、`attempts=3 continues=2`、`endReason=end_frame`、心跳 12 次 |
| 真实工具调用 | 11 通过 / 0 失败 / 1 跳过（跳过项需注入批内断流，由集成测试覆盖） |
| stop 截断 | 拼接所有 `delta.content` 得 `"1\n2\n…9\n"`（18 字符），不含 `10`，`finish_reason=stop`，`[DONE]` 恰好 1 个 |
| stop 上限拒绝 | 17 个标记 → 400「最多支持 16 个」；`[7, "END"]` → 400「数组中的非字符串元素无法作为停止序列」 |

### 结论

0.2.5 的五类修复在**发布出去的 CI 构建**上复验通过；远程 CI 从构建、单测、集成测试到发布一条龙走完，0.2.4 遗留的「远程 CI 未验证」不再存在。

## 0.2.6 实测记录（2026-12-07）

### 网络前提（与 0.2.5 最大的不同）

0.2.5 的实测全部在**故障网络**下完成：本机出口对「客户端→服务端应用层上行静默约 30 秒」的连接执行回收（C-11）。
网络修复后同一批探针复测：h1 SSE 零上行存活 300.12/300.11/300.01 s、`api2.cursor.sh` h2 无 PING 存活 300.50/300.52/300.52 s，
30 秒回收**不再出现**。因此本节的所有数字都应在「正常网络」前提下阅读，不能与 0.2.5 的数字直接相减。

### 原生单连接长流验收（`bash scripts/native-acceptance.sh`）

`maxStreamContinues` 临时设 0，模型 `claude-opus-5-5`，每档 3 次。判定要求同时满足：插件 `attempts=1`、`continues=0`、
宿主 `attempts=1`、`endReason=end_frame`、`partial=false`、输出完整、上游响应流实际持续达到目标时长。

| 目标 | 结果 | 单连接 attemptMs（3 次） | 正文跨度 | 字符数 |
| --- | --- | --- | --- | --- |
| 40 s | 3/3 PASS | 64 195 / 68 821 / 75 758 ms | 58.2 / 61.1 / 69.8 s | 7 471 / 8 254 / 8 872 |
| 60 s | 3/3 PASS | 76 642 / 89 537 / 80 111 ms | 70.9 / 81.8 / 69.9 s | 11 254 / 11 242 / 9 811 |
| 120 s | 3/3 PASS | 148 364 / 172 337 / 145 607 ms | 133.6 / 156.6 / 138.2 s | 20 341 / 20 577 / 19 344 |
| 300 s | 3/3 PASS | 308 367 / 443 808 / 388 097 ms | 287.2 / 433.2 / 373.2 s | 46 384 / 66 018 / 57 452 |
| 4500 字任务 | 3/3 PASS | 123 098 / 102 027 / 98 226 ms | 110.4 / 80.1 / 76.3 s | 8 086 / 6 096 / 5 704 |

全部 `status=200`、`finish=stop`、`partial=false`、`continues=0`、宿主 `attempts=1`。
脚本结尾输出 `NATIVE ACCEPTANCE PASS`。**4500 字任务此前在续接上限 0/1/2/3/5 下都完不成，现在一次上游生成即可完成。**

修复 N-16 后同脚本重跑（`results/native-acceptance-20261207-1618.log`，模型与参数同前）**15/15 PASS**：
40 s `60 117 / 64 228 / 61 258 ms`、60 s `87 226 / 87 346 / 111 372 ms`、120 s `243 759 / 193 312 / 171 417 ms`、
300 s `339 798 / 339 433 / 352 366 ms`、4500 字任务 `92 236 / 106 666 / 107 920 ms`；每次均 `pluginAttempts=1`、`continues=0`、
`hostAttempts=1`、`endReason=end_frame`、`partial=False`、`status=200`、`finish=stop`。`maxStreamContinues` 由脚本自动恢复为 2。

注意：这里的「通过」指**上游响应流持续达到目标时长且生成完整结束**，不是「客户端等够了时间」。
模型提前自然结束的样本会被判为 `EARLY`（未覆盖目标时长），既不算通过也不算断流失败。

### 工具批次误判修复（N-16）的实机验证

| 验证 | 修复前 | 修复后 |
| --- | --- | --- |
| `an undeclared tool is never invented`（`claude-sonnet-4-5`） | `partial=true`、`code=cursor_tool_batch_incomplete`、`finish=null` | `finish=stop`、`chars=19`、`partial=false` |
| 工具调用套件 | 10 passed / 1 failed / 1 skipped | **11 passed / 0 failed / 1 skipped** |
| 输出完整性 | 6/6 | 6/6（`INTEGRITY PASS`） |
| 多模型矩阵 | 36/36 | 36/36（`MODEL MATRIX PASS`） |

### 打包与安装

`bash scripts/pack.sh` → `dist/agent2api-wasm-halo-cursor-0.2.6.zip`（233K，内含 `halo-cursor.wasm` 586 641 B、`pack.json`、`wasm.json`、`assets/`）。
`POST /api/plugins/install`（`packB64` + `fileName`）装入宿主后 `/api/plugins` 显示 `version=0.2.6`、`enabled=true`、`host.ready=true`。
本地打包不含 `.build-info`（由 CI 生成），跨平台 wasm 哈希差异见 0.2.5 一节的说明。

## 0.2.6 发布记录（2026-12-07 17:17–17:22）

| 项 | 值 |
| --- | --- |
| tag | `v0.2.6`（annotated，指向 `d5354af9295b2e13c514273624a3938f62696362`） |
| 发布方式 | 推送 tag 后由 GitHub Actions `release` 工作流自动发布（run 47788375385，check 与 release 两段均 success） |
| Release | https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.6 |
| 资产 | `agent2api-wasm-halo-cursor-0.2.6.zip` 239 440 B、`.zip.sha256` 103 B、`.zip.build-info` 144 B |
| ZIP SHA256 | `70fa44ca4546b0e9cc17f6920868d1d2dcee4ae64f16bcd276f8ad3febd44259`（`shasum -a 256 -c` 通过） |
| build-info | `git_commit=d5354af9…`、`worktree=clean`、`wasm_sha256=10c541fdfe088a9570440bbfab32a133f517126bfeba954714f02c570983369c` |
| 包内条目 | 6 项：`assets/`、`assets/halo-cursor.svg`、`assets/logo.svg`、`halo-cursor.wasm` 588 056 B、`pack.json` 482 B、`wasm.json` 433 B |

**本地与 CI 产物的 wasm 哈希不同属预期**：本地为 aarch64-apple-darwin 构建（586 641 B、wasm `d9de0767…`），CI 为 x86_64-linux 构建（588 056 B、wasm `10c541fd…`）。
两者 `git_commit` 一致，发布以 CI 产物为准；`scripts/pack.sh:35-38` 的注释已写明跨平台哈希必然不同。

已验证：把 CI 产物下载回来重新装入宿主（`POST /api/plugins/install`，先删掉本地构建的 0.2.6 目录以免版本号相同）后，
`/api/plugins` 显示 `version=0.2.6`、`enabled=true`、`host.ready=true`、`running=true`、`crashes=0`，
`bash scripts/smoke-local.sh` 为 `SMOKE PASS`。


## 0.2.7 发布记录（2026-12-08 09:25–09:28）

措辞修正版：**无代码行为变化**，只改一处用户可见的错误提示文案与 7 处源码注释，并在文档中固化维护模式约定。

| 项 | 值 |
| --- | --- |
| tag | `v0.2.7`（annotated，指向 `c303c6fdbe799650a9a801a741ec86d3e6d506a8`） |
| 发布方式 | 推送 tag 后由 GitHub Actions `release` 工作流自动发布（Check run 47962430754 与 release run 47962436425 均 success） |
| Release | https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.7 |
| 资产 | `agent2api-wasm-halo-cursor-0.2.7.zip` 239 402 B、`.zip.sha256` 103 B、`.zip.build-info` 144 B |
| ZIP SHA256 | `02d9f67c6dd188ce24b0b8103ef2a54a8f22cf22625ca4b11f93cd14a7a77573`（`shasum -a 256 -c` 通过） |
| build-info | `git_commit=c303c6fd…`、`worktree=clean`、`wasm_sha256=63984daf109ba26c0ef532ca58b54c2c1f88efe3d9a2147be05844654bd1ea4a` |
| 包内条目 | 6 项：`assets/`、`assets/halo-cursor.svg`、`assets/logo.svg`、`halo-cursor.wasm` 588 040 B、`pack.json` 482 B、`wasm.json` 433 B |

**本地与 CI 产物的 wasm 哈希不同属预期**（本地 aarch64-apple-darwin 与 CI x86_64-linux），两者 `git_commit` 一致，
发布以 CI 产物为准；`scripts/pack.sh:35-38` 已写明跨平台哈希必然不同。

验证序列（全部在本机真实宿主完成）：

1. 本地包 `bash scripts/pack.sh` → `dist/agent2api-wasm-halo-cursor-0.2.7.zip` 233 KB，装入宿主后 `version=0.2.7`、
   `SMOKE PASS`（短请求 `attempts=1` 无宿主重试、续接段 71.7 s / 6 814 字符 / `end_frame`、`maxStreamContinues` 自动恢复 2）。
2. 删除本地 0.2.7 目录，改装 CI 产物 → `/api/plugins` 显示 `version=0.2.7`、`enabled=true`、`host.ready=true`、
   `running=true`、`crashes=0`；再次 `SMOKE PASS`（续接段 60.9 s / 4 035 字符 / `end_frame`，`attempts=1` `continues=0`）。

发布后环境：宿主装载 `0.2.7`（CI 产物）、`plugin.halo-cursor.maxStreamContinues`=`2`、
`plugin.halo-cursor.clientVersion`=`2026.09.26-dd393fe`、`autoMaxMode`=`false`、`sandUsageLookup`=`false`。

## 0.2.8 候选包实测（2026-12-14）

本机 Agent2API 加载 0.2.8 候选包后，运行 `HALO_CURSOR_NATIVE_DURATIONS=40 ./scripts/smoke-local.sh`，结果为 `SMOKE PASS`。

- 模型目录、刷新和用量查询通过。短对话首字耗时 3.90 秒，宿主未重试。
- 关闭续接后，单连接正文持续 47.5 秒，共 4,202 字符。插件和宿主各请求一次，以 `end_frame` 正常结束。
- 开启续接后，正文持续 25.5 秒，共 3,354 字符，正常结束。未发生真实断流，恢复逻辑由离线测试覆盖。测试后确认 `maxStreamContinues` 已恢复为 2。
- 此次实测使用已有账号。授权到期、提前拒绝和换令牌由模拟宿主验证，详见[测试报告](11-test-report.md)。

### 0.2.8 正式包复验

[发布工作流](https://github.com/postbiancheng/halo-cursor/actions/runs/49192555790)和[主分支检查](https://github.com/postbiancheng/halo-cursor/actions/runs/49192555827)通过。下载 [v0.2.8](https://github.com/postbiancheng/halo-cursor/releases/tag/v0.2.8) 的三个附件，核对构建记录、文件清单、版本和校验值。解压后的 WASM 通过全部 91 项集成测试，与本机安装文件一致。

| 项目 | 核验结果 |
| --- | --- |
| 提交 | `c86bb848974c96402fe1e25e18e4088b1eaf27c2`，工作区干净 |
| ZIP SHA-256 | `0d6b73fd06476899b1d6ff91ea14ff2ab6b95d02b8e7305a504740f91beb87b2` |
| WASM SHA-256 | `6ba0a9a9d6ab2672c885b283c56f85eebafbfa38801574f0788206415e507150` |

正式包加载后模型刷新、用量查询、短对话均通过。前两次单连接正文分别持续 25.8 秒和 38.6 秒，正常结束但未达到 40 秒目标。把测试提示要求的篇幅提高至约 16,000 字后，正文持续 **147.4 秒**，共 12,983 字符，宿主与插件均只请求一次，零续接，以 `end_frame` 结束。复核宿主版本为 0.2.8，状态为 ready，续接上限已恢复为 2。

复验时发现测试脚本在模型提前正常结束时记录了 UNMET，但最终仍输出 PASS。发布后修正脚本，模拟回放验证提前结束返回 3、正好达标及超过目标返回 0、异常结束帧返回 1。此修正不改变安装包。

## 0.2.9 候选包实测（2026-12-14）

本机 Agent2API 加载候选包后，设置页声明的默认续写次数为 5，已保存的 2 次仍生效。使用真实账号执行冒烟测试，单连接目标 40 秒，将提示篇幅提高至约 13,500 字。

- 模型刷新、用量查询和短对话通过。关闭续写时，正文持续 181.0 秒，17,759 字符，宿主和插件各请求一次，以 `end_frame` 正常结束。
- 设置为 5 次时，正文持续 31.9 秒，2,713 字符，无断流。测试结束后确认原设置已恢复。
- 真实请求没有触发续写。WASM 集成测试模拟连续 EOF，核对缺省设置下最多续写 5 次、第 6 次生成后停止，并验证显式设置 0、2 和 3。全部 91 项集成测试和 149 项原生测试通过。
