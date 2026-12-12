# CORE-013 MCP 历史兼容性失败

本记录在 `dev` 上曾使用 `CORE-012`。合入 `release` 时调整为 `CORE-013`，以保留已有编号。

2026-12-12 在合并提交 `88ff84eb4d` 的 CLI 上复现 [CORE-012](CORE-012-upstream-0177-merge-compatibility.md) 记录的 54 项失败。两套回归门禁原先容许这些已知失败，因此还需检查原始报告的 `success` 和每项状态。修复提交为 `5a8cce9aec`。

## 触发条件与修复

| 失败项 | 责任层和原因 | 修复边界 |
| --- | --- | --- |
| 官方 10 项 `auth/metadata-var3`、4 项 `auth/scope-from-www-authenticate` | `rmcp-client/src/oauth_http_client.rs` 所用 SDK 通过 GET 探测资源。部分 MCP 服务只对 POST 返回带租户元数据或初始权限的 401，导致错误使用默认注册路径或权限。 | 只对原 MCP 资源的 GET 404/405 补发无会话的 `server/discover`，携带协议与客户端元数据，不跟随重定向，只读取响应头。校验 Bearer 参数及元数据来源，保留暂时性错误和总时限。已保存凭据启动时先走原发现流程，只有未发现且需确认刷新令牌签发方时再探测。 |
| 官方 5 项 `auth/scope-step-up` | `rmcp-client/src/oauth` 和 App Server 将后续请求当成新的独立登录，丢失已有授权。令牌响应省略权限时，旧刷新路径也会丢失有效权限。 | 同一连接完成登录后，遇到已认证的 403 权限不足时，仅为匹配缺失权限的显式登录合并当前有效授权。匹配服务、URL、客户端、令牌及签发方。进程内最多跟踪 64 个登录指纹，挑战 5 分钟有效且仅用一次。明确缩权、额外资源、显式变更注册方式、CLI 和企业登录不套用。刷新后需重新获得挑战。保存前持锁复核原凭据，防止迟到回调覆盖注销或换号。 |
| 官方 4 项 `auth/pre-registration` | `config/src/mcp_types.rs` 没有解析 `oauth.client_secret_env_var`，换取令牌时缺少客户端凭据。 | 本机登录和刷新使用环境变量引用，配置只记录名称。缺失、空值、与直接密钥冲突时拒绝，插件和远程执行器不能使用宿主引用。 |
| 官方 5 项 `elicitation-sep1034-client-defaults` | `rmcp-client/src/elicitation_client_service.rs` 原样转发宿主接受的空对象。 | 只补标准表单接受结果中缺失的可选默认值。保留显式值和必填字段，不补拒绝、取消、身份验证或特权批准。 |
| 审查 24 项普通工具目录越界 | `codex-mcp/src/pagination.rs` 将普通工具和资源上限统一到了 2048。 | 普通工具所有页合计最多 1024，首次加载和刷新共用限制。资源与模板仍为 2048，只有宿主自有 Apps 工具目录可用 8192。 |
| 审查 2 项多轮输入超限 | `rmcp-client/src/request_input.rs` 只限制轮数，单轮可触发过量输入请求。 | 2026-07-28 每次工具调用或资源读取合计最多 64 项，跨轮和恢复共用预算。整批先校验，超限前不发送该批的任何提示。 |

## 回归入口

从仓库根目录运行，使用锁文件安装的官方测试工具，固定上游版本 `49103de6ed70804e940637bf3e9e29e4a3f54e64`。测试使用隔离 home、本机回环服务和合成凭据。

```sh
(cd codex-rs && cargo build --locked -p codex-cli --bin aicodex)
(cd codex-rs && cargo nextest run --locked -p codex-rmcp-client -p codex-mcp -p codex-config -p codex-cli -p codex-app-server -p codex-core --no-fail-fast -E 'package(=codex-rmcp-client) | package(=codex-mcp) | test(mcp) | test(oauth) | test(elicitation)')
python3 -m pytest -q scripts/mcp_conformance
out="$(mktemp -d)"
python3 scripts/mcp_conformance/run_codex_compliance.py codex-rs/target/debug/aicodex \
  --mode all --transport all --auth \
  --conformance-cli node_modules/@modelcontextprotocol/conformance/dist/index.js \
  --baseline-report scripts/mcp_conformance/regression-baseline-v1.json --report "$out/official.json"
python3 scripts/mcp_conformance/review_regressions.py codex-rs/target/debug/aicodex \
  --mode all --baseline-report scripts/mcp_conformance/review-regression-baseline-v1.json --report "$out/reviewer.json"
python3 - "$out/official.json" "$out/reviewer.json" <<'PY'
import json
import sys
from pathlib import Path

for path in sys.argv[1:]:
    report = json.loads(Path(path).read_text())
    gate = report["regressionGate"]
    assert report["success"] and gate["success"]
    assert not any(gate[k] for k in ("knownFailures", "newFailures", "missingChecks", "configurationErrors"))
PY
```

重点回归包括 `startup_oauth_recovery`、`post_only_mcp_discovery_preserves_retryable_http_errors`、`legacy_reactive_refresh_respects_omitted_and_narrowed_scopes`、`scope_upgrade_tests`、`no_browser_uses_basic_without_persisting_environment_client_secret`、`sep1034_defaults_`、`elevated_apps_catalog_limit_requires_host_owned_registration` 和 `modern_mrtr_`。

## 验收范围

三种协议版本为 2025-06-18、2025-11-25 和 2026-07-28，覆盖 HTTP、stdio 和官方 OAuth 场景。按版本、传输、来源、场景及检查标识对照旧报告。部分 OAuth 检查会随实际请求次数重复，原来未执行到的授权步骤也会产生新的检查条目。未修改上游工具、适配脚本或两份基线。

最终 macOS ARM64 调试 CLI 的 SHA-256 前 12 位为 `ab70953758d2`。两份完整报告及回归门禁均成功。已知失败、新增失败、缺失检查及配置错误均为 0。

| 本机套件 | 合并提交 | 修复后 |
| --- | --- | --- |
| 官方 | 4/6 组，1110 项通过，28 项失败，7 项跳过 | 6/6 组，1222 项通过，0 项失败，7 项跳过 |
| 审查 | 13/21 个场景，160 项通过，26 项失败 | 21/21 个场景，186 项全部通过 |

官方检查按标识去重后从 592 项增至 607 项，原有 28 项失败全部转为通过。7 项跳过沿用相同的标识及原因，涉及可选的 roots 和 sampling 能力、当前场景未发出请求的协议头。审查基线的 `fixedChecks` 显示 30 项，其中 4 项大整数表单检查在合并提交上已通过，余下 26 项由本次修复。验收脚本自身 239 项测试通过，配置 schema 重新生成后一致。

## 工作区复测

- 一轮编译与测试重叠，TUI 可执行文件在链接时被替换。该轮结果不计入验收。构建完成后，固定 343 个测试程序及 CLI、App Server，运行前后核对设备号、文件编号、大小及修改时间一致。
- 在 `codex-rs` 使用 `cargo nextest run --workspace --locked --offline --profile local --no-fail-fast --retries 0` 对应的构件与筛选范围，按包分组，禁用快照写入。执行 27435 项，另跳过 85 项。并行首轮 27432 项正常通过，1 项通过后报告输出管道关闭延迟，1 项断言失败，1 项超时。6905 项 TUI 和 360 项 Responses API 检查全部通过。
- Guardian 的恢复响应与预热握手顺序断言、实时会话的管道告警，以及先前出现过管道告警的 SQLite 恢复用例在串行复测中均通过。项目级多代理设置迁移用例 `migrating_only_the_project_agent_setting_preserves_v1_tools` 在原环境单独复测仍达到 60 秒超时。
- 保留回环直连，将其他 HTTP 和 HTTPS 请求指向本机关闭的代理端口。上述 4 项用同批构件、原断言和原时限串行跑 3 轮，12 次均通过，迁移用例每次约 16 秒。合并复测后 27435 项均有通过记录。未查明普通网络环境超时的具体外部依赖，不能据此保证高并发下的时序稳定。
- `just fmt-check`、`git diff --cached --check`、工作区 Clippy 通过。Clippy 仍报告已有的大型错误类型等警告。工作区文档测试 2 项通过，3 项忽略。

仅验证本机源码、调试构件和模拟服务。增量授权需要主机发起交互登录，不自动重放失败的工具调用。没有使用真实 OAuth 账号、生产服务或用户安装包。
