# 阶段六：工程结构与回归

本阶段不改协议行为，只处理三类工程债：测试宿主无法覆盖「同实例连续请求」、真正无人调用的死代码与过度授权的域名白名单、以及回归测试对旧默认值的固化。

## 一、集成测试宿主改造（tests/forward-wasm.mjs）

### 改前的问题

原 `hostRun(scenario)` 在一次调用内完成「建实例 → 调 a2a_call → 收集 events」，返回值里的 `done`、`frames`、`attempts`、`elapsed` 都是**返回那一刻的快照**。这带来两个后果：

1. 无法验证「同一个 WASM 实例连续处理两次请求时，续写预算/计数器/诊断环是否会串味」——需求 15.4 的并发与回归要求里最容易被忽略的一条。
2. 即便手动再调一次 `a2a_call`，测试读到的 `run.frames` 仍是第一次请求的数组。

### 改后的结构

- 实例创建提前，抽出 `function invoke(scenario)`：只负责 `a2a_alloc` + `a2a_call` + 解析返回值，可重复调用。
- 新增 `active` 指针：宿主桩内部一律读 `active.xxx`（`accountError`、`settings`、`settingsErrors`、`cancelOnChunk`、`httpResponses`、`readStep`），不再闭包捕获首次传入的 scenario。
- `invoke` 每次重置单次请求的传输活动（`events`、`calls`、`appended`、`sleeps`），但**保留** `session` 与 `snapshot`——它们模拟的是宿主持久状态，跨请求本就应当累积。
- 返回对象的 `elapsed` / `attempts` / `done` / `frames` 改为 getter，读时才求值。

## 二、新增两个回归测试

| 测试 | 验证的行为 |
| --- | --- |
| `two requests on one instance do not share counters or a continuation budget` | 第一次请求耗尽 2 次续写预算后失败（3 次 attempt、`cursor_partial_stream`）；第二次请求在同实例上仍有自己的 3 次 attempt 并正常结束 |
| `a second request keeps its own diagnostics record and model` | 诊断环追加而非覆盖；两次请求的 `model` 分别为 `auto` 与 `gpt-5`，`outcome` 均为 `finished` |

这两个测试在旧宿主上不可能写出，在旧代码上会失败——`RecoveryState` 一旦被提到模块级就会立刻被抓到。

## 三、死代码与域名白名单

### 删除 `client::agent_url`

`src/client.rs` 里的 `pub fn agent_url(token: &str) -> String` 及其常量 `AGENT_FALLBACK`（`https://agentn.global.api5.cursor.sh`）在 0.1.13 中已无任何调用点，仅靠 `#[allow(dead_code)]` 存活。它做的是「向 `ServerConfigService/GetServerConfig` 询问 agent 网关地址，失败则回退常量」——这条路径属于 Cursor 原生双向流方案，本插件走 HTTP 兼容路径，用不到。

删除后 `wasm.json` 的 origins 从 4 项减到 2 项：`api2.cursor.sh`（全部 API 调用）与 `cursor.com`（可选的 Grok Bot 用量查询，默认关闭）。`www.cursor.com` 与 `agentn.global.api5.cursor.sh` 一并移除。这是需求九「域名最小权限」的落地。

### 保留 `allowed_hosts` 中的 `authenticator.cursor.sh`

`src/auth.rs` 登录响应的 `allowed_hosts` 看起来与 origins 不一致，但两者语义不同：

- `wasm.json` 的 `origins` 是**插件自身发起 HTTP 请求**的许可清单，由宿主强制。
- 登录响应的 `allowed_hosts` 是**交给宿主登录 UI 的浏览器跳转许可**，描述用户在外部浏览器里可能经过的域。

`authenticator.cursor.sh` 属于后者（Cursor 登录页可能跳转到它），若从 `allowed_hosts` 删掉会让浏览器回调被判为越权。因此本阶段**只收紧 origins，不动 allowed_hosts**，并在文档中记录这个区别，避免后来者误删。

## 四、复核结论：`session.*` 无需能力声明

`src/diagnostics.rs` 使用 `sdk::session_get` / `sdk::session_put`，而 `wasm.json` 的 `requires` 中没有对应的 `session.v1`。核对 SDK 源码（`wasm/sdk/src/lib.rs:107-111`）与已安装的同级插件清单（halo-codex 0.2.9、trae 0.1.3 均使用 `session.*` 且未声明），确认 `session.*` 属于 ABI 基础通道，不需要在 `requires` 里单列。此前的疑虑排除，不是契约缺口。

## 五、行为变化

| 场景 | 0.1.13 | 本阶段之后 |
| --- | --- | --- |
| 插件可访问域名 | 4 项 | 2 项 |
| `agentn.global.api5.cursor.sh` | 声明但从未使用 | 已移除 |
| 同实例连续请求 | 无测试覆盖 | 两个回归测试 |
| 测试宿主二次调用 | 返回首次快照 | getter，实时求值 |

## 六、仍未处理

- 并发（同一实例被多个宿主线程同时调用）仍无测试：宿主按 `concurrency: 8` 起多实例，单实例内并发不在契约内。
- `docs/01-baseline-audit.md` 的能力限制表尚未补入「登录 `allowed_hosts` 与 origins 语义不同」一条。