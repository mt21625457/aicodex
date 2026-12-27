# CORE-021 合并 Codex 0.180.0 后的兼容性

本次合并提交的第一父提交为 `dev` 的 `b24cefd1cd`，第二父提交为本地 `main` 的 `2634823702`，共同祖先为 `166527394e`。最初有 155 个未合并路径。合并提交包含下列兼容性修复和复审改动，可用 `git log --merges --oneline --grep=CORE-021` 定位。保留产品版本 `0.2.15`、工作区版本 `0.2.11` 和两个独立的搜索包。离线元数据解析得到 183 个工作区成员，锁文件中 1,350 条外部依赖记录与 `main` 一致。

## 复审发现与修复

### 请求、恢复和凭据

- 上游改用步骤级模型并重构预热和连接复用。旧的启动客户端可能在提供方切换后继续预热，纯 HTTP 模型也可能尝试预连接。现在检查实际选择的提供方与模型，连接降级和恢复只影响对应客户端。切到显式配置的网关 OAuth 时使用线程认证上下文，普通第三方提供方保持隔离。见 `provider_switch_uses_thread_credentials_only_for_gateway_oauth` 和 `history_prewarm_checks_the_selected_provider_and_model`。
- WebSocket 握手后校验凭据归属原先依赖是否安装了预算扩展。历史预热和无扩展请求会跳过检查。现将校验移到可选预算检查之后。握手期间换账号时，旧连接不收输入，新连接只收一次，见 `websocket_rechecks_owner_after_handshake`。
- 握手 426 可能同时带明确的 `x-should-retry: false`。原回退路径直接发起 HTTP 请求。现在优先遵守禁重试声明，普通 426 仍按已有逻辑回退。明确额度耗尽、不可用套餐和网关支出上限不会通过追加输入或换模型压缩发起重复请求。HTTP、SSE 和 WebSocket 区分支出上限、普通限流和容量不足，诊断日志不记录敏感响应正文。见 [CORE-007](CORE-007-stream-recovery-visibility.md)。
- 上游改为异步启动预热，原工具搜索夹具可能把预热回包交给正式请求。测试显式等待预热，再分别验证原生搜索的增量续传和别名调用的成对完整回放。见 [CORE-009](CORE-009-client-tool-search-call-protocol.md)。

### 会话、工具与审批

- 旧的回合快照可能在切换步骤模型后继续影响压缩和工具返回的剩余上下文。现在以实际步骤计算窗口、预算和搜索后端。预留中的输入不会转交另一个已注册任务，普通控制器在压缩期间中断时保留初始输入，避免把客户端将重发的未确认追问写入历史。中断的压缩响应不能作为完整摘要安装。
- 只有异步提交钩子时，压缩中断也会丢失首条消息。`hook_runtime::inspect_pending_input` 原先将所有未运行的钩子都视为可能阻止提交。现在中断时不启动新钩子，普通控制器可保存只有异步钩子的初始消息。同步或混合钩子仍需重发，由宿主控制准入时也保留重发要求。见 `interrupted_controller_prompt_respects_blocking_submit_hooks` 和 `interrupted_prompt_does_not_schedule_async_submit_hook`。
- 内置搜索和普通动态工具同名时曾重复注册。严格模式返回冲突，宽松模式只保留启用的内置实现。内置搜索关闭时保留动态函数，外部命名空间不变。显式隔离线程不再附带普通会话的上下文续接提示。
- Guardian 缓存需区分模型重选与操作被撤销。模型变化只使旧评分失效，历史重置仍撤销操作。保持发起步骤的模型、服务档位和审批上下文，独立审查同样遵守隔离限制。配置保存时同步嵌套布尔字段，防止已关闭的开关被旧值覆盖。见 [CORE-020](CORE-020-guardian-current-model.md)。
- MCP 任务沿用连接身份与工具输入预算。OAuth 刷新遇到不接受的 scope 后，第二次尝试共享原截止时间。插件包下载拆出独立模块后，有限重读和隔离回归一起迁移，见 [CORE-019](CORE-019-remote-plugin-bundle-retry.md)。

### App Server、客户端与发行

- 终态事件和实时投影曾分两次更新，期间同一回合会同时显示活跃和已结束。现在在同一把锁内注销匹配的活跃回合，迟到的旧终态不会清掉新回合。分页恢复保留消息阶段、图片元数据和执行结果。分叉读取旧设置时保留 `TurnStarted`，避免回放陈旧权限。原始命令历史和旧事件合并沿用脱敏规则。
- TypeScript SDK 在 `turn.started` 时将最终答案初始化为空字符串，导致旧 CLI 没有阶段标记的回答无法回退。已复现两项失败。现在每轮独立清空回答候选，优先明确的最终回答，保留本轮无阶段回答兼容，同一运行中的用量继续累计。稳定和实验协议、Python SDK 以及配置 schema 均按合并后的定义重建。
- 上游 daemon 更新器引用了不同的发布源和程序名。现在按 AICodex 安装脚本选取包，保留旧入口迁移，校验待运行入口与包清单一致。发布脚本、语音包、签名及验签流程统一使用本地程序名和发布版本。沙箱目录测试保留 `.codex` 和 `.aicodex` 两个只读目录的保护。

## 回归入口

在 `codex-rs` 下使用合成数据、独立应用目录和本地模拟服务。涉及 macOS 进程身份、嵌套沙箱和目录监听的测试需允许相应系统操作。

```sh
export RUST_MIN_STACK=33554432
cargo check --locked --offline --workspace --tests
cargo test --locked --offline -p codex-core --lib wait_
cargo test --locked --offline -p codex-core --lib client_
cargo test --locked --offline -p codex-api --lib
cargo test --locked --offline -p codex-app-server-protocol --lib
cargo test --locked --offline -p codex-core --test all search_tool
cargo test --locked --offline -p codex-core --test all interrupt_during_pre_turn_compaction_network_wait_preserves_prompt
cargo test --locked --offline -p codex-core --lib host_admission_tests
cargo test --locked --offline -p codex-core --test all interrupt_before_sampling_preserves_prompt
cargo test --locked --offline -p codex-core --test all websocket_rechecks_owner_after_handshake
cargo test --locked --offline -p codex-app-server --test all isolated_dynamic_tools
cargo test --locked --offline -p codex-thread-store --lib fork_settings_keep_turn_boundaries_for_legacy_updates
```

## 本地结果

各轮测试有重叠，以下按验证范围记录。未执行全部工作区测试用例。

- `just fmt-check` 和全工作区 `cargo check --locked --offline --workspace --tests` 通过。生成 346 个 Rust 测试二进制。macOS 调试链接器提示部分构件的 `__eh_frame` 大于 16 MB，可能影响异常展开性能，链接成功。
- 合并期间的 Core 库测试通过 3,544 项，跳过 3 项。TUI 库测试通过 7,161 项，忽略 6 项，另有 7 项终端集成通过。App Server 协议库通过 412 项，随后新增和修改的回放、脱敏及安装入口测试均另行通过。
- 第二轮跨模块回归通过 2,840 项。最后一轮针对客户端、协议和会话运行 814 项，另运行压缩、技能和钩子相关的 486 项，均无重试通过。启用 `AICODEX_GUARDIAN_FOLLOW_MODEL=1` 后，审批模型切换相关的 8 项通过。
- MCP 官方矩阵通过 1,228 项，跳过 7 项，专项复核通过 186 项。Python SDK 本地测试通过 334 项，排除真实服务集成文件。TypeScript SDK 六组测试通过 66 项，MCP 一致性单独验证。

## 合并后多 agent 复审

复审以 `b24cefd1cd` 和 `2634823702` 的合并结果为准。初始暂存差异涉及 2,903 个文件，检查范围包括手工解决的冲突、自动合并和双方共同改动的路径。以下也包括在相同调用链上发现的既有问题。

### 复审发现与回归

| 责任层 | 触发条件和修复 | 聚焦测试 |
| --- | --- | --- |
| Core 客户端与 Guardian | 切换提供方会丢失 WebSocket 回退和冷却状态，子任务还可能继承其他路由的限制。现在单独保留最近一个备用提供方的回退状态与代次，跨轮不复用备用连接。子任务仅继承匹配路由的策略。 | `provider_switch_retains_cooldown_without_reusing_the_previous_turn`、`guardian_inherits_only_the_selected_providers_websocket_fallback` |
| Responses 与会话调度 | 401 授权恢复、超限裁剪和压缩可能绕过禁重试声明。现在在各重发入口检查终态，补齐网关支出上限和流内缺码的额度分类。重复上下文溢出仅通知一次失败，防止目标调度继续采样。见 [CORE-007](CORE-007-stream-recovery-visibility.md)。 | `unauthorized_with_retry_disabled_skips_auth_recovery`、`repeated_context_overflow_notifies_terminal_lifecycle_once` |
| Core 压缩 | 回合内切换模型后，压缩误用了最初的配置。本地与远程 v2 压缩统一使用发起步骤的模型、推理强度、窗口和预算提示。 | `foreground_compaction_uses_captured_step_model` |
| 历史与技能工具 | 旧 shell 调用缺少调用 ID 时恢复其配对关系，见 [CORE-001](CORE-001-reserved-wait-schema-history.md)。没有可用的发现入口时，仍直接暴露策略允许的技能。云技能下载拒绝空主文件、部分响应和长度不符的内容。 | `restored_local_shell_pair_survives_item_id_stripping`、`skill_tools_stay_direct_without_a_discovery_route`、`downloads_builtin_text_with_fresh_access_and_size_checks` |
| App Server 协议与线程存储 | 迟到的命令输出仅补缺失的脱敏文本，保留拒绝或失败状态。无完成时间的旧事件保留在历史中，避免重播。只有活动写入器确认尚未落盘的无分叉分页根线程允许空历史，定位、归档和真实文件缺失仍报错。 | `late_exec_output_only_fills_missing_text_after_failure`、`untimed_completion_stays_in_history_but_not_in_replay`、`indexed_live_thread_without_rollout` |
| 登录与 TUI | 工作区切换保留其他登录和元数据。受管策略读取失败时继续本地登出并提示授权清理未完成。状态栏优先显示显式网关额度，保留账户分析入口。反馈确认页说明近 72 小时跨会话日志范围，并按配置提示模型请求与响应共享。 | `saved_logins_sharing_a_workspace_remain_distinct`、`logout_reports_unreadable_saved_policy_but_accepts_personal_accounts`、`gateway_spend_precedes_account_quota_for_both_openai_login_methods`、反馈快照 |
| Exec 与内嵌 App Server | 恢复和分叉时首轮重复统计历史用量，工具事件也会遗漏。现在从已加载线程取累计基线，仅向本机 exec JSON 连接转发该线程允许的工具事件。目标续跑清除上轮错误。 | `json_usage_excludes_restored_tokens_on_resume_and_fork`、`json_reports_tool_attempts_after_resume_and_fork`、`exec_tool_events_are_thread_scoped_and_exclude_private_events` |
| Exec Server 与 MCP | 条件写入接入顺序写队列，非阻塞打开 FIFO 后执行普通文件检查。MCP 初始化、发现和跨轮重连沿用服务端的等待截止时间，受本地预算限制，成功后清理拒绝状态。 | `concurrent_dispatch_orders_file_mutations_without_blocking_reads`、`file_system_writes_reject_fifo_without_blocking`、`startup_retry_after`、`automatic_http_startup_retries_wait_for_both_server_and_local_deadlines` |

### 构建和发布

- 发布标签与 `AICODEX_VERSION` 一致时，四个构建任务在临时检出目录嵌入产品版本。包内检查核对两份清单和 CLI 版本。隔离副本模拟 `rust-v0.2.15`，执行 `cargo update --workspace --offline` 与锁定的 `cargo metadata` 后，183 个成员均为 `0.2.15`，1,350 条外部依赖逐条未变。开发工作区仍为 `0.2.11`。
- R2 元数据和构件下载使用触发仓库。原有 WinGet 和开发者网站任务指向上游产品，现限定在上游仓库运行。`latest-alpha-cli` 曾用固定的 Cargo 版本判断进度，旧发布可能覆盖新发布。现在比较目标分支的 `AICODEX_VERSION`，读取异常时停止更新。见 `ReleaseWorkflowTests`。
- macOS 验签避免修改只读 DMG。两个架构的 DotSlash 配置都使用 `bin/aicodex`。可选签名包先校验语音清单中的原入口，签名后更新启动器和移入应用包的二进制摘要，保留其余运行时文件的摘要。

### 复审验证结果

以下聚焦命令在仓库根目录执行。Rust 测试使用已有离线依赖与匹配的 V8 构件。仅对本机回环地址绕过代理。

```sh
export RUST_MIN_STACK=33554432
export NO_PROXY=localhost,127.0.0.1,::1 no_proxy=localhost,127.0.0.1,::1
just fmt-check
(
  cd codex-rs || exit 1
  cargo check --locked --offline --workspace --tests --keep-going
  cargo nextest run --locked --offline --profile local --retries 0 \
    -p codex-core -p codex-api -p codex-exec -p codex-exec-server \
    -p codex-app-server -p codex-app-server-protocol -p codex-thread-store \
    -p codex-mcp -p codex-rmcp-client -p codex-core-plugins -p codex-cli \
    -p codex-login -p codex-tui --lib --test all --test file_system_unix --test login \
    -E 'test(/local_shell|provider_switch_retains|guardian_inherits_only|retry_disabled|retry_suppression|context_overflow|foreground_compaction|quota_types_without|gateway_spend|frozen_cloud_skills|downloads_builtin_text|late_exec_output|untimed_completion|indexed_live_thread_without|workspace_switching|logout_|feedback|resume_and_fork|exec_tool_events|concurrent_dispatch_orders|fifo|retry_after|automatic_http_startup/)'
)
python3 -B .github/scripts/test_releases.py
python3 -B -m unittest discover -s .github/scripts/macos-signing -p 'test_*.py'
python3 -B -m unittest scripts.test_build scripts.test_build_cache scripts.test_build_storage_config
python3 -B -m unittest discover -s third_party/voice -p 'test_assemble_package.py'
CODEX_REPO_ROOT="$PWD" python3 -B -m unittest discover -s scripts/codex_package -p 'test_*.py'
```

- 格式检查和全工作区含测试目标的编译检查通过。实际复审比上述聚焦过滤器覆盖更多用例，含 8 个完整库测试集及相关集成测试。最终在 13 个包中选跑 6,769 项，无重试全部通过，13,792 项未选跑。首轮三个回环用例受系统代理影响，同一测试构件仅调整回环代理设置后通过。
- 并行运行曾出现一次网络策略追踪断言失败，另有两次 Nextest 在断言通过后报告输出管道关闭延迟。最终选跑中追踪断言通过，仍有一次管道告警。相关 5 项串行复测均通过且无告警，未确认并发下的触发原因。
- 本机 Python SDK 334 项、TypeScript SDK 六组 66 项通过。构建、签名、发布、语音和打包测试共 169 项通过。GitHub 上传与清理模拟要求 Bash 4.4 以上，本机 Bash 3.2 跳过该项。未执行真实服务集成和本轮 SDK 独立 MCP 一致性套件。

## 验收边界

本地 macOS ARM64 的 CLI 和独立 App Server 均用回环服务检查了新会话、同一个旧会话两次重启恢复及流内错误终态。详见 [CORE-001](CORE-001-reserved-wait-schema-history.md)。SDK、MCP 和发布脚本使用测试服务、合成构件或替身。未连接真实模型网关，未进行真实签名、公证、跨平台原生发布或用户安装版验收。
