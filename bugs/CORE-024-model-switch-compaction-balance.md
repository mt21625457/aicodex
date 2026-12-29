# CORE-024 切换模型时旧模型余额不足阻断轮前压缩

## 触发条件与根因

切换到更小的上下文窗口，或切换模型时压缩兼容标识发生变化，可能触发轮前自动压缩。[模型切换入口](../codex-rs/core/src/session/turn.rs) 使用上一轮模型生成摘要，并用所选模型构建替换窗口。本地压缩经普通 Responses 接口发送。旧模型的压缩请求被拒绝时，原流程直接结束这一轮，所选模型没有收到摘要请求或本轮正文。单凭 HTTP 402 无法判断是上游余额不足、权限限制还是组织预算限制。

使用本机模拟网关复现了旧模型首发 HTTP 402、结构化错误码为 `insufficient_balance_error` 时的中止。未取得故障客户端的完整请求轨迹，模拟结果不能证明某一次线上请求的实际用途。

## 修复边界

- [本地压缩](../codex-rs/core/src/compact_local.rs) 只允许同轮、同一个提供方、不同模型的轮前自动压缩移交。手动压缩、正常问答和远程压缩不使用这条移交路径。
- [判定条件](../codex-rs/core/src/compact_model_fallback.rs) 要求旧模型首次 HTTP 发送在流打开前得到 402 和明确的余额码。仅有错误文案、已经重试、流已开始、服务端禁止重试、网关诊断或授权与限额字段相互矛盾时均不触发。保留直连端点省略诊断的兼容性。
- [传输约束](../codex-rs/core/src/client/compaction.rs) 在请求准备后核对原主账号与已解析的网关凭据。凭据变化或无法确认一致时停止移交。两次尝试共用原有压缩时间预算。旧模型发生正常重试后仍需检查账号和重定向，且不能再移交。所选模型最多发送一次摘要请求，不重试传输和认证。
- [HTTP 客户端](../codex-rs/http-client/src/client_builder.rs) 对移交涉及的两端禁用 HTTP/2 透明重发。仅设置 API 重试次数和禁止重定向时，底层仍可能在同一次调用中重发正文。[专用构建入口](../codex-rs/login/src/auth/default_client.rs) 构建失败时返回错误，避免使用丢失上述约束的默认客户端。普通请求保留原策略。
- 目标模型根据原始历史副本重新生成指令和请求，不沿用旧模型专用前缀。遇到不支持的历史媒体、超窗、拒绝、断流、工具调用或空摘要时保留已有记录和待发送输入。[压缩安装](../codex-rs/core/src/compact.rs) 仅在有效摘要完成后写入一个检查点，原始消息与工具记录仍保留在会话文件中。
- 即使收到 `response.completed`，接手模型的末条助手消息也须有可见的最终文本。仅有进度、部分回答、未完成消息、空的最终消息或 `end_turn=false` 都会停止安装。无效摘要或宿主在结算时报告本轮预算耗尽时，已发生的消费计入总额，未替换窗口的上下文占用保持不变。

## 验证

[切换模型回归](../codex-rs/core/tests/suite/compact_balance.rs) 使用合成对话、工具结果和临时数据目录，检查真实出站请求顺序、原始记录、检查点和重启后的上下文。旧代码在目标接手用例中只发出旧模型请求。传输层回归另覆盖旧模型 503 重试后才返回 402、目标模型 503 及 307/308。[取消和账号检查](../codex-rs/core/src/compact_timeout_tests.rs) 核对超时、取消、账号变化和媒体兼容性。

审核时用冲突的 402 响应复现了本应只有一次请求却发出两次的情况。仅返回进度或未完成消息时也复现了错误安装。空摘要将上下文占用从 420000 改为 24，兼容标识变化且宿主预算耗尽时从 100 改为 24。两种用例均检查保留原占用且消费只增加 24。[HTTP/2 回环测试](../codex-rs/http-client/src/client_builder_tests.rs) 使用 `REFUSED_STREAM` 对照普通客户端和禁用重发的客户端，直接统计收到的请求正文次数。该测试未测量实际收费。

在内核仓库根目录执行以下命令。

```sh
cd codex-rs
export RUST_MIN_STACK=33554432 NO_PROXY=localhost,127.0.0.1,::1 no_proxy=localhost,127.0.0.1,::1
cargo check --locked --offline -p codex-core -p codex-http-client -p codex-login --tests
cargo nextest run --locked --offline --profile local --retries 0 --no-fail-fast --test-threads 6 -p codex-core --lib --test all -E 'test(/compact_balance|compaction_binds_the_resolved_gateway|compact::timeout_tests|selected_model_must_support|failed_compaction_preserves_original/)'
cargo nextest run --locked --offline --profile local --retries 0 --no-fail-fast --test-threads 6 -p codex-core --lib --test all -E 'test(/compact|model_switching|wait_|client_|responses_retry|auth_owner|retry_disabled|gateway_spend_limit|gateway_auth|responses_follow_proxy|workspace_routed_http|responses_websocket|token_budget|rollout_budget|pending_input/)'
for crate in codex-api codex-login codex-http-client; do
    cargo nextest run --locked --offline --profile local --retries 0 --no-fail-fast --test-threads 6 -p "$crate" --lib
done
```

初次扩展回归中的三项工具与 Hook 失败在允许本机测试启动嵌套沙箱后通过。另一个基线失败 `token_budget_reminder_emits_after_crossing_compaction_threshold` 不经过模型移交，独立修复记录为 CORE-025。

两项修复联合验证时，Core 扩展回归 1016 项全部通过，其中包含 43 项聚焦测试。API、登录、HTTP 客户端库分别通过 339、271、141 项。`cargo check`、改动文件格式及差异空白检查通过。严格 Clippy 检查受未改动的 `desktop_wake.rs`、`retry_wait.rs`、`session/handlers.rs` 和 `tools/router.rs` 共 6 处错误阻塞。

修复与本记录同批提交，可通过 `git log -1 --diff-filter=A -- bugs/CORE-024-model-switch-compaction-balance.md` 定位。未连接真实计费端点，未编译桌面安装包，安装后旧会话切换仍待验收。
