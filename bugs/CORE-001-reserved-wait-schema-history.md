# CORE-001：保留等待工具 schema 与旧会话回放兼容

- 严重性：P1，普通聊天在模型输出前失败。
- 确认日期：2026-11-03，时间采用 Asia/Shanghai。
- 状态：源码修复、聚焦回归、本地真实历史副本回放、合成旧会话真实网关验证通过；用户重新编译安装后的验收待完成。
- 内核修复提交：`faa4db871b`（公开 number 契约）、`5dcb382d6b`（历史兼容与参数错误终态）。
- 应用关联：aicodex-app-spec 的 CHAT-214，提交 `c42c55138`、`300a7d0`。

## 症状和直接根因

GPT-6-Astra 会在回答前拒绝请求，即使用户只输入 hi，也未调用工具：

```text
Invalid Value: 'tools'. Function 'collaboration.wait_agent' is reserved
for use by this model and must match the configured schema.
```

`collaboration.wait_agent.timeout_ms` 的服务端保留契约是 `number`。为兼容 Grok 返回的 `180000.0` 等数值表示而调整参数处理时，公开 schema 被收窄成 `integer`，违反服务端契约。整数毫秒的业务约束应由 handler 精确校验，不能改成不兼容的公开类型。

## 为什么重新编译后仍然失败

Responses Lite 将工具声明作为 `additional_tools` 写进会话历史。故障会话中既有旧的 `integer` 声明，也有升级后追加的 `number` 声明。服务端会检查历史声明，追加正确声明不能消除前面的非法定义。

确认依据：应用构建 `c42c55138` 在 2026-11-03 15:25 仍记录同一错误；该安装内核的新会话请求已使用 number。使用它在隔离 home 恢复故障会话副本，出站请求仍包含 integer 和 number，证实修复遗漏历史回放，而不是用户漏编译内核。

真实网关对照使用工具定义和合成输入，不包含真实聊天：

| 输入声明 | 观察到的结果 |
| --- | --- |
| 仅 number | HTTP 200、response.completed、OK |
| 旧 integer + 新 number | HTTP 200，但 SSE 中 invalid_request_error，未完成 |
| number + number | HTTP 200、response.completed、OK |

**防复发核心：修改当前定义后，必须继续检查旧会话实际发送的完整历史。新会话成功不能证明旧会话可恢复。**

## 为什么显示重新连接

实际失败可发生在 HTTP 200 已建立的 SSE 中：`error.type=invalid_request_error`、`param=tools`、`code=null`。旧解析依赖 code，未识别该终态错误，将其归入可重试流错误，导致 `Reconnecting... n/5`。

HTTP 200 仅表示响应已开始，不能证明模型请求成功；“重新连接”也不能证明本机断网。应检查流内错误与完成事件。服务端容量不足是独立原因，不属于本次 schema 修复，也不得将容量或限流错误一律改成参数错误。

## 当前修复与不得破坏的约束

1. 两代内置等待工具公开声明为 number。handler 接受精确整数表示 `180000.0`，拒绝非整数、溢出和精度损失。
2. 请求格式化只在副本中修正 `collaboration` / `multi_agent_v1` 命名空间下 `wait_agent.timeout_ms` 的已知旧 integer 类型；不改外部同名工具或未知 schema，不删除旧声明来隐藏错误。
3. 不改写已有 rollout 记录，保留用户输入、助手输出、工具调用参数及结果。恢复会话允许追加新回合，因此不能用整个文件哈希不变代替“既有记录未改写”的检查。
4. 被修正项的请求 ID 从原 ID 确定性派生，避免不同内容复用缓存身份；处理幂等，重试 ID 稳定。诊断只记录操作、兼容版本及修正数量。
5. 明确的流内 invalid_request_error 转为不可重试的 InvalidRequest，对外为 badRequest，保留具体原因。模型不存在、上下文超限、限流、容量和媒体错误继续使用专用语义；HTTP 非 2xx 保留原错误体处理。
6. 不把单纯重装、删除会话、关闭多 agent、扩大重试次数或静默回退当成根因修复。

## 责任代码与回归保护

路径均相对内核仓库根目录：

| 责任 | 入口 | 回归 |
| --- | --- | --- |
| 两代工具公开契约 | [multi_agents_spec.rs](../codex-rs/core/src/tools/handlers/multi_agents_spec.rs) | [multi_agents_spec_tests.rs](../codex-rs/core/src/tools/handlers/multi_agents_spec_tests.rs)：`wait_timeout_preserves_reserved_number_schema_for_both_tool_versions` |
| 请求副本历史兼容 | [client_common.rs](../codex-rs/core/src/client_common.rs)、[client_tool_schema_compat.rs](../codex-rs/core/src/client_tool_schema_compat.rs) | [client_tool_schema_compat_tests.rs](../codex-rs/core/src/client_tool_schema_compat_tests.rs)：两代工具、旧新混排、多条旧声明、稳定 ID、幂等、原记录和工具结果保留、未知定义不受影响 |
| 流内错误终态与对外错误码 | [codex-api/error.rs](../codex-rs/codex-api/src/error.rs)、[protocol/error.rs](../codex-rs/protocol/src/error.rs) | [responses_error_tests.rs](../codex-rs/codex-api/src/sse/responses_error_tests.rs)：`invalid_tool_schema_is_terminal_even_when_sse_has_started`、`generic_invalid_request_type_preserves_specific_error_codes` |

从内核仓库根目录执行以下命令；它们是本问题的聚焦回归，不代替受影响模块的完整验证：

```sh
cd codex-rs
RUST_MIN_STACK=16777216 cargo test -p codex-core --lib wait_
RUST_MIN_STACK=16777216 cargo test -p codex-core --lib client_
RUST_MIN_STACK=16777216 cargo test -p codex-api --lib
```

## 必须覆盖的验收矩阵

| 场景 | 通过条件 |
| --- | --- |
| 新会话 | 出站保留工具定义为 number，服务端返回完成事件 |
| 升级前产生的旧会话恢复 | 所有旧 integer 声明在请求副本中变为 number，既有聊天和工具结果保留 |
| 重试与再次恢复 | 兼容幂等，派生 ID 稳定，历史未被清空或覆盖 |
| HTTP 200 + 流内参数错误 | 原因与 badRequest 透传，无无效重连，后续 completed 不得覆盖失败 |
| 其他服务端错误 | 限流、容量、模型、上下文和媒体错误保留各自分类，未知错误不伪装成成功 |
| 编译安装 | 核对实际内核路径和构件，使用原故障旧会话验收，单独记录结果 |

已完成证据：历史恢复回归在接入修复前失败；修复后历史兼容 3 项、client 40 项、codex-api 271 项通过。新内核本地回放真实故障副本得到 number + number；合成旧会话联网恢复返回 OK；模拟同样 SSE 参数拒绝只发送一次请求并保留原因。

真实历史的联网复测未执行：自动审批拒绝了具体历史数据外发；使用合成历史完成网关验证。安装版最终验收由用户执行，未以这些结果宣称安装验收或服务端容量问题已解决。

## 0.167.1 合并回归

合并保留本地 `InvalidRequest` 的终态与 `badRequest` 映射、畸形响应终态，并纳入上游 `InvalidAudioInput` 专用分类。音频回归同时携带通用 `type=invalid_request_error` 和具体音频 code，验证 HTTP 与 SSE 均不被通用分类覆盖。

本次 `codex-api --lib` 沙箱内 250 通过、21 项因本地模拟服务端口绑定被拒失败；获准沙箱外重跑 271 通过。`codex-app-server-protocol --lib` 338 通过、1 个生成入口按设计忽略，`codex-protocol --lib` 384 通过。稳定及实验协议产物均从合并后的 Rust 定义重新生成。尚未创建合并提交；这些结果属于源码及本机模拟验证，不代替真实服务、包内或安装验收。

随后 nextest 跨模块聚焦集 1160 项全部通过，包含当前等待工具公开 schema、精确数值解析及 `client_` 历史请求兼容回归。新旧声明及原记录保留由合成测试验证，未外发用户历史。

最终扩展串行矩阵（关闭重试）运行 1613 项：1612 通过，1 项 Guardian 集成测试在 initialize 阶段超时，尚未进入 review 断言，不能将整组报告为通过。本问题的等待 schema、历史恢复及场景快照回归均通过；快照中的工具 hash 更新已核对仅对应保留的 `integer` → `number` 契约修复。同一 Guardian 测试二进制直接运行通过，但不替代矩阵失败结果。合并仍未提交，真实服务、包内及安装后验收未执行。

后续同构件 nextest 精确 Guardian 测试通过；将相同内容二进制复制到新 inode 可复现首次初始化超时、立即重跑通过，证据限于首次启动路径，不归因于未经验证的具体系统扫描机制。未改断言或扩大超时。最终复跑扩大至 1729 项，串行、零重试，1729 全部通过（248.572 秒）；按测试名核对覆盖此前全部 1613 项。最终源码的全工作区 `check --offline --tests` 通过。原始失败结果保留，以上仍非全仓所有测试或安装验收。

## 0.169.0 合并回归（进行中）

保留 number schema 与请求副本兼容，并接入上游 workspace、access program、
inference hook、预算和单录音错误分类。无效 access program 属于参数错误，
对外仍按本地合同映射 `badRequest`；workspace 专用分类与 4xx 不可重试
是独立断言，不能把“非 workspace”误认为“允许重试”。

修复后 `codex-api` 283/283、`codex-protocol` 391/391、
`codex-app-server-protocol` 340 通过（1 个生成入口按设计忽略）。
稳定/实验产物已重新生成并通过一致性测试。完整工作区及新旧会话运行验收
仍在进行，见 [CORE-006](CORE-006-upstream-0169-merge-compatibility.md)；
当前修复随合并提交保存；未打包、未安装，不以当前结果宣称全部验收完成。

## 0.171.0 合并回归

WebSocket 的错误帧可能没有 HTTP 状态，或在连接成功后携带 `status: 200`。此前只有带非成功状态的错误帧或带少数连接错误码的帧进入错误映射，其余帧可能被通用事件处理忽略。现在保留原有非成功状态及连接错误映射，并用 SSE 共用的流内错误分类处理其余错误帧。带 `type: invalid_request_error` 和 `code: null` 的保留工具参数拒绝应直接返回 `badRequest`，保留服务端原因，阻止后续完成事件覆盖失败。

责任入口为 `codex-api/src/endpoint/responses_websocket.rs` 与 `codex-api/src/sse/responses.rs`。新增 `websocket_invalid_request_without_error_status_is_terminal`，覆盖无状态的 `error`、状态为 200 的 `error` 和无状态的 `response.error`。既有 SSE 终态、专用错误分类及历史请求兼容回归仍适用。

本机 `cargo test --locked --offline -p codex-api` 通过 288 项单元测试和 36 项集成测试，包含新增 WebSocket 回归、既有 SSE 参数拒绝和专用分类回归。这个结果覆盖本机源码、合成流事件与本机模拟服务。

合并提交复审将 `response.failed`、SSE 独立错误帧和无失败 HTTP 状态的 WebSocket 错误帧接入同一结构化分类。新增 `websocket_non_http_errors_preserve_structured_errors_and_retry_advice` 覆盖限流、容量和额度耗尽。复审构件通过 API 单测 289 项，核心 `wait_` 52 项和 `client_` 41 项。真实网关和安装后验收仍待执行。

第二轮补齐顶层 `error` 和 `response.error` 错误帧。新增和扩展的模拟测试覆盖已知错误、未知错误的服务端消息及紧随失败的完成帧。`cargo test -p codex-api --locked --offline --tests` 通过 290 项单测和 36 项集成测试。

## 0.172.0 合并回归

保留两代等待工具的公开 `number` 契约、旧历史请求副本修正和 SSE/WebSocket 参数错误终态。合并后的结构化错误分类补齐上游分级支出限额，并保持畸形 `response.failed` 帧的结构校验。完整 `codex-api` 335 项通过，Nextest 450 项聚焦全过，包含两代等待工具以及新旧声明混合和原始记录保留回归。变更及验收边界见 [CORE-010](CORE-010-upstream-0172-merge-compatibility.md)。

## 0.175.0 合并回归

macOS ARM64 新编译的本地 CLI 使用回环 SSE 服务验证了新会话和两次旧会话恢复。新会话出站契约为 `number`。合成旧会话混合两代 `integer` 声明和现有 `number` 声明，恢复后的出站声明全部为 `number`，派生 ID 在两次恢复间保持稳定，原始已落盘记录、用户输入和工具结果均保留。HTTP 200 流内 `invalid_request_error` 仅发送一次请求，保留提供方消息并以失败退出，后续完成帧未覆盖错误。

Responses API 的 319 项单元测试和 40 项集成测试通过，包含 SSE 和 WebSocket 结构化终态、提供方自定义 code 和专用限流分支。本次验证使用合成会话及本地服务，见 [CORE-011](CORE-011-upstream-0175-merge-compatibility.md)。

## 0.177.3 合并回归

模型目录覆盖内置工具描述时也要保留等待参数的公开类型。仅修正已知保留名称和参数的旧 `integer` 声明，保留第三方命名空间和未知 schema。失败后的完成事件不再发布暂存内容。HTTP 400 的历史压缩兼容只处理无结构化原因的两种消息格式，流内参数拒绝和结构化错误保持终态。见 [CORE-002](CORE-002-compaction-recovery-budget.md)。

在 `codex-rs` 下执行 `cargo test --locked --offline -p codex-core --lib wait_` 和 `cargo test --locked --offline -p codex-core --lib client_`，分别通过 61 和 45 项。macOS ARM64 调试构件通过 CLI 新会话、连续两次恢复和 App Server 重启恢复。回环服务捕获的两代旧等待声明在出站请求中均为 `number`，派生 ID 稳定，原始历史行逐字节不变，用户输入和工具结果留存。HTTP 200 SSE 流内 `invalid_request_error` 后再送完成帧，CLI 和 App Server 都只请求一次并保留错误原因，后者返回 `badRequest`。所有会话均为合成数据。合并提交和其他验收见 [CORE-012](CORE-012-upstream-0177-merge-compatibility.md)。

## 0.180.0 合并回归

[CORE-021](CORE-021-upstream-0180-merge-compatibility.md) 在 macOS ARM64 上用调试版 CLI 和独立 App Server 分别验收。合并初次验收的构件 SHA-256 前 12 位分别为 `32d3c6231b82` 和 `1097561ec5c8`。两者都在隔离目录内，通过回环 SSE 服务核对新会话和同一合成历史的连续两次重启恢复。新声明为 `number`，两代保留命名空间的旧 `integer` 在出站副本中修复为 `number`，原有正确声明 ID 未改变，修复项的派生 ID 跨恢复稳定。旧历史前缀逐字节保留，工具参数 `180000.0` 和工具结果仍在。

HTTP 200 流内返回 `invalid_request_error` 后继续发送助手消息和完成帧，两个入口均只发出一次请求。CLI 保留原错误并以 1 退出，App Server 返回 `badRequest`、`willRetry=false` 和失败状态。证据仅涉及本地模拟服务。

合并复审时增加了旧版 `LocalShellCall` 仅有条目 ID、没有 `call_id` 的合成记录。原配对逻辑忽略了这类调用，发送时再移除条目 ID 会丢失结果关联。`core/src/context_manager/normalize.rs` 现在优先使用显式调用 ID，缺失时才在请求副本中补入旧条目 ID。历史截断按同一规则成对处理。执行 `cargo test --locked --offline -p codex-core --lib local_shell` 可检查两种 ID、截断和中断恢复。

复审重编的 CLI 和独立 App Server 在验收时的 SHA-256 前 12 位分别为 `a03184a21b72` 和 `5b874e114a98`。两者各发出 4 个回环请求，分别覆盖新会话、两次重启恢复和流内错误。上述声明、派生 ID、历史字节前缀和终态断言再次通过。两次恢复的实际出站请求均保留了旧 shell 调用和匹配的输出。
