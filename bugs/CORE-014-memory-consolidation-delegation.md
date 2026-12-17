# CORE-014 记忆整理线程继承了子任务委派能力

P1，随 CORE-014 至 CORE-019 内核修复提交。

## 症状与证据

记忆目录下的后台任务尝试使用 `spawn_agent`，日志出现找不到父线程的错误。另有三个子任务产生了持续的未知线程路由告警。仅凭路由告警不能断定聊天丢失，也不能将其他来源的未知线程自动归入记忆整理。

## 原因与边界

`codex-rs/memories/write/src/phase2.rs` 会复制父配置并创建临时线程。只清除 `Collab` 时，`codex-rs/core/src/config/mod.rs` 中的 `multi_agent_version_override` 仍可选择 V2 运行时。关闭 V2 后，若 `agents_enabled` 为真，模型声明也可再次启用委派。

整理线程的私有配置同时禁用这两个入口和 `Collab`。若托管要求强制开启 V2，配置归一化后仍有委派能力，以 `failed_delegation_policy` 结束本次整理并记录失败原因。沙箱权限冲突保留 `failed_sandbox_policy` 分类。普通会话、父配置、历史和公开工具 schema 保持原样。

## 回归与验收

在 `codex-rs/` 执行：

```sh
cargo test --offline -p codex-memories-write --lib phase2
```

`phase2_delegation_tests.rs` 在临时目录使用回环模型，分别覆盖父级 V2 开启且代理开关关闭、模型指定 V3 两种入口。检查整理线程实际选定的版本、出站工具列表和父配置；另覆盖托管要求锁定 V2 时拒绝启动。旧行为可以发出含委派工具的请求，或在配置冲突时继续创建线程。

本机 `phase2` 聚焦回归 14 项通过，随后 `codex-memories-write` 全部 57 项库测试通过。真实模型、候选包与用户安装后的运行待核验。
