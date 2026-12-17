# CORE-018 可选额度详情和分析事件告警包含原始请求数据

## 触发和责任边界

额度详情读取超过 5 秒时，`app-server` 仍使用并行请求的 usage 汇总。汇总本身失败时仍返回错误，详情不可用时不会构造空的额度明细。分析事件走独立有界队列，缺少线程归属时丢弃，投递失败不会自动重发。日志出现这些告警不足以判定上游网络原因或聊天请求失败。

确认的缺陷是诊断内容越界。额度详情读取和解析失败可能把后端正文、URL、额度标识和时间戳写入日志。分析事件请求失败可能记录原始响应或网络错误，归属缺失时还会记录线程、轮次和工具标识。HTTP 客户端的 DEBUG 日志还会记录完整请求 URL 和原始响应头。

## 修复

- `app-server/src/request_processors/account_processor/rate_limit_resets.rs` 按请求、数据转换和超时分类，记录本地超时预算与 usage 回退策略。时间戳转换使用 `chrono` 的结构化解析错误，移除含原始值和额度标识的错误字符串。保留原有并行调度、超时预算和兑换语义。
- `analytics/src/client.rs` 使用固定失败阶段和 HTTP 状态码，停止读取错误正文，并使用关闭请求诊断的路由客户端。`analytics/src/reducer.rs` 只保留事件类别、缺失上下文类型和字段存在性。保持原始投递策略，不猜测归属或补报。

## 验证入口

在 `codex-rs` 运行。使用合成错误、无上下文事件和回环端点，检查请求 URL、响应头和正文未进入分析事件的 WARN 或 HTTP 客户端 DEBUG 日志，503 只发送一次，无上下文无事件，详情为空与不可用分开处理。

```sh
cargo test --offline -p codex-analytics --lib delivery_warning_tests
cargo test --offline -p codex-analytics --lib
cargo test --offline -p codex-app-server --lib rate_limit_resets
cargo test --offline -p codex-app-server --test all get_account_rate_limits_preserves_count_when_reset_credit_details_fail
```

随 CORE-014 至 CORE-019 内核修复提交。本机 `codex-analytics` 141 项库测试及 App Server 额度相关 2 项库测试、8 项集成测试通过。真实服务、打包与安装后运行待验收。
