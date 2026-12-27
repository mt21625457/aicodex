# CORE-022 桌面唤醒后的模型连接

系统恢复后，旧连接池和 WebSocket 会话可能继续持有未收到关闭信号的连接。责任代码位于 App Server 的 stdio 通知入口、Core 的 Responses 连接缓存和重试等待。

App Server 只接受已初始化的本机 stdio 连接发送的 `system/wake` 通知，滤除重复、未来及超过 30 秒的时间戳。连接代次独立于时间戳，系统时钟倒拨后仍能更新。Core 在 HTTP 传输准备和 WebSocket 握手后、发送模型请求前复查代次。唤醒期间已经打开的响应仍由原请求处理。

只有通知前已登记、类型明确的本地传输错误等待可以提前结束。保留服务端退避、原重试预算以及通用流内错误的普通重试。Responses 专用 HTTP 客户端启用 TCP 保活和 HTTP/2 探活，覆盖等响应头和读取 SSE。代理正常响应探活但上游停止返回内容时，仍由原请求超时处理。

## 回归

- `desktop_wake::tests` 覆盖通知去重、时间窗口、等待登记与系统校时倒拨。
- `responses_retry::tests::desktop_wake_only_shortens_typed_network_backoff_without_server_advice` 覆盖明确传输错误、服务端重试指示、容量和通用流内错误。
- `client::tests::websocket_wake_during_handshake_reconnects_before_sending` 挂起首次握手，在唤醒后释放握手，验证仅新连接收到模型请求帧。
- macOS ARM64 上 Core、Responses API、HTTP 客户端和登录库的 Nextest 聚焦矩阵 1001 项全部通过，包含 CORE-001 的等待工具、历史请求和流内错误回归。首次运行的 3 项 HTTP 失败与本机系统代理转发回环流量有关，为测试进程设置回环代理例外后用同一构件通过。
- 本机调试 CLI 构件的 SHA-256 前缀为 `cf583e9c0ca3`。隔离 App Server 验证了已初始化 stdio 接收一次合法通知、忽略未初始化、格式错误、重复及时间窗口外的通知，并拒绝已初始化 WebSocket 发送的通知。
- 修复随引入本记录的提交 `fix: 修复桌面唤醒连接恢复和动态工具历史` 保存。真实网络休眠、包内和安装后运行待验收。
