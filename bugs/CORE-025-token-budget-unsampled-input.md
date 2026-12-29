# CORE-025 TokenBudget 在首次采样前丢弃新输入

## 触发条件与责任层

启用 TokenBudget，且没有配置显式自动压缩阈值时，上一轮的用量可能尚未达到重置阈值，加入本轮新输入和剩余窗口提醒后才越过阈值。此时模型可能直接收到一个新窗口，看不到刚提交的消息。

[轮次调度](../codex-rs/core/src/session/turn.rs) 在记录新输入前已根据历史用量检查是否需要重置。首个模型请求前再次检查时，新输入已经进入历史。[TokenBudget 重置](../codex-rs/core/src/compact_token_budget.rs) 直接安装新窗口，普通用户消息和提醒不会自动保留。这条路径不需要切换模型，也不发送摘要请求。

## 修复和回归

TokenBudget 的首次重置判断留在写入输入之前。普通摘要模式的首步容量检查、工具输出后的再次检查和手动重置保持原有行为。

[回归用例](../codex-rs/core/tests/suite/token_budget.rs) 使用 10000 的窗口、上一轮 8000 的模拟用量和 4000 字节的新输入。基线 `1f0a607806` 已有提醒条数为 0 的失败记录。审核时增加真实出站正文断言，修复前第二个请求中新输入出现 0 次。修复后应保留原窗口、新输入和剩余窗口提醒各一次。

在内核仓库根目录执行以下命令。

```sh
cd codex-rs
export RUST_MIN_STACK=33554432 NO_PROXY=localhost,127.0.0.1,::1 no_proxy=localhost,127.0.0.1,::1
cargo nextest run --locked --offline --profile local --retries 0 --no-fail-fast --test-threads 6 -p codex-core --lib --test all -E 'test(/token_budget|pre_sampling_admission/)'
```

聚焦回归 52 项全部通过，包括第二个请求的正文、窗口和提醒断言，以及轮中工具输出后的重置。与 [CORE-024](CORE-024-model-switch-compaction-balance.md) 联合执行的 Core 扩展回归 1016 项全部通过。验证使用本机合成输入与模拟服务，未连接真实网关或验收安装包。

本记录与修复同批提交，可通过 `git log -1 --diff-filter=A -- bugs/CORE-025-token-budget-unsampled-input.md` 定位。
