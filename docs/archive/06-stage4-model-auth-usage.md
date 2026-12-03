# 阶段四（下）：模型、认证与用量语义

本文件记录阶段四后半段的四项整改：P1-16、P1-18、P1-19、P1-20。前半段（P1-14 字段号集中、P1-21 错误码表）见 `docs/archive/05-stage4-protocol-codes.md`。

## 1. P1-16 模型不得静默替换（需求 8.1）

### 改前
`models::resolve_run(raw, account) -> (String, bool)`：目录查不到就 `(mapped.to_string(), false)`，把用户的模型名原样当 `runId` 发出去，调用方无从得知这个模型根本没被识别。上游要么报错，要么用默认模型回答——后者就是“静默替换”。

### 改后
```rust
pub struct Resolved {
    pub run: String,
    pub max_mode: bool,
    pub unlisted: bool,
}
pub fn resolve(model_raw: &str, account: &Value) -> Resolved
```
转发行为不变（老目录不能弄坏上游仍接受的新模型），但多了一个事实位：
```rust
let built_in = bare == "auto" || FALLBACK.iter().any(|(id, _, _)| *id == bare);
unlisted: !built_in
```
`chat::forward` 在首帧通过 `notice` 键告知调用方：
> 模型 X 不在当前模型目录中，已按原样转发；若上游不识别该名称，可能返回错误或使用上游默认模型

`notice` 只出现一次（`StreamOut::notice.take()`），不改 `choices` 形状，OpenAI 客户端会忽略未知键。这样既没有破坏兼容，也不再让用户以为回复来自自己选的模型。

### 为什么不是直接拒绝
目录来自 `catalog::cached`，可能落后于上游。直接拒绝会让“目录还没更新但上游已支持”的模型彻底不可用——这是用一个新 bug 换掉一个旧 bug。可观测的转发是正确取舍。

## 2. P1-18 未验签的 JWT 只能当提示（需求 9.1）

### 改前
`jwt_exp_ms` 读 `exp` 直接返回，被用来决定“要不要提前刷新”。问题有两层：签名从不校验（WASM 里没有验签能力，见能力限制 C-05），所以 `exp` 可被任意伪造；而且没有任何上界，一个声称十年后过期的 token 会让刷新逻辑永久失效。

### 改后
三处收紧：
1. 更名 `jwt_exp_hint_ms`，文档注释写明 “hint, never evidence”，权威依据是上游 401。
2. 返回值钳制到 `MAX_TOKEN_HORIZON_MS = 24h`：`Some(expires.min(now + MAX_TOKEN_HORIZON_MS))`。钳制只会缩短期限，绝不会把已过期的 token 推到未来。
3. `chat::forward` 新增 `may_refresh_on_401`：
```rust
fn may_refresh_on_401(
    error: &Error,
    head_sent: bool,
    refreshed: bool,
    recovery: &RecoveryState,
) -> bool {
    error.status == Some(401) && !head_sent && !refreshed && recovery.continues == 0
}
```
四个条件缺一不可：是 401、还没向调用方输出字节、本代还没刷新过、也没发生过续写。任一不满足就原样上抛，因为此时重放会让回复从中间重新开始。

### 附带修复：`max_attempts` 此前从未生效
`RecoveryState.attempts` 一直是 0——`forward` 的循环没有递增它，于是 `decide_end` 里 `recovery.attempts < timeouts.max_attempts` 恒为真，`max_attempts = 3` 形同虚设。现在循环开头 `recovery.attempts += 1;`，预算真正生效。

## 3. P1-19 凭证不再默认发往网页域名（需求 9.3）

### 改前
`client::sand_usage_status` 把 access token 拼成 `WorkosCursorSessionToken=<uid>::<token>` cookie，POST 到 `https://cursor.com/api/dashboard/get-sand-usage-status`。这是网页会话接口，与 API 域（`api2.cursor.sh`）不同源。每次查用量都会把凭证明文送到第二个域名。

### 改后
新增设置项 `sandUsageLookup`（默认 `false`）：
```rust
pub const DEFAULT_SAND_USAGE_LOOKUP: bool = false;
pub fn sand_usage_lookup() -> bool
```
关闭时完全不发这个请求，并把该来源记进 `skippedSources`；开启后行为与 0.1.13 一致。

### 为什么保留而不是删掉
Cursor 没有在 `api2.cursor.sh` 提供等价的 Grok Bot 试用额度接口，删掉就是丢功能（违反“不得为局部修复破坏其他功能”）。默认关闭 + 显式开启，把“要不要扩大凭证暴露面”交还给用户，同时让默认配置满足最小权限。

## 4. P1-20 查询失败 ≠ 额度耗尽（需求 10.2）

### 改前
`GetCurrentPeriodUsage` 用 `unary`（失败即错，正确）；但 `GetHardLimit`、`GetUsageLimitStatusAndActiveGrants`、sand、`get_plan` 四个可选接口失败一律塌缩成 `None` / 空数组。`parse()` 无法区分“确实没有这项额度”和“接口挂了”，用户看到“无额度”时不知道该充值还是该重试。

### 改后
```rust
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Partial { failed: Vec<&'static str> }
impl Partial {
    fn note(&mut self, source: &'static str, ok: bool)
    pub fn is_partial(&self) -> bool
    fn as_json(&self) -> Value
}
```
每个可选来源单独记账，报告新增三个键：
| 键 | 含义 |
| --- | --- |
| `partial` | 是否有可选来源查询失败 |
| `failedSources` | 查询失败的来源名列表 |
| `skippedSources` | 因设置关闭而未查询的来源名列表 |

`failedSources` 与 `skippedSources` 必须分开：前者是“本应有值但没拿到”，后者是“按用户设置没去查”。合并会让关闭 `sandUsageLookup` 的用户误以为接口出错。

## 行为变化对照

| 场景 | 0.1.13 | 现在 |
| --- | --- | --- |
| 模型名不在目录中 | 静默按原名转发 | 按原名转发 + 首帧 `notice` 说明 |
| JWT `exp` 被篡改为十年后 | 十年内不再刷新 | 最多相信 24 小时 |
| 首次请求被上游 401 | 直接报错 | 强制刷新凭据后重试一次（未输出字节时） |
| 续写中途再次 401 | 直接报错 | 直接报错（不重放已输出的内容） |
| 查询用量（默认设置） | 向 cursor.com 发送带 token 的 cookie | 不发送，`skippedSources: ["sandUsage"]` |
| 可选用量接口失败 | 表现为“无额度” | `partial: true` + `failedSources` 明细 |

## 新增测试

| 测试 | 覆盖点 |
| --- | --- |
| `client::tests::a_tampered_expiry_is_clamped_to_the_believable_horizon` | 远期 `exp` 被钳制 |
| `client::tests::an_already_expired_claim_is_not_pushed_into_the_future` | 钳制不把过期推到未来 |
| `client::tests::a_token_without_a_usable_payload_yields_no_hint` | 畸形 token 返回 `None` |
| `chat::tests::a_401_refreshes_at_most_once_and_only_before_the_first_byte` | 401 重试的四个前提 |
| `models::tests::an_unknown_model_is_forwarded_but_reported_as_unlisted` | `unlisted` 判定 |
| `usage::tests::a_failed_optional_source_is_reported_not_silently_empty` | 部分失败可见 |

测试总数 43 → 46。

## 仍未处理

- `docs/02-issue-register.md` 的 P2-15：解压上限 4 MiB / 8 MiB 未下调，阶段五评估。
- `sand_usage_status` 仍走 `cursor.com`。开启该设置时凭证会离开 API 域，这是 Cursor 接口布局决定的，已在 `docs/01-baseline-audit.md` 记为已知限制，不是可修的缺陷。
- `auth::allowed_hosts` 仍含四个域名。收窄需要先确认登录跳转链路，阶段六统一处理。