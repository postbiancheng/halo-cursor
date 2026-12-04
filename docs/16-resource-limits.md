# 资源上限与内存语义（0.2.5）

本文件回答生产计划 §8：`wasm.json` 里的 `memory_mib` / `concurrency` 到底是什么，插件内部有哪些缓冲，边界是怎么测的，哪些结论是**实测**、哪些只是**声明**。

## 一、`wasm.json` 的字段语义

| 字段 | 本插件取值 | 已核实的含义 | 核实方式 |
| --- | --- | --- | --- |
| `abi` | 1 | 宿主与插件的调用约定版本 | 宿主只加载 abi=1 |
| `memory_mib` | 128 | 宿主为该 WASM 实例预留的线性内存预算（由 WASM 运行时执行） | 见下方「能证明什么/不能证明什么」 |
| `concurrency` | 8 | 宿主允许同时进入该实例的 dispatch 数量 | 与宿主 capacity 对照 |

宿主侧容量（`GET /api/plugins/capacity`，实测）：`memoryBytes=8589934592`（8 GiB）、`connections=1216`、`conversations=1024`、`interactive=64`、`background=32`、`queueRequests=2048`、`queueBytes=268435456`。也就是说 `memory_mib` 是**单实例**预算，宿主的 8 GiB 是所有实例共享的总量。

**能证明什么**：模块自身线性内存在真实请求后的实测值（见第三节），以及插件在超限前主动拒绝而不是被运行时杀掉。
**不能证明什么**：插件无法读取宿主 RSS，也无法观测其它实例；因此本仓库任何地方都不把「声明值 ÷ 并发数」当作运行时上限，也不把编译期断言当作内存占用测试。

第三方仓库里 `memory_mib`/`concurrency` 只出现在各插件的 `wasm.json`，SDK 与文档没有给出更精确的语义说明（`grep -rn "memory_mib"` 在 SDK checkout 中除 manifest 外无命中）。这一条记为能力限制 **C-10**。

## 二、插件内部的每一处缓冲

| 缓冲 | 上限 | 位置 | 超限行为 |
| --- | --- | --- | --- |
| 客户端请求体（JSON 序列化字节数） | 4 MiB | `src/chat.rs:718` `http::json_exceeds` | 413 `cursor_plugin_resource_limit`，**不发起上游请求** |
| 续接后的新请求体 | 4 MiB，另留 256 KiB 余量判断 | `src/stream.rs:516` `body_allows` | 不再续接，按 `cursor_partial_stream` 收尾 |
| Connect 单帧 | 2 MiB | `src/proto.rs:270` `MAX_FRAME_BYTES` | 502 `cursor_plugin_resource_limit`（解码阶段） |
| Connect 批次（未消费输入缓冲 + 单次 push 产出） | 4 MiB | `src/proto.rs:273` `MAX_BATCH_BYTES` | 同上 |
| 单批次帧数 | 16 384 | `src/proto.rs` `MAX_BATCH_FRAMES` | 同上 |
| gzip 解压产物 | 2 MiB（`.take(MAX_FRAME_BYTES+1)`） | `src/proto.rs:326` | 超限报「解压后超出大小限制」，不做无界解压 |
| 单次生成累计正文 + 推理 | 8 MiB（两者之和） | `src/stream.rs` `max_output_bytes`，由 `src/chat.rs` `charge_output` 统一判定 | 502 `cursor_plugin_resource_limit`，消息说明缓冲上限；0.2.5 起推理内容计入、结算路径不再绕过 |
| 续接去重窗口 | 400 字节 | `src/stream.rs` `RESUME_OVERLAP_LIMIT` | 只影响裁剪，不累积 |
| 诊断环 | 20 条 / 24 小时 | `src/diagnostics.rs` | 丢弃最旧记录 |

单实例最坏情况：输入侧 4 MiB（请求体）+ 4 MiB（批次）+ 2 MiB（解压副本）+ 8 MiB（输出缓冲）≈ 18 MiB，低于 128 MiB 的四分之一。`src/proto.rs` 里保留的编译期断言 `const _: () = assert!(MAX_FRAME_BYTES * 2 + MAX_BATCH_BYTES <= PER_INSTANCE_BYTES);` 只是**防止常量被改坏**的护栏，不是内存测试。

## 三、实测

1. **线性内存**（`tests/forward-wasm.mjs` 的 `repeated large requests keep the module memory bounded`）：同一实例连续处理 3 个各带 3 MiB 正文的请求，`instance.exports.memory.buffer.byteLength` 恒为 **29 949 952 字节（28.6 MiB）**，既不随请求次数增长，也远低于 128 MiB。
2. **超限路径**（同文件的 3 个新用例）：
   - 5 MiB 请求体 → 413 `cursor_plugin_resource_limit`，`http.open` 调用次数为 0（没有把超大正文发给上游）；
   - 声明 2 MiB+1 的帧头 → 502 `cursor_plugin_resource_limit`，消息含「大小限制」；
   - 连续 9 MiB 正文 → 502 `cursor_plugin_resource_limit`，消息含「缓冲上限」，`done=false`。
3. **真实大上下文**：`scripts/client-check.sh` 的 10 个任务里有长文与多文件场景；`scripts/smoke-local.sh` 的短请求与续接段都会打印 `receivedBytes`，最近一次续接段为 6 779 字符正文、5 次上游请求。

## 四、结论

- 插件的内存行为是**有界且可观测**的：所有入口都有显式上限，超限走统一错误码，实测线性内存稳定在 29.9 MiB。
- 「128 MiB ÷ 8 并发 = 16 MiB 上限」这种算法没有契约支持，本插件不使用、也不据此做任何判断。
- 真正的运行时内存由宿主与 WASM 运行时执行，插件无法读取；因此这里给出的是**自证**（自己的缓冲上限 + 实测线性内存），不是对宿主 RSS 的断言。
