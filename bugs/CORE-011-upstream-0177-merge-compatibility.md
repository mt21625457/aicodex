# CORE-011：0.177.3 合并兼容

`dev` 合并前为 `897a8e7b58`，上游同步提交为 `07cb4ca35c`。Git 初始报告 165 个冲突路径（其中 106 个是 core 场景快照）。沿用产品版本 `0.2.13` 和 Cargo 工作区版本 `0.2.11`。可用 `git log --first-parent --diff-merges=first-parent -- bugs/CORE-011-upstream-0177-merge-compatibility.md` 定位修复提交。

## 复审核实的问题

- Linux x86-64 发布流程的新 QEMU 启动检查使用 `./codex`，但 Cargo 和 Bazel 发布产物均为 `aicodex`。该步骤现运行 `./aicodex`，并为每个 CPU 用例设置同一临时的 AICodex、兼容和 SQLite home。
- 终端启动的临时目录提示要求改 `CODEX_HOME`。本地配置优先读取 `AICODEX_HOME`，只修改后者的低优先级兼容变量不能覆盖已有值。提示现指向 `AICODEX_HOME`，目录校验策略不变。
- TypeScript SDK 的 `run()` 原先取最后一条助手消息，不区分上游新增的消息阶段。现在首选明确的最终回答，未分类消息只用于兼容旧构件；进度及部分回答仍保留在条目中。SDK 的包自引用和示例命令继续使用 AICodex 名称；测试不继承真实模型凭据或应用 home。
- 历史回合省略 `itemsView` 时，Python 契约生成器把 JSON 默认值 `"full"` 当成运行时字符串，严格序列化失败。现在只对两个回合模型生成类型正确的枚举默认值，保留线上的 `"full"`，不改变其他字段的默认值。回合元数据页仍只在实验协议中公布。
- 未进入索引的实时线程可以从打开的存储读取历史。没有 rollout 的线程允许普通分页返回空页，但精确查询不存在的回合应返回 `InvalidRequest`。回归分别覆盖两种入口。Rollout 保留两种持久化模式，与上游一样限制 MCP 参数、结果和错误内容的大小。
- 上游新模型同时声明 `supports_reasoning_summary_parameter` 和历史别名 `supports_reasoning_summaries`，导致目录反序列化报重复字段。内置目录移除重复别名；远端、配置和缓存目录兼容两种拼写，规范字段优先。
- 上游 Guardian 弹性预算会把应整体保留的推理条目截断。纯文本和 JSON 投影现保留完整条目；总预算不足时整条省略并计入省略量。
- MCP conformance 和新增 OAuth 测试原先只覆盖 `CODEX_HOME`，可能继承优先级更高的宿主路径。已统一隔离相关目录，模型凭据不进入 conformance 夹具。

## 合并复审与回归入口

- 上游把采样、远程压缩和本地压缩的重试收敛到 `core/src/responses_retry.rs`。本地压缩仍受总时限、空闲窗口和退避预算约束。纯 HTTP 模型用完次数后不再触发一次多余的传输切换，也不会关闭同一网关后续 GPT 的 WebSocket。回归覆盖 `exhausted_http_model_preserves_gpt_websockets_and_server_advice` 和 `notification_delay_cannot_admit_retry_after_budget_expires`。
- 在 `core/src/client.rs` 收到错误或完成事件后结束交付，避免拦截器追加的完成帧发布已失败的暂存输出。模型目录覆盖内置声明时，仅将已知保留等待工具的旧 `integer` 参数类型修正为 `number`。外部命名空间和未知类型保留原值。见 `client_rejection_discards_provisional_events_and_trailing_completion`、`wait_timeout_repairs_only_reserved_legacy_catalog_parameters` 和 [CORE-001](CORE-001-reserved-wait-schema-history.md)。
- 本地压缩在音频超限后裁减请求副本。随后发生断流时继续使用裁减过的副本。正常采样不能因并发输入吞掉已确定的音频拒绝。新追加的音频沿用测量时长。见 `audio_limit_during_compaction_retries_the_private_prompt`、`instant_interrupt_preserves_delayed_http_audio_rejection` 和 `history_sums_measured_and_unknown_file_audio`。
- App Server 原先只校验启动时的提供方。显式选择其他提供方或在后续回合沿用它时可能绕过当前托管限制。现在核对当前和目标路由，包括 DeepSeek 重映射后的路由。独立调试版 App Server 在隔离策略及双回环服务下复现旧实现错误发出 1 次请求。修复后 `turn/start` 和 `turn/startIfIdle` 在显式选择及沿用受限路由时均返回 `modelProviderPolicyConflict`，允许的改选仍成功。调试策略注入只用于独立服务入口。
- 临时推理强度不应覆盖恢复索引中的持久偏好。旧回合开始记录缺少 `client_turn_id` 时，回放和 SQLite 投影可从同一回合终态补齐，已有 ID 优先。未改表结构，未回填已完成的缓存。见 `thread_metadata_tracks_durable_effort_across_provider_changes`、`terminal_events_only_fill_missing_client_turn_ids_on_matching_turns` 和 `recovered_abort_fills_only_missing_client_turn_ids`。
- 搜索短提示与标准提示共用相同的多来源引用要求。Code Mode 的 `IntersectSiblings` 对引用和同级约束按组合语义渲染，保留允许的 `null`，旧模式不变。
- CLI 阻止 `.env` 重定向 `AICODEX_HOME` 或默认的 `HOME`，并阻止恢复启动时清除的终端令牌。Windows npm 子进程启动时按不区分大小写的键清除终端令牌。SDK、MCP 和包内测试隔离工作负载身份变量。TypeScript 流式示例保留管道的连续输入，消息阶段由本地 CLI 集成回归验证。

## 全量测试与出站复查发现的问题

- 采样层把参数拒绝明确归入终态后，历史压缩接口返回的无结构化原因的 HTTP 400 也无法再改用用户已选的新模型。兼容边界和测试见 [CORE-002](CORE-002-compaction-recovery-budget.md)。该处理不改变网络重试次数或延长压缩预算。
- 在 `turn/start` 同时提供顶层模型和协作模式时，实际模型按协作设置生效，但网关路由曾按顶层模型决定。现在从同一有效模型选择路由。使用两个本地 HTTP 服务和相反的组合，核对了发出请求的服务及请求模型。回归入口为 `turn_start_routes_gateway_by_collaboration_model_before_sparse_model`。
- 独立审查沿用切换后的提供方却传入启动模型。现在沿用与受管配置检查一致的路由，缺省使用父会话当前模型，显式 `review_model` 仍优先。如果检查期间提供方变更则取消本次提交。见 `review_start_with_detached_delivery_returns_new_thread_id`。实际调试进程的默认继承和显式覆盖均只访问切换后的模拟服务。
- 新的 `message_user`、`goals` 命名空间破坏了旧 Grok 会话的平级函数约定。同步与异步用户请求、权限请求及持久模式提示按实际名称构建。三个保留目标函数只在 Grok 上平铺，执行时恢复目标扩展的内部名称，以保留策略、计费与同名冲突检查。覆盖 `legacy_grok_resume_exposes_v1_collaboration_as_top_level_functions`、`grok_remote_model_exposes_plain_multi_agent_v2_tools` 和 `grok_plain_goal_tools_keep_the_extension_identity_on_name_collisions`。
- 目标工具完成后才到达的用量事件会漏过该步的预算检查。模拟服务曾稳定多收到一次请求。目标扩展记录本步有效工具和目标，增量用量到达时对同一目标补结算，复用原有串行记账和停止去重。新步骤清除标记。见 `late_usage_can_stop_only_the_step_with_a_counted_tool` 和 App Server 的 Grok 预算测试。
- 本地上下文估算曾重复投递上一笔提供方用量，导致父目标重复累计子代理用量。现在只有记录提供方用量时才通知用量扩展，本地估算继续更新上下文并保留计数事件。回归 `local_context_estimates_do_not_replay_provider_usage_to_extensions` 记录 23 个输入 token 后，连续在有、无流式用量的情况下刷新估算，累计仍是 23。目标工具的分发、开始、完成及取消回调统一使用注册时的逻辑身份，历史仍保留实际出站名称。
- 合成完整历史中的子代理可继承父级发起调用。测试按回合代理身份区分请求。MCP 可选启动在构建夹具时就开始计时，原有 250 毫秒窗口在高负载下会先于检查结束，现与同组保持一致，仍验证 100 毫秒内未完成和最终的服务端超时。两处 MCP 资源测试显式隔离 SQLite 路径。快照更新核对了工具声明、提示和衍生指纹。

## V8 构件

复现了 [CORE-010](CORE-010-upstream-0175-merge-compatibility.md) 的 TypedArray ABI 失败。macOS ARM64 的 152.2.0 发布绑定将内联存储上限声明为 0，配套静态库实际为 64。仓库的 `scripts/codex_package/v8.py` 在校验原始文件后，仅为版本、平台和两份摘要全部匹配的构件生成单独的绑定。派生文件也验证固定摘要。原件、用户显式覆盖、其他平台和 ABI 断言保持不变。

通过仓库构建入口取得资产路径后，`cargo test --locked --offline -p codex-v8-poc` 中的 `reads_typed_array_contents_with_the_compiled_binding_size` 从失败转为通过。共 9 项通过，另外 2 项 CppGC 用例按原有声明忽略。该修复只处理 TypedArray 上限，未验证 CppGC ABI。

## 早期分模块验证

- `cargo metadata --locked --offline --format-version 1 --filter-platform aarch64-apple-darwin` 解析 181 个 workspace 成员。1342 个外部依赖的身份与校验和与上游锁一致；本地 `codex-web-search` 和 `codex-web-search-extension` 均保留。
- pnpm `--frozen-lockfile` 安装在隔离目录完成，依赖脚本未执行，供应链策略保持启用。
- Rust 协议、Guardian 上下文、线程存储和 Rollout 各通过 395、84、311、178 项。App Server 协议 359 项通过，1 个生成入口按设计忽略；另行运行稳定及实验协议生成入口。Python SDK 聚焦 141 项、TypeScript SDK 聚焦 25 项、MCP conformance 夹具 239 项通过。
- Responses API 319 项单测和 40 项集成通过；模型提供方 145 项单测通过。API 首轮沙箱内有 24 项因禁止绑定回环端口失败；授权后在隔离 home 重跑通过。测试保留 [CORE-001](CORE-001-reserved-wait-schema-history.md) 的流内参数错误终态和专用错误分类。
- API 与 RMCP 联合测试共 798 项通过、9 项按配置跳过，包括 OAuth 存储被禁用时对实际存储位置的检查。Analytics 与执行协议各通过 139、31 项。配置、功能开关、提供方信息、模型目录、协议和工具六组共 1252 项通过；重新生成的配置 JSON Schema 与仓库产物逐字节一致。
- `cargo test --locked --offline -p codex-arg0 --lib` 通过 9 项；GitHub 脚本 78 项通过、1 项跳过。Linux 发布步骤已验证 Bash 语法，并用替身检查两个 CPU 分支调用正确的程序和隔离目录；未执行真实 Linux QEMU 发布流程。
- 真实服务、发布构件和安装后验收不由以上源码和合成测试替代。

## 工作区复验

- 从合并索引核对 165 个冲突路径，未遗留冲突标记或未合并条目。`git diff --cached --check` 和 `just fmt-check` 通过。`build.py` 与 `scripts/test_build_pnpm.py` 随仓库格式检查调整了排版，比较 Python 语法树确认语义未变。
- 在 `codex-rs` 使用已校验的 V8 构件、独立 home 和可绑定本地端口的环境。`cargo check --workspace --tests --locked --offline`、`cargo clippy --workspace --tests --locked --offline --no-deps` 均通过，仍有较大的错误枚举及调试构件链接器警告。`cargo test --workspace --doc --locked --offline --no-fail-fast` 通过 2 项，忽略 3 项。
- 最初单组运行在 5663 项时中止并排查了夹具隔离，未计入通过数。随后分组跑完 27400 项，20 项内核失败和 5 项临时目录相关失败均有复验。执行服务的证书读权限用例不能放在 macOS 沙箱默认可读的公共临时目录中。迁移夹具需避开多重分隔符的目录名。第二轮执行服务有两项套接字用例超过 Unix 路径长度上限，缩短系统临时子目录名后，使用同一批测试程序重跑该服务全部 796 项通过，原权限及套接字断言保持不变。
- 并发运行时，首轮一项登录存储检查和复验的两项实时会话、双执行服务检查曾在断言通过后报告输出管道未及时关闭。关联的 10 个用例使用复验构件串行运行 3 轮，全部通过且均未再报告该警告。未证明重负载下一定不会再出现。
- 最终工作区使用同一份 Nextest 构件清单，按包分组，指定 `--profile local --no-fail-fast --retries 0` 和 `INSTA_UPDATE=no`。核对 343 个测试构件，以构件名及测试名去重，合并上述执行服务整组及管道警告复验后，27410 项通过、85 项按配置或平台跳过。分项为 Core 7065、App Server 2429、TUI 6905、执行服务 796、CLI 601、其余 9614。包含 Responses API 320 项单元测试和 40 项集成测试。首轮 20 项内核失败全部通过。

## 本机运行与包内验收

- 最终 macOS ARM64 调试构件的 SHA-256 前 12 位为 CLI `2b9a5d35e8ab` 和独立 App Server `bbe1213a3b0c`。CLI 显示 `codex-cli 0.2.11`。新会话、两次历史恢复和 HTTP 200 流内拒绝的真实出站检查详见 [CORE-001](CORE-001-reserved-wait-schema-history.md)。App Server 的 JSON-RPC 启动、重启恢复及模型和提供方别名回放通过。
- 隔离的真实 App Server 进程按五组时序接收 Grok 平级工具调用和完成帧。预算 25、计入 30 时，均只请求两次，回合中断，目标状态为 `budgetLimited`。后续请求中的已有调用仍是平级名称。四种受管路由拒绝、允许的改选、双向协作模型选择及两种独立审查模型选择均在本机回环服务核对。
- TypeScript SDK 62 项通过，Python SDK 333 项通过、38 项跳过。独立临时环境安装 npm 包和 Python wheel，使用合并后的 CLI 验证跨进程恢复。Python 另验证两轮完整视图、分叉和默认固定运行时 0.153.4。
- MCP 标准兼容性测试 6 个场景通过 4 个，保留 28 个已知失败检查。审查套件通过 160/186，保留 26 个已知失败检查，修复基线中 4 项。两套原始结果均未全过。相对各自既有基线，新增失败、缺失检查、配置错误均为 0。未改基线。
  - 2026-12-12 后续修复见 [CORE-012](CORE-012-mcp-conformance.md)。在同一版上游测试和原有基线上，以上 54 项均已通过。
- 配置 JSON 和 App Server 稳定及实验协议生成结果与仓库产物一致。终端 UI 夹具与渲染检查覆盖 161 个变体和 1312 次检查，附带 Python 测试 15 项通过。仓库 Python 脚本回归 477 项通过、1 项跳过。Node 启动器本机 2 项通过、2 项 Windows 专用测试跳过。
- CLI 和 App Server 分别以 gzip、zstd 打包。每种格式包内通过 10 项，按平台跳过 2 项 Linux 或 Windows 调试符号测试。四份归档共 12 个二进制条目与对应的打包输入逐一核对 SHA-256。通过安装器把 gzip CLI 安装到一次性目录，核对 CLI 及相邻宿主摘要并运行 Code Mode 回环会话。调试构件仅验证函数名，未验证源代码行号。
- 测试只使用合成配置、隔离目录及本机模拟服务。没有使用真实账号和模型服务，没有覆盖其他操作系统的原生运行、签名发布包、现有用户安装或生产部署。
