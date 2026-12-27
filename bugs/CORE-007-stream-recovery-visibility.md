# CORE-007：流恢复通知与等待预算

- 状态：源码修改及聚焦测试通过；提交随本记录；未打包安装。
- 责任层：model-provider-info 默认值、core Responses 重试控制。
- 已确认：release 隐藏首次 WebSocket 重试，传输切换清零次数，默认流空闲时限为一小时。
- 修复：首次重试及传输切换发送既有 StreamError 生命周期；传输切换保留次数；首次失败后的恢复决策受 15 分钟预算约束，通知交付与退避唤醒后再次校验预算，超预算的 Retry-After 不提前执行而返回原始错误；默认流空闲恢复为五分钟，显式值不变。
- 预算只约束单个采样请求的重试决策和等待，不强杀正在运行的请求或工具；正常工具轮次不计入该预算。显式超时仍可导致单次请求等待超过默认值。
- 工具已开始执行时沿用既有输出记录与 follow-up，未重放整轮或引入前端自动续发。工具部分输入的现有禁止重试边界保持不变。
- 回归：responses_retry::tests 覆盖首次通知等待、预算耗尽、Retry-After 超预算、三条恢复路径通知延迟超预算以及退避唤醒超预算；model-provider-info 的 stream_idle_timeout_is_bounded_by_default_and_preserves_explicit_override 覆盖默认值和显式覆盖。
- 验收边界：真实 DNS/TLS 故障、包内和安装后验收未执行；恢复证据以可选字段兼容旧历史；不引入工具重放协议。

## 本地验证

- 最终源码 `cargo test -p codex-core --lib responses_retry::tests --offline`：8 项通过。
- 最终源码 `cargo test -p codex-model-provider-info --lib --offline`：50 项通过。
- 测试编译关闭宿主不可用的 sccache wrapper；未修改用户配置。core_test_support 现有 Atomic::fetch_update 弃用警告仍存在。
- responses_retry.rs 当前 381 行（此次复审 362 → 381），预算校验、内容过滤历史写入与耗尽建议分别保持独立职责；provider lib.rs 985 → 986 行，仅修改既有默认值与说明。
- 未执行全内核测试或真实上游故障注入；未新增数据库迁移；恢复证据使用可选字段扩展，旧历史工具结果与避免重放分支保持原有实现。

- 持续连接的自动重试遵守 Retry-After，并使用通知前确定的绝对等待期限；延迟不被通知交付时间再次延长。

- 审核后 `cargo check -p codex-core --lib --offline` 通过；聚焦恢复 8 项、provider 配置 50 项通过。


## 结构化恢复证据

Responses 采样与 remote compaction v2 的 StreamError 提供可选 recovery：本地 requestId、attempt、可空 maxAttempts、retryAtMs、budgetDeadlineMs、reason。普通计数、连接恢复及传输切换沿用各自策略；时间字段仅用于展示，单调时钟继续拥有调度。连接等待没有次数上限时明确 null，不伪造最大次数。

app-server 同步转发 error 通知，并由有序 ThreadState 保存当前轮恢复快照。真实模型输出（含未结束的工具参数开始/增量）和终态清除，并发工具完成与旧轮事件不清除；参数 finished 同时用于错误清理，不能证明连接恢复。旧 StreamError 无 recovery 仍可读取，未来 reason 与未知扩展字段往返保留。

已知 output_item.added/done 的 item 损坏或缺失返回 MalformedResponse。复用现有非重试分类，错误不包含原始 payload；HTTP 和 WebSocket 共享该处理。未知扩展 item 不被拒绝。

新增回归：responses_item_tests、thread_state::recovery_tests、stream_recovery::tests，以及 responses_retry::tests 的身份与截止时间校验。全内核、安装版和真实 provider 验收仍未覆盖。旧本地压缩 retry 通知保留 recovery 缺失的兼容路径。

## 0.171.0 合并回归

API 桥接层此前在提前返回 HTTP 503 专用错误时跳过了 `x-should-retry: false`。重试禁令现在在错误分类后统一生效，保留容量不足、服务端过载和限速分类，以及已经捕获的 `Retry-After` 截止时间。上游 WebSocket 消息大小错误触发 HTTP 回退时也复用同一重试策略，显式关闭重试同时禁用回退。

回归入口为 `server_do_not_retry_header_applies_to_classified_capacity_errors`（codex-api）和 `disabling_retry_also_disables_websocket_http_fallback`（codex-protocol）。

本机 codex-api 单元测试 288 项、集成测试 36 项和 codex-protocol 单元测试 381 项全部通过，包含 503 重试禁令、WebSocket 回退禁令和畸形输出回归。

连接恢复使用同一次单调时钟采样计算绝对等待时刻和计划延迟，避免遥测将 5 秒退避截断为 4,999 毫秒。集成回归覆盖首次和第二次恢复的递增计数。WebSocket 升级拒绝回归覆盖首次 HTTP 请求成功与首次 HTTP 请求返回过载两种结果，两者均要求等待两次服务端建议，并验证传输切换沿用累计流重试次数。

工作区 Nextest 复跑中，`responses_retry::tests` 8 项及 `suite::retry_after` 42 项全部通过。

## 活动回合立即重试（桌面 CHAT-303）

- 根因：缺少唤醒能力的内核只提供重试时间。基础接口 `2aa70822a6` 支持唤醒本地等待，但由服务端给出 Retry-After 的等待仍无法手动提前结束。
- 责任层：core 在通知前登记本次等待，自动计时遵守服务端建议。用户可通过 `turn/retryNow` 提前唤醒同一采样协程，普通重试、连接恢复和带等待的传输切换分别校验等待身份。原有次数上限、恢复预算、明确禁止重试的响应和中断语义保持有效。
- app-server 校验加载中的线程、当前回合和停止状态。内核按回合、请求和尝试序号消费一次性信号。已到期、重复或过时的唤醒不产生额外采样。接受唤醒后撤下对应的恢复快照，不创建用户消息或重放工具。
- 回归：`responses_retry::tests` 覆盖 300 秒等待提前唤醒、自动到期和取消。app-server 的 `turn_retry_now` 两项集成测试通过。`suite::retry_after` 51 项全部通过，调试测试二进制使用 `RUST_MIN_STACK=33554432`，未修改运行时配置。模拟上游在分页及旧版历史模式下验证了手动提前、自动等待、连续错误及旧请求拒绝。
- 规模：相对 `1fd2514806`，common.rs 4817 → 4823，message_processor.rs 2243 → 2247，turn_processor.rs 2141 → 2142 仅登记协议和路由；thread_state.rs 1467 → 1480 仅消费当前快照。session/mod.rs 6922 → 6927 保留错误类型，session/session.rs 2469 → 2471 和 session/tests.rs 14496 → 14498 仅接入会话状态。等待登记及处理器分别放在 retry_wait.rs 和 turn_processor/retry_now.rs，新增调度或路由职责继续放入独立模块。
- 手动跳过服务端建议等待的变更尚未提交。未验证真实网关及安装后运行。

## 0.180.0 合并回归

`core/src/client.rs` 处理 WebSocket 握手 426 时，在设置会话级 HTTP 回退前检查显式禁重试响应头。普通 426 仍可回退。新增 `upgrade_required_with_retry_disabled_does_not_fall_back_to_http` 覆盖预热和连续两轮请求，验证未发出 HTTP POST。另用 `quota_and_explicit_retry_rejections_block_steering_and_model_fallback` 区分账户额度终态、显式拒绝与普通限流和容量错误。两项本地回归通过，见 [CORE-021](CORE-021-upstream-0180-merge-compatibility.md)。

合并复审又发现授权恢复、上下文超限和换模型压缩各有独立的重发入口。HTTP 和 WebSocket 的 401 现在先检查 `x-should-retry: false`。采样和压缩遇到明确禁止重试时，停止音频裁剪、自动压缩和重新采样。追加输入与压缩回退共用协议层额度分类，强会话要求也作为终态。见 `unauthorized_with_retry_disabled_skips_auth_recovery` 和 `context_overflow_respects_explicit_retry_suppression`。

`codex-api` 在 HTTP 402、403、429 中仅将同时具有 `type=usage_limit_reached` 和 `code=spend_limit_reached` 的网关响应映射为支出上限。流内缺少有效 code 时识别 `insufficient_quota` 和 `usage_not_included` 类型，仍优先处理具体错误码。对应的 API 库测试和 Core 重试回归在本机通过，提交和真实服务验收状态见 [CORE-021](CORE-021-upstream-0180-merge-compatibility.md)。
