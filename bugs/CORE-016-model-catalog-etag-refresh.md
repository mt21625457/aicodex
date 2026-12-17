# CORE-016 模型目录 ETag 跨会话重复刷新

## 现象与边界

运行日志多次记录 `failed to refresh available models: request timed out`。内核在 `core/src/session/turn.rs` 处理变更提示时交给后台任务。采样 span 本身无法证明流式生成同步等待了目录请求，也无法从旧错误文案判定每次超时的触发来源或远端超时原因。

## 触发与修复

- `core/src/models_refresh_background.rs` 按线程、目录、认证代次和 ETag 限频，多个线程或变化的提示可分别获准。共享目录管理器之前没有合并默认目录的并发提示，显式提供方在 ETag 检查后也先解锁再刷新。超时不会发布新快照，后续提示仍可能重复请求。
- `models-manager/src/etag_refresh.rs` 在一个管理器内协调后台提示，等待者重新核验身份、认证代次和目录快照。按提示到达顺序合并重叠的相同提示，端点未返回 ETag 时也成立。超时退避 30 秒，限同身份、认证代次、网络策略与快照代次。发布新目录或授权拒绝清空目录时推进代次，旧超时不影响失效后的刷新。取消不留下失败状态。只保存一条协调记录。显式刷新、首次加载、账号切换后的刷新仍走原逻辑。
- 已匹配 ETag 仍按原键续期，超时不会给旧目录续期。保留授权拒绝失效、gateway-catalog 来源和可选目录的原错误统计。诊断按触发来源、策略或比对结果、耗时和错误类型区分，不记录认证信息、请求内容或 ETag 值。

## 回归入口

在 `codex-rs` 下执行。合成端点测试覆盖并发、变化提示、主动刷新、取消、身份和网络策略变化，以及授权拒绝失效后用原网络策略重新刷新。旧实现重复请求或拦截失效后的刷新将违反调用次数断言。

```sh
cargo test --offline -p codex-models-manager --lib etag_refresh_tests
cargo test --offline -p codex-models-manager --lib etag_refresh::tests
cargo test --offline -p codex-models-manager --lib
cargo test --offline -p codex-core --lib models_refresh_background
```

随 CORE-014 至 CORE-019 内核修复提交。本机 `codex-models-manager` 全部 96 项库测试、`codex-core` 后台刷新 8 项回归通过。真实网关、安装包和安装后运行待验收。
