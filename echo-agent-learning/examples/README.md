# Learning Examples

This directory is the progressive learning path for `echo-agent`. The original
numbered `demo_*.rs` files remain intact and are intentionally small enough to
read in sequence. They use the public `echo_agent` facade and demonstrate one
or more framework capabilities.

Run an example from the `echo-agent` repository root with:

```bash
cargo run -p echo-agent-learning --example demo01_tools --locked
```

Each file contains its own feature and environment requirements. Examples that
need a provider, credential, network, local process, or platform capability
return a clear prerequisite error rather than pretending to be deterministic.

## 本地执行回执示例

在框架根目录运行 `cargo run -p echo-agent-learning --example execution_receipts --features sqlite --locked`。示例使用内存数据库和本地合成字节，演示取消请求、输出排空、按原游标读取与重复结算，不连接模型或用户数据库。源码见 [execution_receipts.rs](execution_receipts.rs)。

## Numbered Walkthroughs

The current runnable demos are:

- `demo00_quickstart.rs`
- `demo01_tools.rs`
- `demo02_tasks.rs`
- `demo03_approval.rs`
- `demo05_compressor.rs`
- `demo06_mcp.rs`
- `demo07_skills.rs`
- `demo08_external_skills.rs`
- `demo09_file_shell.rs`
- `demo10_streaming.rs`
- `demo11_callbacks.rs`
- `demo13_tool_execution.rs`
- `demo15_structured_output.rs`
- `demo17_chat.rs`
- `demo18_semantic_memory.rs`
- `demo19_guard.rs`
- `demo20_audit.rs`
- `demo25_macros.rs`
- `demo26_provider_factory.rs`
- `demo27_sqlite_memory.rs`
- `demo28_workflow.rs`
- `demo29_sandbox.rs`
- `demo32_token_budget.rs`
- `demo33_retry_policy.rs`
- `demo35_dynamic_tools.rs`
- `demo36_multimodal.rs`
- `demo38_im_channels.rs`
- `demo40_snapshot.rs`
- `demo41_web_tools.rs`
- `demo42_playwright_mcp.rs`
- `demo44_code_laboratory.rs`
- `demo45_customer_service.rs`
- `demo46_data_analyst.rs`
- `demo47_enterprise.rs`
- `demo48_personal_assistant.rs`
- `demo50_subagent_communication.rs`
- `demo49_research_agent.rs`
- `demo56_plugin_system.rs`
- `demo58_git_worktree.rs`
- `demo59_code_search.rs`
- `demo61_agent_factory.rs`
- `demo68_human_gate.rs`
- `demo70_scheduler.rs`
- `demo72_acp_agent_adapter.rs`
- `demo73_acp_sessions.rs`（启用 `acp,testing`，演示受管会话创建、恢复和删除）

## Comprehensive Examples

New multi-capability walkthroughs belong in this directory and should use the
`comprehensive_*.rs` naming convention. They should explain the scenario,
show the public API composition, and state which steps require external
services. They complement the numbered lessons; they do not replace them.

The checked-in `comprehensive_agent.rs` is a deterministic starting point: it
composes a public-facade tool, a mock model, and the ReAct builder without
credentials or network access.

## Deterministic Contracts

The deterministic `demo_*.rs` contracts that have no standalone `main` function
are under [`../tests/example_contracts/`](../tests/example_contracts/). They are
compiled and run by the shared harness in
[`../tests/example_contracts.rs`](../tests/example_contracts.rs). The contracts
exercise public-facade behavior without becoming a second framework
implementation.

The contract sources are:

- `demo04_subagent.rs`
- `demo12_resilience.rs`
- `demo24_topology.rs`
- `demo30_mcp_server.rs`
- `demo31_memory_tools.rs`
- `demo34_workflow_stream.rs`
- `demo37_declarative_workflow.rs`
- `demo39_workflow.rs`
- `demo43_data_tools.rs`
- `demo50_eval.rs`
- `demo51_self_improvement.rs`
- `demo53_adaptive_compression.rs`
- `demo54_headless.rs`
- `demo57_data_pipeline.rs`
- `demo60_data_quality.rs`
- `demo62_prompt_templates.rs`
- `demo64_tool_pipeline.rs`
- `demo65_context_assembler.rs`
- `demo66_context_selector.rs`
- `demo67_progress.rs`

## 宿主合同与示例证据边界

这些示例面向 Framework 公共能力；独立 DAG 示例继续保留，不表示 Echo 应用仍注册或执行任务图。普通委派、稳定子会话与单次 execution 不要求 DAG。宿主在原准入处捕获作用域、owner、资源与生命周期，经行为合同传给 Framework；保活 guard 不是服务容器。

`ToolExecutionScope.before_effect` 是实际工具尝试前的可选异步准入，使用最终 canonical invocation。逻辑 Start、物理准入和工具结果分别表达事实；`read_cache` 复用结果，不生成新的物理执行证明。文件片段展示不代完整 raw bytes 的 SHA，模型自报产物不代真实 isolation finalizer 的可用性和 producer 声明。Mock 模型可驱动真实工具/存储合同，但不能由此宣称真实 Provider、完整宿主装配、全部外部资源恢复或当前 GoalReady 已验收。

运行前应依每个示例列明的前提准备隔离数据；数据库校验、明确资源 availability 与业务完成分开核验，不自动采用旧用户根。类型检查、示例执行、完整应用功能、性能、人工 GUI/Provider/手机/SDKHost/main CI 各保原命令和源码资格；索引或文档同步不代其中任何一项。

## Fixture Data

The file-based skill fixtures used by `demo08_external_skills.rs` and
`demo47_enterprise.rs` are in [`demo_skills/`](demo_skills/). The examples resolve
this directory from `CARGO_MANIFEST_DIR`, so they work when invoked through
`cargo run -p echo-agent-learning` from the workspace root.

All example code follows the repository safety rules: no `unwrap`/`expect`, no
panic macros, no unchecked UTF-8 slicing, and Subagent-only execution-role
terminology.


## 具名退役的历史示例

当前清单保留45个独立demo与20个确定性合同源。A2A专属demo23与LSP专属demo55已随
已批准能力退出，旧源码可在固定pre-retirement-2026-10-24 tag只读对照；不恢复当前Cargo
目标或把专属测试删除算作保留行为已通过。其它每个保留demo仍须在本索引恰好出现一次。
