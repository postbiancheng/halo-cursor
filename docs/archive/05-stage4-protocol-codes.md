# 阶段四：协议字段集中化与统一错误码

本阶段处理问题清单中的 P1-14（proto 字段号魔法数字）与 P1-21（错误码未统一），
对应需求 7.1 与 11。两件事放在同一阶段，是因为它们改的是同一类东西：
把「散落在调用点的隐式约定」变成「一处声明的显式契约」。

## 一、P1-14：字段号集中到 `src/proto_fields.rs`

### 改前
`src/chat.rs` 里每个 `Pb::new().bytes(1, ...)`、`pb_num(es, 11)` 都是一个裸数字。
读代码的人必须反推「这个 11 是 EXEC_TOOL_CALL 还是 EXEC_ENVIRONMENT」，
改一个字段要在全文搜数字，而且两个不同消息的第 1 号字段在文本上完全一样，
搜到了也无法确认改的是对的那一处。

### 改后
新建 `src/proto_fields.rs`，按 protobuf 消息分组：

| 组 | 常量数 | 举例 |
| --- | --- | --- |
| 工具定义与运行上下文 | 12 | `TOOL_NAME`、`RC_ENVIRONMENT = 4`、`RC_TOOLS = 7` |
| 会话状态与用户输入 | 10 | `STATE_TURN = 8`、`TURN_ID = 10` |
| 模型与请求参数 | 9 | `DETAILS_MAX_MODE = 7`、`REQUESTED_MODEL = 1` |
| 运行请求与动作 | 10 | `RUN_STREAM = 37`、`ACTION_RUN = 2` |
| 流式上行 | 5 | `APPEND_DATA = 1`、`HEARTBEAT_PAYLOAD = 7` |
| 下行消息与更新事件 | 15 | `UPDATE_TURN_ENDED = 14`、`UPDATE_USAGE = 31` |
| 用量字段 | 5 | `USAGE_CACHE_READ = 3` |
| 工具调用与执行 | 13 | `EXEC_TOOL_CALL = 11`、`CALL_ARGUMENTS = 2` |
| KV 与 MCP | 19 | `KV_RESULT_ERROR = 2`、`MCP_SERVER_STATUS = 7` |

常量一律 `pub const NAME: u32 = N;`，注释写明所属消息，避免不同消息里
同号字段被误认为同一件事。`src/lib.rs` 注册 `mod proto_fields;`，
`src/chat.rs` 以 `proto_fields as f` 引入，调用点变成 `f::EXEC_TOOL_CALL`。

### 验证
`grep -n "pb_num(\|bytes([0-9]\|varint([0-9]" src/chat.rs` 无裸数字残留；
`src/stream.rs` 的 `UsageState::update` 同步改用 `proto_fields::USAGE_*`。
行为完全不变——这是一次纯可读性重构，40 个测试全部通过可以佐证。

## 二、P1-21：统一错误码表 `src/codes.rs`

### 改前的问题
错误码字符串散在五个文件里，靠 `format!("cursor_{kind}")` 拼接生成。这带来两个后果：

1. **无法枚举**。想知道插件能返回哪些码，只能通读源码。
2. **前缀不统一**。`retry()` 的匹配列表里混着 `"plugin_resource_limit"`（裸 kind）
   和 `"cursor_partial_stream"`（带前缀的码）。调用方传哪种形式，行为不同。

### 改后的结构

```rust
pub const CATEGORIES: [&str; 13] = [
    "protocol", "transport", "timeout", "cancel", "auth", "quota",
    "rate_limit", "capacity", "content", "request", "client_version",
    "resource", "model",
];
```

21 个错误码常量按类别分组，字符串**一字未改**，与 0.1.13 完全兼容：

| 类别 | 错误码 |
| --- | --- |
| protocol | `STREAM_EOF`、`CONNECT_PROTOCOL`、`EMPTY_REPLY`、`TOOL_BATCH_INCOMPLETE` |
| transport | `STREAM_ERROR`、`APPEND_UNCONFIRMED`、`PARTIAL_STREAM` |
| timeout | `FIRST_OUTPUT_TIMEOUT`、`STREAM_IDLE` |
| cancel | `CANCELLED` |
| auth | `TOKEN_EXPIRED` |
| quota | `QUOTA_LIMITED` |
| rate_limit | `RATE_LIMITED` |
| capacity | `CAPACITY` |
| content | `CONTENT_BLOCKED` |
| request | `REQUEST_INVALID`、`INVALID_TOOL_ARGS` |
| client_version | `CLIENT_VERSION` |
| resource | `PLUGIN_RESOURCE_LIMIT` |
| model | `MAX_MODE_REQUIRED` |
| 兜底 | `FATAL` |

三个映射函数：

- `category(code)` —— 码到类别。`FATAL` 是唯一返回 `"unknown"` 的码，因为它
  的含义就是「没能分类」，给它安一个类别是撒谎。测试里显式写了这个例外。
- `canonical(raw)` —— 接受 `cursor_stream_idle` 与 `stream_idle` 两种写法，
  归一化为规范码；不认识的返回 `""`。这是修复「前缀不一致」的那一层。
- `for_kind(kind)` —— `errors::classify` 的 kind 到码。未知 kind 落到 `FATAL`。

### 三个函数都带断言

```rust
debug_assert!(ALL.contains(&code), "{kind} maps to an undeclared code");
```

`ALL` 表漏项会在第一次跑测试时立刻炸掉——本轮就真的炸了两次：

1. 初版 `ALL` 只有 17 项，漏了 `CLIENT_VERSION`、`PLUGIN_RESOURCE_LIMIT`、
   `MAX_MODE_REQUIRED`，`every_category_has_at_least_one_code` 报
   `client_version has no code`。
2. 补到 21 项后 `FATAL` 触发「无类别」断言，于是把例外显式写进测试。

### 接入点

- `src/chat.rs`：10 处字面量改为常量，含 `parse_args` 的 400 码、
  `bidi_append` 的 `APPEND_UNCONFIRMED`、Max Mode 判定、三处 `PARTIAL_STREAM`、
  心跳失败、帧解码失败、以及 2 处测试断言。
- `src/stream.rs`：`decide_end` 全部 `EndDecision::Fail(...)` 与 21 处测试断言。
- `src/errors.rs`：`upstream_error` 不再 `format!("cursor_{kind}")`，改走
  `codes::for_kind`；`classify` 用 `codes::canonical` 比较；`policy` 的返回值
  新增 `code` 与 `category` 两个字段，让宿主不必自己猜类别；`retry` 的匹配
  列表全部换成常量。

### `decision_error` 的 HTTP 状态也改由类别推导

改前是 `if code == "cursor_first_output_timeout" || code == "cursor_stream_idle" { 504 }`，
改后是 `match codes::category(code) { "timeout" => 504, _ => 502 }`。
以后新增任何 timeout 类码，状态码自动正确，不会漏。

## 三、行为变化

| 场景 | 0.1.13 | 现在 | 是否兼容 |
| --- | --- | --- | --- |
| 错误码字符串 | `cursor_stream_idle` 等 | 完全相同 | 兼容 |
| `retry()` 传裸 kind | 部分接受 | 全部接受（`canonical` 归一化） | 更宽松 |
| `retry()` 传带前缀码 | 部分接受 | 全部接受 | 更宽松 |
| `policy()` 返回值 | `{stop, kind}` | 新增 `code`、`category` 两个键 | 向后兼容（只增不减） |
| 超时类码的 HTTP 状态 | 硬编码两个码 | 由类别推导，结果相同 | 兼容 |

## 四、新增测试（35 → 40）

| 测试 | 覆盖 |
| --- | --- |
| `codes::every_code_belongs_to_a_known_category` | 每个码都有类别，`FATAL` 例外显式化 |
| `codes::codes_are_unique_and_prefixed` | 码不重复且带 `cursor_` 前缀 |
| `codes::every_category_has_at_least_one_code` | 13 类都有码 |
| `codes::every_code_round_trips_through_canonical` | 带前缀与裸名都归一化到同一常量 |
| `codes::kinds_map_onto_documented_codes` | 11 个 kind 都能映射 |

## 五、仍未处理

- `P2-15` 解压上限（4 MiB / 8 MiB）未调整，留待阶段五结合 128 MiB 预算评估。
- `P1-16` 模型静默替换未修，留待本阶段后续小节。
- 错误码表尚未写进用户文档；计划在阶段七的 CHANGELOG 与 README 中补一张
  「错误码 → 含义 → 建议动作」的完整表格。
