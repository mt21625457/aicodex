# CORE-020 桌面自动审批使用与发起动作不同的模型

## 触发条件和影响

同时提供 DeepSeek 和 `gpt-5.6-luna` 的模型目录中，API Key 与命令认证会优先选择独立审批模型。目录可见不代表网关具有对应路由。回环实验中，主请求使用 DeepSeek，旧版审批请求却使用 Luna。模拟仅审批端返回 503 时，审批失败并拒绝执行，命令为 `declined`，没有退出码和进程。实际服务发生 503 的原因需由现场请求与网关记录确认。

## 选型和权限

- 桌面启动内核时设置 `AICODEX_GUARDIAN_FOLLOW_MODEL=1`。`ext/guardian-reviewer/src/model.rs` 在进程内只读一次。未设置时保留独立 CLI 的审批策略。
- `core/src/guardian/reviewer_config.rs` 以发起动作的步骤模型为准。继承路由的内部审批会话固定该模型标识、目录元数据和步骤服务档位。专用受管路由只选模一次，用同一标识完成校验与请求。若要求的模型与发起动作的模型冲突，拒绝自动审批。专用额度标记仍受后端与模型资格限制。
- `core/src/session/step_activation.rs` 允许同模型审批随步骤改变，同时检查切换前后的安全策略和有效拒绝阈值。评分缓存、拒绝说明与审计归因均须对应发起动作的模型。同步审批的缓存复核在读取根证据和历史之后再次检查模型快照。
- `ext/guardian-v2/src/async_scorer` 使用发起动作的模型元数据判定审批策略。异步评分只在发起步骤与线程评分上下文一致时复用，身份变化时回到同步审批。普通模型使用兼容的请求内容和传输方式，并按支持的输入类型和上下文预算取证。桌面策略只接受完整终态的评分。
- `ext/guardian-v3/src/housekeeper_sampler.rs` 从同一设置快照读取模型、供应商与服务档位，并在同一批次重试时固定这些设置。模型或供应商变化时重建专用会话，清理旧模型的私有上下文。空批仍按原规则推进游标，发出的非持久化请求复用核心的历史处理规则。

## 回归

在 `codex-rs` 下使用隔离的 HOME 执行，保留 Cargo、Rustup 工具链目录，允许本地回环。未标注开关时清除该环境变量，避免将桌面策略施加到独立 CLI 兼容测试。

```sh
cargo test --locked --offline -p codex-core -p codex-api --lib
cargo test --locked --offline -p codex-guardian-reviewer -p codex-extension-api -p codex-guardian-v2 -p codex-guardian-v3
cargo test --locked --offline -p codex-core -p codex-app-server --test all -- guardian
AICODEX_GUARDIAN_FOLLOW_MODEL=1 cargo test --locked --offline -p codex-core --lib guardian::reviewer_config::tests
AICODEX_GUARDIAN_FOLLOW_MODEL=1 cargo test --locked --offline -p codex-core --lib desktop_review_follows_step spawned_guardian_preserves_issuing_model_metadata
AICODEX_GUARDIAN_FOLLOW_MODEL=1 cargo test --locked --offline -p codex-core --test all -- guardian_review::guardian_session_inherits_parent_http_fallback guardian_review::guardian_custom_gateway_selects_reviewer_by_catalog_origin
AICODEX_GUARDIAN_FOLLOW_MODEL=1 cargo test --locked --offline -p codex-guardian-v3 --lib public_housekeeper_routes_two_batches_across_live_model_switch
```

`active_review_keeps_issuing_step_even_when_preferred_model_is_available` 覆盖目录存在其他模型、显式跨模型覆盖和目录外自定义模型。`desktop_classifier_tracks_tool_model_and_rejects_stale_scores` 覆盖同名快照变化、步骤服务档位和完整响应评分。`active_deepseek_turn_keeps_its_route_when_future_defaults_change` 验证运行中的取证继续使用本回合的供应商与服务档位。桌面端配套脚本 `e2e/guardian-current-model.mjs --raw-catalog` 同时核对主请求、全部审批重试、终态和执行文件。旧引擎在同一原始目录下会发出错误的模型标识。失败重试不能执行命令，人工审批不能发出 Guardian 请求。

## 验收范围

初版实现的 macOS arm64 隔离测试中，核心库与 API 库分别通过 3411 和 320 项，含 CORE-001 的等待工具和历史客户端回归。审批扩展与扩展接口通过 306 项。按 `guardian` 过滤的 App Server 与核心集成分别通过 156 和 440 项。12 项按项目条件忽略，含 9 项依赖 Linux 可信代理、2 项暂停的完整性检查及 1 项手工性能对照。开启桌面策略后验证了核心选型、V3 公共入口同回合切换及不同后端的 HTTP 请求归因。

初版修复配套编译的 0.2.15 内核与 Code Mode 宿主使用合成凭据和本机回环服务，桌面后端在受管目录与原始目录各完成 17 个场景。每组 47 次自动审批请求均与对应动作的模型标识一致，包含带命名空间、目录外模型以及 503 重试。人工审批保持零模型调用。发布、安装及外部服务可用性须独立核对。

引入本记录的提交为 `fix: 修复 Guardian 审批与取证模型路由`。审核修正后的最终源码在 macOS arm64 隔离环境中通过 1,454 项默认模式回归，包含 CORE-001、审批扩展与核心和 App Server 的 Guardian 集成用例。开启桌面策略后，19 项聚焦回归全部通过，覆盖实际请求模型、同步审查元数据、异步评分终态及后台取证切换。两组均使用合成数据和本机回环，真实网关、发行包及安装后验收待完成。
