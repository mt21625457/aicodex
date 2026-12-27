# CORE-023 旧格式历史恢复和分支时丢失动态工具完成项

- 状态为源码和本机 CLI 验证通过，待发布。修复随引入本记录的提交 `fix: 修复桌面唤醒连接恢复和动态工具历史` 保存。
- 验证基线为 `91bb23a479ae`。使用合成工具、临时用户目录和回环模型服务。

## 复现和责任层

以 `legacy` 和 `paginated` 分别创建会话，成功调用动态工具后关闭引擎。重启、恢复和创建分支后，检查 `thread/turns/list` 以及 `thread/read` 中原始轮次的调用标识和输出。

`legacy` 下原调用的完成项缺失，恢复与分支的 8 项断言失败。`paginated` 下未复现。问题可以直连 app-server 复现。`codex-rs/rollout/src/policy.rs` 的 `persisted_item_completed_event` 在旧格式下过滤掉 `TurnItem::DynamicToolCall`，首次写入就失去了类型和结果，完整历史读取还会再次过滤。

## 修复与约束

旧格式保留动态工具的类型化完成项。精简写入与完整重放均保留调用 ID、参数、状态、结果和耗时。完整读取继续兼容已落盘的旧式 `DynamicToolCallResponse`。只有原始函数调用与输出的旧轮次缺少足够的信息来恢复动态工具完成项。修复保留旧会话原始记录、工具公开契约和运行策略。

## 回归

- 在 `codex-rs` 执行 `cargo test --locked -p codex-rollout`。`limited_history_keeps_typed_dynamic_tool_results_in_both_formats` 在修复前首次写入断言失败，修复后 198 项通过。成功和失败结果都经两种格式的首次写入及再次读取校验。
- 使用 `cargo build --locked -p codex-cli --bin aicodex` 构建 CLI。在配套桌面仓库的 `aicodex-app/` 内，设置 `AICODEX_DYNAMIC_TEST_BINARY` 为该 CLI 绝对路径，执行 `npm run test:dynamic-tools:app-server` 和 `npm run test:browser:app-server-image`。本地动态工具 30 项、图片 6 项和纯文本模型 5 项通过。
- 隔离修复副本与独立仓库工作区分别执行 198 项 rollout 测试和上述 41 项 CLI 配套验收，均通过。隔离副本还通过 112 项 Core 等待及客户端回归、339 项 API 库测试。
- 代码审核补充了成功及失败记录的 rollout JSON 编解码断言，并核对两种历史格式中的文本、图片和音频字段在完整重投影后保持一致。最终回归使用 `cargo nextest run --locked --offline -p codex-rollout --lib --retries 0`，198 项通过。
- 用最终源码构建的调试 CLI 复跑配套桌面的 30 项动态工具、6 项图片和 5 项纯文本模型用例，全部通过。调试构件的 SHA-256 前缀为 `cf583e9c0ca3`。
- 未做生产模型推理、打包或安装后验收。
