# 未解决问题与能力限制清单（0.2.1）

本文件如实列出**本轮整改后仍然存在**的问题。区分三类：

- **A. 宿主/SDK 能力限制**：第三方限制，本插件无法修复，只能降级。
- **B. 有意的行为取舍**：修了问题但选了「报错优于静默」的方向，代价明确。
- **C. 未做/超出范围**：本轮未处理，或按需求边界不该处理。

---

## A. 宿主与 SDK 能力限制（不可修复，只能降级）

| 编号 | 限制 | 影响 | 现有降级 | 依据 |
| --- | --- | --- | --- | --- |
| C-01 | SDK 无并发读接口，`Response::read()` 是单连接串行阻塞读 | 无法做真正独立的异步心跳线程 | 心跳与读循环在同一循环内，但**独立记账**：失败不立即判死，连续超过阈值才判流死 | `sdk/src/http.rs:246-253` |
| C-02 | SDK 无日志类 host 方法 | 无法输出结构化运行日志 | 诊断环形缓冲写入宿主 session 存储（容量 20 / TTL 24 h），通过 `admin.action: diagnostics.recent` 读回 | `sdk/src/lib.rs` 方法表 |
| C-03 | 宿主不提供请求级取消回调，只能观察到上游 499 | 用户取消依赖上游状态码 | 499 映射为 `cursor_cancelled`（不再变成 502） | 实测 |
| C-04 | Grok Bot 用量只在 `cursor.com` 网页接口，无 `api2.cursor.sh` 等价接口 | 要查该额度就必须带 cookie 请求网站域名 | 改为默认关闭的 `sandUsageLookup` 开关；关闭时不发请求，并在 `skippedSources` 标注 | 需求 9.2 |
| C-05 | 上游 Cursor 的 proto 定义非公开，字段号靠逆向 | 字段号可能与未来上游变化脱节 | 字段号集中到 `src/proto_fields.rs`，单点可改 | 需求 7.1 |
| C-06 | 无 WASM 级内存/CPU 计量接口 | 无法在运行时精确自检内存占用 | 用编译期断言约束单实例预算：`MAX_FRAME_BYTES * 2 + MAX_BATCH_BYTES <= PER_INSTANCE_BYTES` | 需求 12 |
| C-07 | `session.*` 属 ABI 基础通道，`wasm.json` 的 `requires` 无需声明 | — | 已核对 SDK 源码与同级插件（halo-codex、trae），确认非契约缺口 | 阶段六复核 |
| C-08 | `origins` 与 `allowed_hosts` 语义不同 | 收紧 origins 不影响登录跳转 | `origins` 只列插件自身发请求的 2 个域名；`allowed_hosts` 保留 4 项供宿主登录 UI 约束浏览器跳转 | 阶段六复核 |

## B. 有意的行为取舍（修了，但代价明确）

| 项 | 0.1.13 行为 | 0.2.0 行为 | 代价 | 理由 |
| --- | --- | --- | --- | --- |
| 工具批无声明计数 | 静默 30 s 后当作批次结束 | **永不**靠静默结束，只认上游声明的计数；无计数则等结束帧，超时按 `cursor_stream_idle` 报错 | 上游若从不发计数也不发结束帧，用户要等 90 s 才看到错误（而不是 30 s 后拿到可能被截断的结果） | 需求 5.2：静默推断会丢半截回复且 `finish_reason` 撒谎。报错优于静默丢数据 |
| `maxStreamContinues` 默认值 | 32 | **2** | 断流续接次数减少，长回复遇到多次断流会更早失败 | 需求 4.2：默认 2、上限 5，防止多层重试放大 |
| Max Mode 自动切换 | 静默自动切换并计费 | 默认**不**切换，报错说明原因；用户开启 `autoMaxMode` 才切换一次并注明计费变化 | 遇到需要 Max Mode 的请求会先失败一次 | 需求 8.2：不得静默改变计费档位 |
| Grok Bot 用量查询 | 默认查询 | 默认**不查**（`sandUsageLookup=false`） | 默认看不到该额度 | 需求 9.2：不在无必要时向网站域名发送凭证 |
| 续写上下文回填 | 每轮 push 完整 partial 文本 | 只 push `continued_from` 之后的**增量** | — | 需求 4.5：防上下文膨胀 |
| 仅推理后断流 | 会续接 | 默认**不续接** | 推理中断时更早失败 | 需求 4：仅推理后默认禁止续接 |

## C. 未做 / 超出范围

| 项 | 说明 | 为何未做 |
| --- | --- | --- |
| 单实例内并发 | 未测试也未支持 | 宿主按 `concurrency: 8` 起**多实例**，单实例内并发不在 ABI 契约内 |
| 登录流程端到端自动化 | 未做 | 需要人工在浏览器完成 OAuth，无法自动化；`allowed_hosts` 已保留完整清单 |
| 真实上游异常路径 | 无法按需复现 | 31 秒 close_notify、容量错误、Max Mode 错误都是概率性的；由桩测试覆盖，已在 `docs/10` 明确区分「真实已验证」与「仅桩验证」 |
| 图片能力 | `capabilities.images = false` | 上游对话协议未提供图片输入通路，本轮不改协议 |

## D. 与需求的偏差说明

| 需求条款 | 本轮做法 | 偏差 |
| --- | --- | --- |
| 3.3「不得 busy-poll 烧 fuel」 | 已核对 `client::back_off_empty_read` 用 `sdk::sleep` 指数退避 50 ms→1000 ms | 无偏差 |
| 3.3「SDK 不支持并发读写时不得声称真异步心跳」 | 文档与代码注释均写明「心跳与读循环串行，仅记账独立」 | 无偏差，未声称异步 |
| 12「128 MiB 资源上限」 | 用 `MEMORY_BUDGET_MIB / MAX_CONCURRENCY` 推导单实例 16 MiB 并用编译期断言约束 | 无偏差 |
| 13「请求级诊断日志」 | 因 C-02 无日志通道，降级为诊断环形缓冲 | **降级**，已如实标注，未说成日志 |

## E. 结论

- 24 个已确认问题全部修复，无未处理的 P0。
- A 类 8 项是第三方限制，全部有明确降级方案且已在文档中如实标注，未把降级说成根因修复。
- B 类 6 项是有意取舍，代价逐条写明。
- C 类 4 项未做，原因逐条写明。
- 0.2.1 追平了 0.2.0 结论里点名的两项后续跟进（`recovery_budget_ms`、zip 可复现），并修掉一个当时没被发现的宿主契约违例（见 F 节）。

## F. 0.2.1 新增修复（0.2.0 之后发现）

| 项 | 问题 | 修法 | 验证 |
| --- | --- | --- | --- |
| **N-01 契约违例（P0）** | `errors::classify` 把 gRPC 状态**名字**写进 `upstream_code`。宿主按 `Option<i64>` 反序列化，收到空串 `""` 时报 `插件返回的错误分类无法解析：invalid type: string "", expected i64`，**丢弃整个分类**并改用宿主文案重试 3 次。宿主 `requests` 表 row_id=8059（`2026-12-02 18:16:01`，model `cursor/auto`）正是此错：502、135 552 ms、first_response_ms 为 NULL。同一错误也出现在 halo-codex 的 row_id=6942，属共同违反的宿主契约，非 cursor 独有。 | `src/errors.rs` 新增 `class()` 统一封装：`upstream_code` 走 `grpc_code()`（17 个标准 gRPC 名字→数字，**未识别即 null**，不臆造），新增 `reset_hint()` 从 body 提取 `reset_at/resetAt`。8 个返回点全部改走 `class()`。 | `cargo test` 62 passed（含 `classification_envelope_matches_the_host_types`、`grpc_names_map_to_numbers_and_unknown_names_stay_null`）；`tests/forward-wasm.mjs` 45 passed（含 `classify returns the host envelope types, never a string code`） |
| `recovery_budget_ms` | 字段恒为 `None`，形同死配置 | 改为 `Some(600_000)`（10 分钟），**只做续接闸门，绝不当下载超时**（需求 3.4）。`RecoveryState` 增 `started_at_ms`/`budget_exhausted`，`note_now()` 在 forward 循环里推进，`can_continue()` 读该标志。长流实测最长 60.8 s，600 s 不会误杀。 | 单测 `the_generation_budget_gates_continuation_only`（599 999 ms 不耗尽 / 600 000 ms 耗尽）；真实长流 46.7 s 仍单条流完成 |
| zip 不可复现 | `zip -r` 遍历目录，entry mtime 与顺序漂移 | `scripts/pack.sh` 用 `git log -1 --pretty=%ct` 定 mtime、显式有序 `ENTRIES`、`touch -t` 后 `zip -X` | 同提交连跑两次 SHA256 完全一致（`32004295…5834d`） |
| 死配置 | `Timeouts.tool_count_wait_ms` 在删掉静默兜底后无读取点 | 删除字段 | clippy `-D warnings` 双目标干净 |