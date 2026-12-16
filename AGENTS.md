# echo-agent 框架协作指南

## 工作方式

用户给出最终目标，智能体自行确定方案、步骤和验收场景，完成实现、验证与必要修复。评估类请求先给结论。小问题按项目惯例处理，优先可回退的方案。只有结果存在实质歧义或操作超出已有授权时才询问，说明影响和建议，继续可独立推进的部分。已确认的决定不重复问。

在 Echo 工作区中同时遵循根目录的协作约定。独立检出时在本仓内工作。每个文件同时只由一方写入，保护既有修改、数据和密钥。在途验证仅冻结实际依赖的输入，等命令自然退出再改这些文件。覆盖他人工作、破坏性操作、外部发送、扩大权限或新增风险接受需有相应授权。历史任务的临时分工、授权和限制只适用于原任务。

## 框架边界

- `echo_agent` 提供可复用的执行、模型、工具、记忆、会话、IM 与工作流能力。Echo 的产品流程、界面和特定数据库表留在应用。通过宿主接口传递行为与原始作用域，保活对象不承担服务查找。
- 先核对相关入口、调用方、特性与现有实现。通用能力可独立存在。保留合理的 File、InMemory、SQLite 后端和可选 DAG。删除公开能力前核对其他消费者并安排迁移。[A2A 和 LSP 的退役决策](docs/adr/0090-a2a-lsp-retirement-contract.md)只覆盖具名范围。
- 保持执行身份、权限、角色、委派深度、取消、人工确认及物理收尾语义。区分协议、提供商、端点与模型能力。保留原始内容、签名、大整数和显式参数的语义，避免跨来源回放私有状态。数据库工具保留原生事务、只读限制和参数绑定，结果未知的写入不自动重放。
- 新说明使用中文，代码和协议标识沿用项目惯例。统一用 `Subagent`。文本按字符安全截断，二进制和协议限制按字节处理。Rust 用 `Result`、`Option` 和安全算术，避免可能越界的索引、`unwrap`、`expect`、`panic!`、`unreachable!`、`todo!`。公开 API 变化同步相关文档、学习示例和消费者测试，架构决策记录在 [ADR](docs/adr)。保留工具定义 16,000 字节和约 4,000 token 的既有预算。

## 验证与交付

- 开发时按改动选择定向验证，文档改动核对内容和引用。修复后复跑失败项。合并前在包含最新 `main` 的任务分支完成适用的完整检查。不得降低断言、跳过失败、篡改生成物或调整审计标准来取得通过。
- 使用任务独立的 `CARGO_TARGET_DIR`。同机最多五批定向 Rust 构建，每批最多五个 jobs，关闭 dev/test 调试信息。完整矩阵与性能测量串行。记录磁盘使用，可用空间低于 5 GiB 暂停新构建。批次结束后在 target 外保留日志、真实退出码和必要制品，确认无读取者再用 `cargo clean --target-dir "$CARGO_TARGET_DIR"` 清理本批目录。
- 只提交请求范围内的文件或代码段。在非 `main` 的任务分支上使用 `git -c commit.gpgsign=false commit`。用户只要求提交时留在本地。要求合入 `main` 时，验证通过后推送、开 PR、squash 合并，核对远端提交和对应 CI。发布、部署和绕过保护规则另需授权。
- 如实区分本地验证、真实环境、远端 CI 与发布状态。回报结果、重要取舍和未验证项。

## 合并检查入口

- 执行 [scripts/verify.sh](scripts/verify.sh)，覆盖格式、Clippy、全目标全特性测试、学习示例文档测试与最小构建。运行条件以 [Rust CI](.github/workflows/rust-ci.yml) 和实际清单为准，保留平台与默认特性的独立验证。
- 涉及清单、特性开关、可选依赖或跨 crate API 时，分别运行 `cargo check -p echo_agent --no-default-features --features <feature> --locked`。覆盖 `acp`、`mcp`、`sqlite`、`telemetry`、`topology`、`subagent`、`web`、`media`、`data`、`statistics`、`channels`、`git`、`database`、`rag`、`chart`。
- 每次合并在线检查实际锁和[原始来源投影](scripts/generate-vendored-media-audit-lock.py)，运行依赖策略测试及 [cargo-deny 四类检查](scripts/check-cargo-deny-baseline.py)。精确核对[本仓基线](.cargo/cargo-deny-duplicate-baseline.json)、锁、来源与策略。仅接受已明确批准的范围，保留原始扫描结果。变化或结果不全时先复核，不自动扩大例外。
- 历史授权原文见本仓 `git show 3496f854083e1605f2015a113e02c1d36a49dd1c:AGENTS.md`。当前版本和审计状态查清单、策略文件与本次扫描。
