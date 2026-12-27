# CORE-019 远程插件包响应中断后缺少有限重读

## 现象与证据

日志有一次插件包响应体解码错误。仅凭该错误无法判定服务端响应遭截断、完整响应本身格式无效还是其他网络问题。HTTP 客户端发送阶段的重试不覆盖成功响应之后的正文读取。原下载逻辑遇到任何 `chunk()` 错误都直接返回 `DownloadBody`，无法恢复已知长度的传输中断。

## 责任层与边界

`codex-rs/plugin-materialization/src/remote_bundle.rs` 负责下载。只有成功响应提供确定的正文长度、已读字节不足且客户端返回非超时的请求正文或解码错误，才允许延迟 150 毫秒后重新发起一次完整 GET。重读使用原始下载地址和原有网络策略，重新检查最终地址、HTTP 状态及大小，清空首次部分正文，共享原有的 60 秒时限。诊断不增加下载地址或响应正文。

完整响应的解码错误、未知长度、权限撤销、超时、状态错误、超限和归档校验失败均不触发此次重试。两次读取均失败时向上返回错误。只有下载成功后才执行原有归档校验，签名元数据存在时沿用摘要和签名检查，未提供签名元数据时按原有策略处理。获取签名密钥、解压、安装和远端写操作不参与重试。

## 验证

在 `codex-rs` 目录运行以下命令。

```sh
cargo test -p codex-plugin-materialization --lib remote_bundle::
```

`plugin-materialization/src/remote_bundle_retry_tests.rs` 在隔离子进程中使用本机 HTTP 服务，子进程为环回地址设置 `NO_PROXY`。首个响应声明六个字节但仅发送三个，第二次完整读取必须只返回第二个响应内容。原实现会在第一个响应失败，无法通过该场景。测试同时检查 GET 次数、请求目标、无凭据与无断点续传头、连续截断、完整但错误的 gzip 响应、未知长度分块格式错误、HTTP 403、下载大小上限、直接摘要不匹配及重读后摘要不匹配。任何下载或校验失败均不能进入安装暂存目录。

0.180.0 将下载逻辑从 `core-plugins` 移至 `plugin-materialization`。本地重读测试随实现一起迁移，见 [CORE-021](CORE-021-upstream-0180-merge-compatibility.md)。

随 CORE-014 至 CORE-019 内核修复提交。本机 `remote_bundle::` 23 项回归通过。`codex-core-plugins` 库测试 521 项通过，独立搜索用例 `search_remote_plugins_redacts_sensitive_parameters_from_transport_errors` 失败。在未包含正文重读测试的旧构件上可复现同一失败。真实下载、打包与安装待验收，历史单次告警的传输形态仍未确认。
