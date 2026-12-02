# 测试报告（0.2.1）

## 一、总览

| 层级 | 数量 | 结果 | 命令 |
| --- | --- | --- | --- |
| Rust 单元测试 | 62 | 全通过 | `cargo test --locked --all-targets` |
| WASM 集成测试 | 45 | 全通过 | `node --test tests/forward-wasm.mjs` |
| 格式检查 | — | 通过 | `cargo fmt --all -- --check` |
| 静态检查（host） | — | 0 warning | `cargo clippy --locked --all-targets -- -D warnings` |
| 静态检查（wasm32） | — | 0 warning | `cargo clippy --locked --target wasm32-unknown-unknown -- -D warnings` |
| 真实请求冒烟 | 7 项检查 | 全通过 | `./scripts/smoke-local.sh` |

基线（0.1.13）为 14 个单测、1 个 WASM 集成测试文件。0.2.0 新增 45 个单测、43 个集成测试；0.2.1 又追加 3 个单测（`errors` 2 个、`stream` 1 个）与 1 个集成测试（`classify` 契约）。

## 二、单元测试分布

| 模块 | 数量 | 覆盖重点 |
| --- | --- | --- |
| `src/stream.rs` | 20 | 首包计时作用域、六类期限独立、结束判定全分支、续接边界、工具批计数、用量下限、会话游标 |
| `src/proto.rs` | 8 | 帧长越界、批次越界、wire 标志、半帧保留、字段号越界、变长整数截断、非 UTF-8 替换、零长结束帧 |
| `src/chat.rs` | 5 | 参数解析拒绝非法 JSON、六类期限独立、续接判定不被转成失败、401 刷新只一次且只在首字节前 |
| `src/usage.rs` | 6 | 套餐窗口、On-demand、赠金、Grok Bot、可选来源失败记账 |
| `src/models.rs` | 5 | 目录解析、variant 选择、未知模型标记 unlisted |
| `src/codes.rs` | 5 | 每个码归入已知分类、前缀与唯一性、每个分类至少一个码、kind 映射 |
| `src/errors.rs` | 6 | retry-after 解析、鉴权/额度/内容分类、重试策略、宿主资源上限独立分类、**分类信封类型符合宿主契约**、gRPC 名字映射与未知名字留 null |
| `src/client.rs` | 3 | JWT 过期提示钳制、已过期不被推入未来、无有效载荷返回空 |
| `src/diagnostics.rs` | 3 | 记录序列化往返、环有界、结果分类 |
| `src/auth.rs` | 1 | 公开账号视图不泄露密钥 |
| 合计 | **62** | |

## 三、集成测试覆盖（45 项）

WASM 集成测试通过自建宿主桩（`hostRun`）在真实 WASM 二进制上跑完整转发路径。按主题分组：

| 主题 | 项数 | 代表用例 |
| --- | --- | --- |
| 正常结束与流式输出 | 6 | 结束帧收尾、gzip 帧、分片交付、工具批收尾 |
| 断流续接 | 8 | 默认上限 2、设置上限、空续写不误判、续写诊断保留 |
| 超时与心跳 | 5 | 首包超时、流空闲、心跳诊断、静默下行 |
| 工具调用 | 6 | 无计数不靠静默收尾、参数非法报错、ID 确定性 |
| 错误分类与重试 | 9 | 401 刷新一次、Max Mode 三种重试表、取消 499、额度/限流 |
| 用量与模型 | 4 | 用量合并、未知模型 notice、目录刷新 |
| 诊断环 | 3 | 完成请求留记录、被拒记 rejected、环有界 |
| 同实例回归 | 2 | 两次请求不共享续接预算、各自诊断记录与模型 |
| 其他 | 1 | 请求体上限 |

## 四、关键测试与对应问题

| 问题 | 测试 |
| --- | --- |
| P0-01 首包超时跨尝试共享 | `stream::tests::first_output_deadline_is_attempt_scoped` |
| P0-02 心跳失败即业务失败 | 集成测试「心跳诊断」+ `stream.rs` 心跳计数用例 |
| P0-07 工具调用后可续接 | `stream::tests::transport_cut_after_tool_call_is_never_continued` |
| P0-10 参数解析回退 `{}` | `chat::tests::parse_args_rejects_malformed_json_instead_of_inventing_an_object` |
| P0-11 静默推断批次结束 | `stream::tests::an_undeclared_tool_batch_is_never_closed_by_silence` |
| P0-17 Max Mode 静默开启 | 集成测试 3 项（`autoMaxMode` 开/关） |
| P1-05 正常/异常 EOF 不可区分 | `stream::tests::partial_frame_eof_is_a_protocol_error_once_output_exists` |
| P1-08 续接不检查请求体 | `stream::tests::recovery_rejects_oversized_transcript` |
| P1-16 模型静默替换 | `models::tests::an_unknown_model_is_forwarded_but_reported_as_unlisted` |
| P1-18 JWT 未验签 | `client::tests::*` 3 项 + `chat::tests::a_401_refreshes_at_most_once...` |
| P1-20 用量失败即耗尽 | `usage::tests::a_failed_optional_source_is_reported_not_silently_empty` |
| P2-15 内存上限 | `proto.rs` 8 项 + 编译期断言 |
| P2-23 无诊断 | `diagnostics::tests::*` 3 项 + 集成测试 3 项 |
| 同实例状态串味 | 集成测试 2 项（阶段六新增） |

## 五、真实环境验证

见 [10-real-request-report.md](10-real-request-report.md)。摘要：短对话 TTFT 2.80 s，长对话单条流 41.5 s / 1069 增量 / 4281 字符，模型目录 50 项，用量 2 窗口，全部通过。

### A/B 对照（0.1.13 基线 vs 0.2.0）

用 `git worktree add /tmp/halo-baseline 04e8fbb` 单独构建 0.1.13，在同一宿主、同一账号上各跑一次冒烟：

| 指标 | 0.1.13 | 0.2.0 | 判断 |
| --- | --- | --- | --- |
| 短对话 TTFT | 2.70 s | 2.80 s / 2.42 s | 持平，差异在噪声范围 |
| 长流时长 | 60.8 s | 41.5 s / 49.0 s | 均正常完成，无断流 |
| 长流增量 | 1438 / 5709 字符 | 1069 / 4281 字符 | 输出长度由模型决定，非链路差异 |
| 用量窗口 | 2 | 2（复测） | 一致 |

长流项是本轮最关键的回归验证：阶段二把心跳失败从「立即失败」改为「独立记账 + 阈值」，阶段三删除了 30 秒静默收尾。若这两处改错，40 秒以上的长流会最先暴露。两次 0.2.0 长流（41.5 s、49.0 s）均单条流完成，无提前收尾、无心跳误判。

首次 A/B 时曾出现 0.1.13 `windows=2` 与 0.2.0 `windows=3` 的差异，经复核确认为上游数据瞬时波动而非回归，证据链见 [10-real-request-report.md](10-real-request-report.md) 的「用量窗口数的 A/B 复核」一节。

## 六、未覆盖

- 单实例内并发：宿主按 `concurrency: 8` 起多实例，单实例内并发不在契约内，无测试。
- 真实上游的异常路径（31 秒 close_notify、容量错误、Max Mode 错误）无法按需复现，仅由桩测试覆盖。
- 登录流程的浏览器交互未做端到端自动化（需要人工在浏览器完成）。