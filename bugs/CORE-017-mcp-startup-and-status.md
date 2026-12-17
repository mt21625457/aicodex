# CORE-017 同线程 MCP 状态查询重复握手及启动诊断丢失

## 症状和证据

日志中存在握手重试和可选 MCP 在本轮等待期限内未能就绪的提示。两者可能来自同一次启动，也可能属于不同的服务和会话。此前重试记录缺少服务名，无法据此将历史失败全部归因于某一服务。等待期限结束也不能证明启动最终失败。

## 责任层与修复范围

- App Server 在带线程的工具与认证状态查询中调用 `matching_status_snapshot`，再为未命中项创建临时连接。`codex-mcp/src/connection_manager/status.rs` 先前只接受已连接项。此时若同一线程已在握手，状态查询仍会再次发起发现。现在配置、运行环境、用户、权限和固定凭据的检查全部通过后，可等待该连接的共享启动结果。休眠、失败、取消、动态鉴权、Apps 或注册变化仍走各自原有处理路径，不跨线程共享会话。
- `codex-mcp/src/rmcp_client/startup_diagnostics.rs` 将一次性 CLI 提示和启动结果分开。此前本轮省略提示会占用最终失败的告警标志。现在晚到的失败保留状态码及固定错误分类，就绪和取消记入信息日志。关闭客户端时仍等待清理。Apps 后台重连的日志也使用状态码和固定分类，错误详情留在调用结果中。
- `rmcp-client/src/streamable_http_retry.rs` 和 `rmcp-client/src/rmcp_client.rs` 记录服务名、失败阶段、HTTP 状态、尝试次数和间隔。握手及初始工具列表的重试日志只使用这些字段，调用者仍收到最终错误。保留握手重试范围、次数、退避、协议协商和可选工具等待期限。

## 回归和验收边界

在 `codex-rs/` 下使用隔离的测试环境执行。

```sh
cargo test --locked -p codex-mcp --lib
cargo test --locked -p codex-rmcp-client --lib streamable_http_retry
cargo test --locked -p codex-exec --test all mcp_required_exit
```

- `status_page_joins_in_flight_initialize_and_reads_its_tools` 暂停线程握手，在工具目录发布前请求状态。修复前复用判定失败。另测动态凭据、休眠、取消和失败时不得复用。
- `grace_warning_keeps_the_terminal_diagnostic_without_repeating_cli_output` 覆盖同一握手被多个轮次略过、晚到的失败、就绪、取消和先失败后观察。检查提示次数和原始端点未写入日志。
- `apps_startup_reconnect_retains_the_error_without_logging_its_endpoint` 用进程内失败验证 Apps 后台重连保留原始调用错误，日志记录状态码和固定分类。
- `discovery_retries_remember_offers_across_transports` 用回环服务核对实际请求顺序，并校验重试记录包含服务及阶段、没有响应正文。CLI 集成用例检查启动失败、等待期限和默认输出。
- `tools_list_retry_logs_status_without_the_response_body` 用回环服务返回 503，检查两次重试告警和最终调用错误，确认响应正文只在调用错误中保留。

随 CORE-014 至 CORE-019 内核修复提交。本机 `codex-mcp` 306 项库测试、`codex-rmcp-client` 329 项库测试和 `mcp_required_exit` 5 项 CLI 集成回归通过。`codex-rmcp-client` 的 `connection_headers_are_cached_and_origin_bound` 和 `concurrent_rejected_posts_share_one_headers_refresh` 失败，使用本次改动前的本机测试构件复现同样的请求头缺失及 HTTP 502，保留失败结果。真实 MCP 服务、生产账号及安装包待验收，历史告警的逐条归属仍需运行证据。
