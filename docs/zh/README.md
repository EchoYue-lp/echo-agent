# echo-agent 文档

> 具名退役：当前源码移除 A2A／LSP 的实现、feature、公开出口和专属示例；
> ACP、MCP、channels、Task/Subagent、通用工具和存储菜单继续保留。
> 旧插件 `lsp.yaml` 仅保留用户原件；当前prepare不probe、读取、冻结、hash或缓存它，不纳入generation身份、不生成LSP专属诊断，也不启动服务。见[ADR0105](../adr/0105-current-config-and-plugin-inputs.md)。
> 源码同步不代表删后构建、最终锁、SDK正式新Git来源、native或发布资格已通过。
> 边界和恢复锚点见[ADR0090](../adr/0090-a2a-lsp-retirement-contract.md)。

> **English docs** → [docs/en/README.md](../en/README.md)

---

## 从这里开始

[标准 ACP v1 受管会话](44-acp-sessions.md)介绍客户端协商、持久历史、权限确认和恢复。

| 指南 | 作用 |
| --- | --- |
| [Framework 架构](./architecture.md) | Package DAG、分层、public facade、SDK consumer 和 application 边界 |
| [核心概念](./concepts.md) | 限定 identity、状态权威、持久 scope 和非责任 |
| [Framework 生命周期](./lifecycles.md) | 跨领域的接纳、取消、终态、恢复、清理和 projection |
| [Framework 与应用边界](./39-framework-application-boundary.md) | 产品无关机制与 embedding application 策略 |
| [快速入门](./getting-started.md) | 构建并运行第一个 Agent |

## 文档索引

### Framework 边界

| 文档 | 模块 | 关键概念 |
| --- | --- | --- |
| [39 - Framework 与应用边界](./39-framework-application-boundary.md) | 架构 | 产品无关 framework 能力、EKO policy 和单一 authority |

### 核心功能

| 文档                                       | 功能模块                 | 核心关键词                                                                      |
| ------------------------------------------ | ------------------------ | ------------------------------------------------------------------------------- |
| [01 - ReAct Agent](01-react-agent.md)      | 核心执行引擎             | Thought→Action→Observation、原生消息、并行工具调用、回调                             |
| [02 - 工具系统](02-tools.md)               | Tools                    | Tool trait、ToolManager、超时重试、并发限流                                     |
| [03 - 记忆系统](03-memory.md)              | Memory                   | Store（长期）、RuntimeStateStore（运行时检查点）、ConversationStore（对话历史） |
| [04 - 上下文压缩](04-compression.md)       | Compression              | SlidingWindow、Summary、Hybrid、ContextManager                                  |
| [05 - 人工介入](05-human-loop.md)          | Human-in-the-Loop        | 审批 Guard、Console/Webhook/WebSocket Provider                                  |
| [06 - 多 Agent 编排](06-subagent.md)       | Subagent / Orchestration | Orchestrator/Subagent/Planner、上下文隔离                                       |
| [07 - Skill 系统](07-skills.md)            | Skills                   | 能力包、系统提示词注入、外部 SKILL.md 加载                                      |
| [08 - MCP 协议](08-mcp.md)                 | MCP                      | stdio/HTTP 传输、工具适配、多服务端管理                                         |
| [09 - 任务规划](09-tasks.md)               | Tasks / DAG              | 有向无环图、拓扑排序、循环依赖检测、Mermaid 可视化                              |
| [10 - 流式输出](10-streaming.md)           | Streaming                | execute_stream、AgentEvent、SSE、LlmTimeouts、TTFT                              |
| [11 - 结构化输出](11-structured-output.md) | Structured Output        | ResponseFormat、JsonSchema、extract()、extract_json()                           |
| [12 - Mock 测试工具](12-mock.md)           | Testing                  | MockLlmClient、MockTool、MockAgent、InMemoryStore                               |
| [13 - 多轮对话](13-chat.md)                | Chat                     | chat()、chat_stream()、跨轮记忆、reset()                                        |
| [14 - 语义搜索](14-semantic-search.md)     | Semantic Search          | EmbeddingStore、Embedder、向量索引、余弦相似度                                  |
| [15 - IM Channels](15-im-channels.md)      | IM Channels              | QQ Bot / 飞书接入、WebSocket / Webhook、ChannelPlugin、消息路由                 |

### 高级功能 (v1.0.0)

| 文档                                              | 功能模块               | 核心关键词                                                                                                 |
| ------------------------------------------------- | ---------------------- | ---------------------------------------------------------------------------------------------------------- |
| [17 - Graph Workflow](17-graph-workflow.md)       | 图工作流               | LangGraph 风格、SharedState、条件边、fan-out/fan-in                                                        |
| [18 - Guard 系统](18-guard-system.md)             | 护栏系统               | RuleGuard、LlmGuard、输入/输出过滤                                                                         |
| [20 - Web 工具](20-web-tools.md)                  | Web 搜索 / 网页获取    | DuckDuckGo / Brave / Tavily / Exa 搜索、HTML→文本                                                                |
| [21 - 常用工具速查](21-common-tools.md)           | Tool Guide             | Web 搜索、网页抓取、浏览器自动化、数据工具                                                                 |
| [22 - 论文检索工具](22-research-tools.md)         | Research               | ArXiv 搜索、Semantic Scholar、PDF 下载、BibTeX 生成                                                        |
| [23 - Hooks 系统](23-hooks.md)                    | Hooks                  | Skills hooks（31 个事件、7 种动作）、Task hooks、Subagent hooks                                            |
| [24 - 评估系统](24-eval-system.md)                | Eval                   | EvalCase、SuccessCriteria、LlmGrader、A/B 对比、回归套件、HTML 报告                                        |
| [25 - 自进化系统](25-self-improvement.md)         | Improve / Evolution    | Analyzer、ImprovementLoop、EvalDrivenImprovement、分层记忆、技能自创建、合并/健康/补丁、规则晋升、变更审计 |
| [26 - 多 Agent 模式](26-multi-agent.md)           | Subagent / Team intent | 单次调度模式与 TeamSpec 到 runtime DAG 的协作                                                              |
| [27 - 追踪系统](27-tracing.md)                    | Trace                  | Run、RunEvent（11 种类型）、RunStore、JsonlRunStore、生命周期、密钥脱敏                                    |
| [28 - 配置参考](28-config-reference.md)           | Config                 | AgentConfig、ReactAgentBuilder、ToolExecutionConfig、TokenBudgetConfig、YAML 配置、Feature Flags           |
| [29 - 运行时与任务系统](29-long-running-tasks.md) | Runtime & Tasks        | 统一运行时、执行序列化、DAG 编排、ProgressBridge、后台任务、定时调度                                       |

### 新增功能 (v0.2.1)

| 文档                                                 | 功能模块                                       | 核心关键词                                                               |
| ---------------------------------------------------- | ---------------------------------------------- | ------------------------------------------------------------------------ |
| [30 - ReAct 安全机制](30-react-safety.md)            | Loop Detection / Adaptive Compression          | 循环检测、5 级自适应压缩、Git Checkpoint                                 |
| [31 - LSP退役与历史恢复](31-lsp-integration.md)               | 已退役能力                                      | 源码撤销边界、旧声明诊断与本机恢复锚点                  |
| [32 - 插件系统](32-plugin-system.md)                 | Plugin                                         | PluginManifest、PluginRegistry、PluginScope、生命周期管理                |
| [33 - Headless 模式](33-headless-mode.md)            | Headless                                       | 非交互执行、CI/CD 集成、JSON 输出、exit_code                             |
| [34 - Git 隔离](34-git-isolation.md)                 | Git Worktree / Checkpoint                      | 并行子代理隔离、worktree 管理、文件操作回滚                              |
| [35 - 流水线](35-pipelines.md)                       | Data Pipeline / Writing Pipeline               | 代码优先可复现分析、写作质量循环                                         |
| [36 - 数据质量与统计](36-data-quality-statistics.md) | Data Quality / Statistics                      | 数据画像、异常检测、描述统计、相关性分析                                 |
| [37 - 代码搜索](37-code-search.md)                   | Code Search                                    | Ripgrep、结构化输出、glob/type 过滤、50KB 上限                           |
| [38 - Agent 工厂与模式](38-factory-modes.md)         | Agent Factory / Mode Engine / Prompt Templates | 模式切换、本地化、模板渲染                                               |
| [40 - Context 系统](40-context-system.md)            | Context System                                 | ContextAssembler、ContextBudgeter、ContextSelector、优先级排序、预算感知 |
| [41 - 持久化概念](41-persistence-concepts.md)        | Store / Journal / Checkpoint / Trace           | 存储边界、事实权威、恢复快照、执行观测                                   |
| [41 - Delivery Ledger](41-delivery-ledger.md)        | Delivery 生命周期                              | typed route/payload envelope、FIFO、attempt、settlement 与 terminal retention |

### 入门指南

| 文档                                                        | 说明                                           |
| ----------------------------------------------------------- | ---------------------------------------------- |
| [Rust 学习指南](../../echo-agent-learning/docs/zh/README.md) | 面向零基础贡献者的多章节教程与可运行教学 crate |
| [快速入门](getting-started.md)                              | 从零开始构建你的第一个 Agent                   |
| [Skill 创作指南](skill-authoring.md)                        | 创建自定义 Code-based 和 File-based Skill      |

### 安全

| 文档                    | 功能模块 | 核心关键词                                 |
| ----------------------- | -------- | ------------------------------------------ |
| [安全指南](security.md) | Security | 安全模型、沙箱配置、密钥管理、MCP 信任边界 |

### 架构决策

| ADR                                                                              | 决策                                                       |
| -------------------------------------------------------------------------------- | ---------------------------------------------------------- |
| [0001 - Channel 用户会话隔离](../adr/0001-channel-session-sender-scope.md)       | Channel 会话按通道、会话与发送者三元身份隔离               |
| [0006 - Runtime-State Scope Lineage](../adr/0006-runtime-state-scope-lineage.md) | 稳定 scope 持久拥有并可回收 runtime checkpoint incarnation |
| [0002 - 沙箱取消清理](../adr/0002-sandbox-cancellation-cleanup.md)               | 持有资源的沙箱后端完成清理后才返回 terminal                |
| [0007 - Journal 原子批次提交](../adr/0007-atomic-journal-batch-commits.md)       | 相关 journal 事件作为一个持久提交单元整体可见              |
| [0008 - Runtime Task 单一权威](../adr/0008-canonical-runtime-task-authority.md) | 一个 revisioned graph 统一 Task CRUD、执行与结算           |
| [0009 - Tracked Input Receipt](../adr/0009-tracked-input-receipts.md) | Active 与初始输入统一暴露 accepted、drained、terminal 边界 |
| [0010 - 规范化 Turn Receipt 计量](../adr/0010-canonical-turn-receipt-accounting.md) | 通用 terminal、usage、compaction 与 final-message 事实只有一个 framework receipt 权威 |
| [0015 - Keyed Execution Admission](../adr/0015-keyed-execution-admission.md) | 可复用 opaque-key lease、retirement fence 和 shutdown wait |
| [0019 - Typed Delivery Ledger API](../adr/0019-typed-delivery-ledger-api.md) | typed route/payload delivery 与单一 framework record/reducer |
| [0020 - Structured Subagent Outcome Views](../adr/0020-structured-subagent-outcome-views.md) | 通用 verification 与文件访问视图保留在 framework outcome |
| [0021 - Framework-Native Domain Values](../adr/0021-framework-native-domain-values.md) | 应用直接消费可复用 framework 值，不使用来源命名转换 |
| [0022 - Typed LLM Timeout](../adr/0022-typed-llm-timeouts.md) | client 默认值与单次请求 stream 边界共用一个 typed 合同 |
| [0023 - 当前 Skill Frontmatter](../adr/0023-current-skill-frontmatter.md) | Markdown 正文与目录资源取代旧 frontmatter 内容字段 |
| [0024 - Subagent 提示词统一编译](../adr/0024-unified-subagent-prompt-compilation.md) | 一个注入式 compiler 统一拥有注册与派发 prompt framing |
| [0025 - 确定性 CommandCell watcher](../adr/0025-deterministic-command-cell-watcher.md) | retained typed watcher 取代模型驱动的命令轮询 |
| [0026 - 仅使用官方 Skill Frontmatter](../adr/0026-official-skill-frontmatter-only.md) | 文件 Skill 使用官方字段，Hook 配置保持独立 |
| [0027 - Subagent 通信原语](../adr/0027-subagent-communication-primitives.md) | attempt-scoped 消息与 lineage 复用同一 Subagent 控制面 |
| [0028 - 源码优先的多语言 SDK Runtime](../adr/0028-source-first-multilanguage-sdk-runtime.md) | 历史 ACP/runtime 决策；当前 SDK ownership 在独立仓库 |
| [0029 - 共享 Subagent 执行准入](../adr/0029-shared-subagent-execution-admission.md) | Proposed 的共享准入组合 Task 与直接 Subagent 执行 |
| [0030 - 版本化 Subagent 事件信封](../adr/0030-versioned-subagent-event-envelope.md) | 一个版本化信封拥有 Subagent 事件 identity、顺序与 replay |
| [0031 - SDK Identity 治理范围](../adr/0031-sdk-identity-governance-scope.md) | ownership 指引；独立 SDK 将 inventory 作为非阻断漂移遥测 |
| [0032 - SDK 合同范围分类](../adr/0032-sdk-contract-scope-classification.md) | ownership 指引；只有独立 SDK accepted external contract 阻断语言兼容 |
| [0041 - 语义治理连续性](../adr/0041-semantic-governance-continuity.md) | 用结果特定的连续性裁决衔接 SDK 基线与全 workspace 治理 |
| [0049 - MCP Transport Close 结算](../adr/0049-mcp-transport-close-settlement.md) | MCP close 排空 pending call，并有界等待 owned task 与 child，失败可观察 |
| [0056 - Durable Transcript Projection Settlement](../adr/0056-durable-transcript-projection-settlement.md) | 原子 transcript projection 与 revisioned pending debt 在压缩或终态发布前完成结算 |
| [0066 - Agent Adapter Close Ownership](../adr/0066-agent-adapter-close-ownership.md) | Adapter 接纳、取消、排空与 awaited Agent 资源关闭 |

---

## 快速上手

### 单次任务模式（`execute`）

```rust
use echo_agent::prelude::*;

#[tokio::main]
async fn main() -> Result<()> {
    let config = AgentConfig::new("qwen3-max", "assistant", "你是一个有帮助的助手");
    let mut agent = ReactAgent::new(config);
    let answer = agent.execute("你好，介绍一下自己").await?;
    println!("{}", answer);
    Ok(())
}
```

### 多轮对话模式（`chat`）

`chat()` 在现有上下文上追加消息，天然支持多轮连续对话；
`execute()` 每次都会重置上下文，适合独立的单次任务。

```rust
use echo_agent::prelude::*;

#[tokio::main]
async fn main() -> Result<()> {
    let config = AgentConfig::new("qwen3-max", "assistant", "你是一个有帮助的助手");
    let mut agent = ReactAgent::new(config);

    let r1 = agent.chat("你好，我叫小明，是一名 Rust 程序员。").await?;
    println!("Agent: {r1}");

    let r2 = agent.chat("你还记得我的名字吗？").await?;
    println!("Agent: {r2}"); // Agent 能记住上下文中的"小明"

    agent.reset(); // 清除历史，开启新会话
    Ok(())
}
```

---

## 架构总览

```
┌─────────────────────────────────────────────────────────┐
│                      用户 / 应用                          │
└────────────────────────┬────────────────────────────────┘
                         │ execute() / execute_stream()   （单次任务，每次重置上下文）
                         │ chat()    / chat_stream()      （多轮对话，保留历史）
┌────────────────────────▼────────────────────────────────┐
│                    ReactAgent                            │
│                                                         │
│  ┌──────────────┐  ┌────────────┐  ┌─────────────────┐  │
│  │ContextManager│  │ToolManager │  │  SkillManager   │  │
│  │ (压缩/历史)  │  │(注册/执行) │  │ (Skill 元数据)  │  │
│  └──────────────┘  └────────────┘  └─────────────────┘  │
│                                                         │
│  ┌──────────────┐  ┌────────────┐  ┌─────────────────┐  │
│  │  RuntimeState│  │   Store    │  │HumanApprovalMgr │  │
│  │ (运行时恢复) │  │(长期记忆)  │  │  (审批 Guard)   │  │
│  └──────────────┘  └────────────┘  └─────────────────┘  │
│                                                         │
│  ┌──────────────────────────────────────────────────┐   │
│  │              Subagent 注册表                      │   │
│  └──────────────────────────────────────────────────┘   │
└────────────────────────┬────────────────────────────────┘
                         │ HTTP（模型选择 wire protocol）
┌────────────────────────▼────────────────────────────────┐
│                  LLM Provider                            │
│   （Responses / Anthropic Messages / Chat Completions）  │
└─────────────────────────────────────────────────────────┘
```

Provider 是用户自定义的连接。每个模型关联一个 Provider，明确选择 Responses、
Anthropic Messages 或 Chat Completions，并声明文本、图片、音频、视频输入能力。

---

## 功能矩阵

| 功能                    | API / 配置字段                                           | 默认值  |
| ----------------------- | -------------------------------------------------------- | ------- |
| 单次任务执行            | `execute()` / `execute_stream()`                         | —       |
| **多轮对话**            | **`chat()` / `chat_stream()`**                           | —       |
| 工具调用                | `enable_tool`                                            | `true`  |
| 版本化任务图            | `task_create` / `task_update` / `task_list`              | 已注册  |
| Subagent 编排           | `enable_subagent`                                        | `false` |
| 长期记忆 (Store)        | `enable_memory`                                          | `false` |
| 人工介入                | `enable_human_in_loop`                                   | `false` |
| 上下文压缩              | 通过 `set_compressor()`                                  | 无      |
| 线程持久化 / 恢复       | `conversation_id` + `state_store`（`RuntimeStateStore`） | 无      |
| transcript/history 投影 | `conversation_id` + `ConversationStore`                  | 无      |

---

## 示例文件

所有示例按 `验收样例`、`条件验收样例`、`教学示例` 三类维护。
完整分层清单和维护规则见 `echo-agent-learning/examples/README.md`。

| 示例                                      | 演示功能                                                                  |
| ----------------------------------------- | ------------------------------------------------------------------------- |
| `echo-agent-learning/examples/demo01_tools.rs`                | 基础工具注册与调用                                                        |
| `echo-agent-learning/examples/demo02_tasks.rs`                | DAG 任务规划                                                              |
| `echo-agent-learning/examples/demo03_approval.rs`             | 人工审批                                                                  |
| `echo-agent-learning/tests/example_contracts/demo04_subagent.rs`             | Subagent 编排                                                             |
| `echo-agent-learning/examples/demo05_compressor.rs`           | 上下文压缩                                                                |
| `echo-agent-learning/examples/demo06_mcp.rs`                  | MCP 协议集成                                                              |
| `echo-agent-learning/examples/demo07_skills.rs`               | Skill 系统                                                                |
| `echo-agent-learning/examples/demo08_external_skills.rs`      | 外部 SKILL.md 加载                                                        |
| `echo-agent-learning/examples/demo09_file_shell.rs`           | 文件和 Shell 工具                                                         |
| `echo-agent-learning/examples/demo10_streaming.rs`            | 流式输出                                                                  |
| `echo-agent-learning/examples/demo11_callbacks.rs`            | 生命周期回调                                                              |
| `echo-agent-learning/tests/example_contracts/demo12_resilience.rs`           | 容错与重试                                                                |
| `echo-agent-learning/examples/demo13_tool_execution.rs`       | 工具执行配置                                                              |
| `echo-agent-learning/examples/demo15_structured_output.rs`    | 结构化输出（extract / JSON Schema）                                       |
| `echo-agent-learning/examples/demo17_chat.rs`                 | 多轮对话（chat / chat_stream / reset）                                    |
| `echo-agent-learning/examples/demo18_semantic_memory.rs`      | Store 语义搜索（EmbeddingStore / 向量检索）                               |
| `echo-agent-learning/examples/demo19_guard.rs`                | Guard 系统（规则 / LLM 内容过滤）                                         |
| `echo-agent-learning/examples/demo20_audit.rs`                | 审计日志                                                                  |
| `echo-agent-learning/tests/example_contracts/demo24_topology.rs`             | 多 Agent 拓扑可视化                                                       |
| `echo-agent-learning/examples/demo25_macros.rs`               | 宏系统综合展示                                                            |
| `echo-agent-learning/examples/demo26_provider_factory.rs`     | 动态 LLM 工厂                                                             |
| `echo-agent-learning/examples/demo27_sqlite_memory.rs`        | SQLite 持久化记忆                                                         |
| `echo-agent-learning/examples/demo28_workflow.rs`             | 工作流管道                                                                |
| `echo-agent-learning/examples/demo29_sandbox.rs`              | 沙箱执行                                                                  |
| `echo-agent-learning/tests/example_contracts/demo30_mcp_server.rs`           | MCP 服务端模式                                                            |
| `echo-agent-learning/tests/example_contracts/demo31_memory_tools.rs`         | 记忆工具注入                                                              |
| `echo-agent-learning/examples/demo32_token_budget.rs`         | Token 预算控制                                                            |
| `echo-agent-learning/examples/demo33_retry_policy.rs`         | 统一重试策略                                                              |
| `echo-agent-learning/tests/example_contracts/demo34_workflow_stream.rs`      | 工作流流式输出                                                            |
| `echo-agent-learning/examples/demo35_dynamic_tools.rs`        | 动态工具管理                                                              |
| `echo-agent-learning/examples/demo36_multimodal.rs`           | 多模态消息                                                                |
| `echo-agent-learning/tests/example_contracts/demo37_declarative_workflow.rs` | YAML/JSON 声明式工作流                                                    |
| `echo-agent-learning/examples/demo38_im_channels.rs`          | IM 频道集成                                                               |
| `echo-agent-learning/tests/example_contracts/demo39_workflow.rs`             | 图工作流引擎                                                              |
| `echo-agent-learning/examples/demo40_snapshot.rs`             | 快照与回滚                                                                |
| `echo-agent-learning/examples/demo41_web_tools.rs`            | Web 搜索与页面获取                                                        |
| `echo-agent-learning/examples/demo42_playwright_mcp.rs`       | Playwright MCP 浏览器自动化                                               |
| `echo-agent-learning/tests/example_contracts/demo43_data_tools.rs`           | 数据工具（Excel / CSV / Word / 文本）                                     |
| `echo-agent-learning/examples/demo44_code_laboratory.rs`      | 代码执行助手                                                              |
| `echo-agent-learning/examples/demo45_customer_service.rs`     | 智能客服                                                                  |
| `echo-agent-learning/examples/demo46_data_analyst.rs`         | 数据分析助手                                                              |
| `echo-agent-learning/examples/demo47_enterprise.rs`           | 企业工作流自动化                                                          |
| `echo-agent-learning/examples/demo48_personal_assistant.rs`   | 个人智能助理                                                              |
| `echo-agent-learning/examples/demo49_research_agent.rs`       | 研究与报告助手                                                            |
| `echo-agent-learning/tests/example_contracts/demo50_eval.rs`                 | 评估系统：用例、标准、约束、轨迹回放、触发准确率、HTML 报告               |
| `echo-agent-learning/tests/example_contracts/demo51_self_improvement.rs`     | 自进化：Analyzer 失败检测、Curator 技能生命周期、TrajectorySaver 微调数据 |
