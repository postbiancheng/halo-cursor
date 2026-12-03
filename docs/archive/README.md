# 历史报告归档

这些文件记录 0.1.13 → 0.2.2 各阶段的实施过程。它们当时是对的，但结论已被后续轮次取代，
因此归档保留供追溯，不再作为当前状态的依据。当前状态请看：

- [../09-architecture.md](../09-architecture.md) — 架构
- [../11-test-report.md](../11-test-report.md) — 测试报告
- [../13-open-issues.md](../13-open-issues.md) — 遗留问题
- [../15-stability-report.md](../15-stability-report.md) — 稳定性报告
- [../16-resource-limits.md](../16-resource-limits.md) — 资源上限

| 文件 | 内容 | 归档原因 |
| --- | --- | --- |
| 03-stage2-stream-state.md | 阶段二：流式状态拆分、六类超时、心跳记账 | 过程记录，结论已并入 09 |
| 04-stage3-recovery-tools.md | 阶段三：生成级续接、工具批结束判定 | 同上，且续接策略在 0.2.3 又改过 |
| 05-stage4-protocol-codes.md | 阶段四：字段号集中、错误码表 | 同上，结论已并入 09 |
| 06-stage4-model-auth-usage.md | 阶段四：模型解析、认证、用量语义 | 同上 |
| 07-stage5-resources-diagnostics.md | 阶段五：资源上限、诊断环 | 诊断通道在 0.2.2 改为 SSE 注释 |
| 08-stage6-structure-regression.md | 阶段六：测试宿主、死代码、域名白名单 | 结构在 0.2.3 重新拆分过 |
| 12-before-after.md | 0.1.13 → 0.2.0 整改前后对照 | 对照表已过期（基线不再是 0.2.0） |
| 14-production-review.md | 0.2.2 复核报告：25 项复核 + N-02…N-09 | 已完成使命，问题已并入 02 |
