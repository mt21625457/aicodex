# AICodex 内核 Bug 记录

本目录维护内核故障的根因、兼容约束与回归入口，作为后续修复和代码审查的检查依据。应用 UI 的故障记录不能代替本目录的内核协议约束。

## 索引

| 编号 | 问题 | 状态 | 影响范围 |
| --- | --- | --- | --- |
| [CORE-001](CORE-001-reserved-wait-schema-history.md) | 保留等待工具 schema 漂移、旧会话升级后仍失败、流内参数错误被重试 | 源码及运行验证通过；用户安装验收待完成 | 工具定义、历史请求、SSE、错误协议 |
| [CORE-002](CORE-002-compaction-recovery-budget.md) | 压缩恢复预算与诊断 | 本地聚焦通过，安装与真实链路待验收 | 压缩、重试、错误协议 |
| [CORE-003](CORE-003-atomic-update-deprecation.md) | Rust 1.99 原子更新 API 弃用警告 | 编译及聚焦测试通过 | 诊断计数、直接工具调用计数 |
| [CORE-004](CORE-004-sccache-cached-probe-failure.md) | Cargo 复用 sccache 编译器探测失败 | 本机对照越过原错误，完整构建待验收 | 构建环境、编译器信息缓存 |
| [CORE-005](CORE-005-build-diagnostic-noise.md) | sccache 调试日志重放与 TUI 宏警告 | Python 回归通过，Rust 编译交由用户 | 构建输出、TUI 宏调用 |
| [CORE-006](CORE-006-upstream-0169-merge-compatibility.md) | 0.169.0 合并接口兼容与 SDK 测试隔离 | 当前修复先提交；完整验收未通过，测试停止 | 会话路由、认证、压缩、协议与测试 |
| [CORE-007](CORE-007-stream-recovery-visibility.md) | 首次断流提示缺失、恢复预算与默认流超时 | 源码及聚焦 55 项通过，安装待验收 | 默认 provider、Responses 重试 |
| [CORE-008](CORE-008-upstream-0171-merge-compatibility.md) | 合并 0.171.0 后接口、模型目录和验收夹具兼容 | 全量已执行，发布验收受 V8 资产阻塞 | 内核、协议、模型目录、持久化与发布 |
| [CORE-009](CORE-009-client-tool-search-call-protocol.md) | 客户端工具搜索被编码为普通函数 | 源码修复；真实网关及安装验收待完成 | 工具路由、响应协议、历史回放 |
| [CORE-010](CORE-010-upstream-0172-merge-compatibility.md) | 合并 0.172.0 后接口、协议产物和回归夹具兼容 | 工作区编译和本机聚焦回归通过，安装验收待完成 | Responses、会话恢复、持久化与 SDK |
| [CORE-011](CORE-011-upstream-0175-merge-compatibility.md) | 合并 0.175.0 时工具命名、会话回放和客户端契约迁移 | 本机验证记录见详情 | 内核、传输、App Server、TUI 与 SDK |
| [CORE-012](CORE-012-upstream-0177-merge-compatibility.md) | 合并 0.177.3 时兼容本地内核、客户端及发布契约 | 本机验证记录见详情 | 内核、App Server、TUI、SDK 与发布 |
| [CORE-013](CORE-013-mcp-conformance.md) | MCP 兼容性套件的 28 项失败和审查套件的 26 项失败 | 两套本机验收通过 | MCP 目录、交互表单、多轮输入和 OAuth |
| [CORE-014](CORE-014-memory-consolidation-delegation.md) | 记忆整理继承普通会话的委派能力 | 已修复，安装待验收 | 后台整理与工具选择 |
| [CORE-015](CORE-015-patch-log-privacy.md) | 补丁校验日志泄露目标路径和代码内容 | 已修复，安装待验收 | 工具分发、日志与反馈 |
| [CORE-016](CORE-016-model-catalog-etag-refresh.md) | 共享模型目录收到并发变更提示后重复刷新 | 已修复，真实网关待验收 | 模型目录与后台刷新 |
| [CORE-017](CORE-017-mcp-startup-and-status.md) | 同线程 MCP 状态查询重复握手及启动结果丢失 | 已修复，真实服务待验收 | MCP 状态查询与启动诊断 |
| [CORE-018](CORE-018-optional-request-warning-privacy.md) | 额度详情与分析事件的失败日志暴露原始内容 | 已修复，真实服务待验收 | 分析事件与额度详情 |
| [CORE-019](CORE-019-remote-plugin-bundle-retry.md) | 插件包下载在响应中断后缺少有限重读 | 已修复，真实下载待验收 | 远程插件包 |
| [CORE-020](CORE-020-guardian-current-model.md) | 桌面自动审批使用与发起动作不同的模型 | 已修复，实机服务待验收 | Guardian 同步审批、异步评分、后台取证和回合内切换 |
| [CORE-021](CORE-021-upstream-0180-merge-compatibility.md) | 0.180.0 合并中的协议、会话、工具及发布兼容 | 复审修复及本机回归通过，真实网关与安装待验收 | Core、App Server、MCP、Exec、SDK、TUI 与发布 |
| [CORE-022](CORE-022-desktop-wake.md) | 桌面睡眠后复用失效连接 | 本机回归通过，实际休眠和安装验收待完成 | stdio、连接池、连接退避 |
| [CORE-023](CORE-023-legacy-dynamic-tool-history.md) | 旧格式历史恢复和分支丢失动态工具完成项 | 源码与本机 CLI 验证通过，未发布 | Rollout、App Server、动态工具 |
| [CORE-024](CORE-024-model-switch-compaction-balance.md) | 旧模型余额不足阻断切换前压缩 | 本机聚焦通过，网关与安装待验收 | 本地压缩、Responses、会话恢复 |
| [CORE-025](CORE-025-token-budget-unsampled-input.md) | TokenBudget 首次采样前重置窗口丢弃新输入 | 本机回归通过，网关与安装待验收 | 轮前压缩、窗口重置、剩余用量提醒 |

## 记录和关闭要求

1. 每个问题使用稳定编号 `CORE-NNN` 和独立 Markdown 文件；保留已分配编号，新增记录同步索引。
2. 写清症状、触发条件、已观察证据、责任层与修复边界；区分已验证、推断和未验证，不把多个不同原因的失败合并解释。
3. 给出能在旧行为下失败的聚焦测试、对应源码入口和可执行验证命令；协议升级同时列出新会话与旧数据恢复场景。
4. 记录修复提交与验证范围。源码、集成、真实服务、安装验收分别说明；不能把新会话 smoke、HTTP 200 或打包成功当成全链路通过。
5. 禁止提交令牌、认证头、真实聊天或用户数据副本。使用合成 fixture；真实数据只在已授权范围内使用。
6. 根因或验收状态有新证据时更新原记录；后续扩展不得删除仍有效的回归保护。
