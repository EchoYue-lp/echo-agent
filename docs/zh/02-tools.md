# 工具系统（Tools）

## 是什么

Unix 下 command-cell 与 direct-shell 取消会清理启动的进程组。负数进程组 ID 放在
`kill -KILL --` 之后，确保不同平台工具把它当作目标，而非选项或信号编号；子进程回收
继续由既有生命周期 owner 负责。

工具（Tool）是 Agent 与外部世界交互的唯一手段。LLM 通过 JSON Schema 了解工具的能力，决定何时调用、传入什么参数，框架负责实际执行并将结果返回给 LLM。

---

## 解决什么问题

LLM 本身是纯文本模型，不能直接：
- 执行代码或系统命令
- 查询实时数据（天气、股价、数据库）
- 读写文件
- 调用外部 API

工具系统提供了标准化的桥梁，让 LLM 能以"声明式调用"的方式驱动任意外部能力。

---

## 架构

直接适配器可在执行 Tool 前调用 `tools::execution::validate_tool_input`，复用
ToolManager 的 JSON Schema 与自定义输入校验。该入口不增加注册表、重试、超时或
取消行为；工具定义仍是唯一输入权威，畸形参数在副作用之前明确失败。

```
Tool trait                       ← 所有工具实现的统一接口
    │
ToolManager                      ← 注册表 + 执行器
    ├─ register(tool)
    ├─ execute_tool(name, params) ← 统一执行入口（含超时、重试、并发限流）
    └─ to_openai_tools()          ← 序列化为 OpenAI function-calling 格式

内置工具（builtin）：
    ├─ task_create / task_update ← 版本化任务图 CRUD
    ├─ task_list                 ← 读取已提交任务图版本
    ├─ agent_tool                ← 分派任务给已注册 Subagent
    ├─ human_in_loop             ← 向人类请求文本输入
    ├─ recall / search_memory    ← 已批准记忆的 Store 召回
    ├─ remember / forget         ← 安装 MemoryLayerManager 后的 journal 写入

扩展工具（开箱即用）：
    ├─ tools/files       ← 文件操作（原标准 files 块，产物读取独立）
    ├─ tools/shell       ← Shell 命令执行
    ├─ tools/web         ← Web 搜索 + 网页获取（feature: web）
    ├─ tools/media       ← PDF、Excel、Word、图片（feature: media）
    ├─ tools/data        ← Polars 数据分析（13 个工具，feature: data）
    ├─ tools/chart       ← 图表生成（feature: chart）
    ├─ tools/rag         ← RAG 索引/搜索/分块（feature: rag）
    ├─ tools/research    ← ArXiv、Semantic Scholar、PDF 下载、BibTeX（feature: research）
    ├─ tools/database    ← SQL 数据库工具（feature: database）
    └─ tools/others      ← 数学计算、天气查询等示例工具

实际注册集合取决于 features，以 StandardToolPack 与运行时 ToolManager 为准。
```

---

## Tool trait 完整定义

> **v0.2.0 起 trait 签名已变更。** 不再使用 `#[async_trait]`，`execute` 返回 `BoxFuture`。

```rust
pub trait Tool: Send + Sync {
    /// 工具名称（暴露给 LLM 的稳定标识符）
    fn name(&self) -> &str;

    /// 工具描述（人类可读）
    fn description(&self) -> &str;

    /// JSON Schema 参数定义
    fn parameters(&self) -> serde_json::Value;

    /// 执行工具（核心方法，必须实现）
    fn execute<'a>(
        &'a self,
        parameters: ToolParameters,
    ) -> BoxFuture<'a, Result<ToolResult>>;

    // ── 以下为可选方法，均有默认实现 ──

    /// 流式执行，产生增量 ToolStreamEvent
    fn execute_stream<'a>(
        &'a self,
        params: ToolParameters,
    ) -> BoxFuture<'a, Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>>;

    /// 是否支持流式执行（默认 false）
    fn supports_streaming(&self) -> bool;

    /// 执行前参数校验（默认 Ok(())）
    fn validate_parameters<'a>(
        &'a self,
        params: &'a ToolParameters,
    ) -> BoxFuture<'a, Result<()>>;

    /// 所需权限列表（默认空 = 无需权限）
    fn permissions(&self) -> Vec<ToolPermission>;

    /// 风险级别（默认 Standard）
    fn risk_level(&self) -> ToolRiskLevel;

    /// 人类可读的能力描述（默认根据 risk_level 生成）
    fn capability_description(&self) -> &str;
}
```

### 方法说明

| 方法 | 必须实现 | 默认值 | 用途 |
|------|---------|--------|------|
| `name()` | ✅ | — | 工具标识符 |
| `description()` | ✅ | — | LLM 看到的工具描述 |
| `parameters()` | ✅ | — | JSON Schema 参数定义 |
| `execute()` | ✅ | — | 核心执行逻辑 |
| `execute_stream()` | ❌ | 包装 `execute()` 为单个 `Complete` 事件 | 流式进度输出 |
| `supports_streaming()` | ❌ | `false` | 声明是否支持流式 |
| `validate_parameters()` | ❌ | `Ok(())` | 执行前参数校验 |
| `permissions()` | ❌ | `vec![]` | 声明所需权限 |
| `risk_level()` | ❌ | `Standard` | 风险分类 |
| `capability_description()` | ❌ | 根据 risk_level 生成 | 人类可读能力描述 |

---

## ToolResult 与 ToolResultKind

### ToolResult

```rust
pub struct ToolResult {
    pub kind: ToolResultKind,        // 结果类型分类
    pub success: bool,               // 是否成功
    pub output: String,              // 文本输出
    pub error: Option<String>,       // 错误信息
    pub failure: Option<ToolFailure>, // 类型化失败与恢复事实
    pub data: Option<Value>,         // 结构化 JSON 数据
    pub truncated: bool,             // 是否被截断
    pub mime_type: Option<String>,   // MIME 类型
    pub artifact: Option<ToolOutputArtifactRef>, // 完整 spill 输出
    pub metadata: HashMap<String, String>, // 元数据
}
```

**构造函数：**

| 方法 | 用途 |
|------|------|
| `ToolResult::success(output)` | 成功文本结果 |
| `ToolResult::success_json(data)` | 成功 JSON 结果 |
| `ToolResult::success_with_kind(kind, output)` | 带类型分类的成功结果 |
| `ToolResult::error(msg)` | 失败结果 |
| `with_artifact(reference)` | 附加完整的类型化输出 artifact |

**链式构造器：**

```rust
ToolResult::success("output")
    .with_meta("file_path", "/tmp/result.csv")
    .with_mime_type("text/csv")
    .with_truncated(true)
```

### 远端失败与重试权威

`ToolError::RemoteFailure` 承载工具身份、安全诊断、可选 HTTP 状态和既有
`ToolFailure`，保留类别、恢复、副作用和 retry-after 事实；`SearchProvider::search`
与普通 `ExecutionFailed` 构造方式不变。超时、取消继续使用已有变体；无法分类的旧错误
沿原保守分类处理，不通过错误文案决定重试。

Shell的`SandboxExecutor::execute_stream`默认适配可能先完成整个缓冲执行，再返回错误；
建流失败不代表命令尚未开始。已有`RemoteFailure`中的`ToolFailure`原样进入结果，保留
已知无副作用、可能/已确认副作用、恢复方式和重试提示；缺少类型化声明的错误与流内失败
按可能副作用保守处理。耗时记录实际等待，不能把等待后失败一律记作0毫秒。

provider 不新增失败重试。DDG 仍保留 HTML→Instant Answer 原策略，一次逻辑尝试
可以包含两次 HTTP 请求。只有 ToolManager 执行有限重试，保留有效 Retry-After，
通过原 context 取消等待；server 最低等待超过现有30秒上限时返回原失败，不提前请求。
SDK direct 只投影事实，不自动继承该重试循环，也不因此接受新的错误值。
源码、消费者与实际资格边界见 [ADR0095](../adr/0095-structured-tool-remote-failures.md)。

### ToolResultKind

```rust
pub enum ToolResultKind {
    Text,                                    // 纯文本
    Json,                                    // 结构化 JSON
    Image { mime_type: String },             // 图片
    Table { columns: Vec<String>, rows: Vec<Vec<String>> }, // 表格
    Diff { unified_diff: String },           // unified diff
    FileReference { path: String },          // 文件引用
    CommandOutput { exit_code: Option<i32> }, // 命令输出
    StructuredError { error_code: String },  // 结构化错误
}
```

下游消费者（CLI 渲染、trace 分析、eval 打分）可根据 `kind` 做差异化处理，无需解析 `output` 字符串。
完整 spill 输出只由 `artifact` 承载；消费者不得从 `metadata` 重建路径、摘要、大小或
retention。应用在暴露引用前，可以按自己的已注册根目录和 retention policy 验证该类型化引用。

---

## ToolStreamEvent（流式工具事件）

```rust
pub enum ToolStreamEvent {
    /// 进度通知
    Progress { message: String, percent: Option<u8> },
    /// 增量输出片段
    PartialOutput { chunk: String },
    /// 终止事件，携带最终 ToolResult（流在此事件后结束）
    Complete(ToolResult),
}
```

实现流式工具：

```rust
impl Tool for LongRunningTool {
    // ... name / description / parameters ...

    fn supports_streaming(&self) -> bool { true }

    fn execute_stream<'a>(
        &'a self,
        params: ToolParameters,
    ) -> BoxFuture<'a, Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>> {
        Box::pin(async move {
            let stream = async_stream::stream! {
                yield ToolStreamEvent::Progress {
                    message: "Starting...".into(),
                    percent: Some(0),
                };
                // ... 中间步骤 ...
                yield ToolStreamEvent::PartialOutput {
                    chunk: "partial result...".into(),
                };
                yield ToolStreamEvent::Progress {
                    message: "Done".into(),
                    percent: Some(100),
                };
                yield ToolStreamEvent::Complete(
                    ToolResult::success("final result")
                );
            };
            Ok(Box::pin(stream))
        })
    }

    fn execute<'a>(
        &'a self,
        params: ToolParameters,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        // 非流式回退
        Box::pin(async move { Ok(ToolResult::success("final result")) })
    }
}
```

---

## 子智能体身份与上行通道

当工具运行在**被派发的 Subagent** 内部时,`ToolContext` 额外携带两样东西:

- `subagent_lineage: Option<SubagentLineage>` — 本次 attempt 的身份快照
  (自己的角色名/execution_id/run_id、父 agent、父 execution/event id、
  `root/<child>/...` 树路径、task_id/attempt/plan_revision)。主 Agent 调用
  时为 `None`。框架在 dispatch 时自动盖章;调用方(如 `agent_tool`)预先
  填写的亲缘字段优先。
- `uplink: Option<SubagentUplinkFn>` — 上行通道,由派发方安装。通过内置
  `subagent_message` 工具(需 `register_subagent_message_tools()`)可向父
  agent 发送 `report`/`escalate` 或向兄弟 attempt 发送 queue-only 消息;
  交付不阻塞发送方,回执是 `SubagentUplinkReceipt`。默认 sink 经共享控制面
  投递,并通过发送者的活动 publisher 发出 enveloped `SubagentEvent::UplinkReceived`;
  应用可安装自定义 sink 接管路由
  (journal、暂停策略等)。详见 ADR 0027 与
  `echo-agent-learning/examples/demo50_subagent_communication.rs`。

---

## 保留调用期资源

某些由应用持有的资源必须一直存活到已经启动的工具工作真正结算，例如 owned
并发许可、临时 workspace owner 或外部服务 lease。应用可以把它们作为 opaque
guard 附加到单次调用：

```rust
use echo_agent::agent::AgentInvocationContext;
use echo_agent::tools::InvocationResourceGuard;

let invocation = AgentInvocationContext {
    resource_guards: vec![InvocationResourceGuard::new(my_owned_lease)],
    ..AgentInvocationContext::default()
};
```

框架会沿 `AgentRunSnapshot`、`ExternalRunContext`、Subagent dispatch 和
`ToolContext` 克隆这些 guard。工具如果启动独立异步任务或 blocking 工作，必须把
`context.resource_guards` 克隆进该 owned task。这样即使 caller 被丢弃，资源也不会
在实际工作结算前提前释放。
`Agent` trait 的默认 value-scoped 方法也会把完整 invocation 保留在返回的 stream
中，因此第三方 Agent 即使没有 override context-aware 方法，也具有相同生命周期语义。

被包装的值有意保持 opaque：工具只能保留 guard，不能通过该 API downcast 或读取
应用状态。Debug 输出只包含 guard 的 Rust 类型名和数量，不会格式化内部值。
当一次调用包含多种资源时，可用 `guard.retains::<MyLease>()` 做精确类型过滤；该谓词
不会返回内部值。若 guard 包装的是 `Arc<MyLease>`，则应查询
`retains::<Arc<MyLease>>()`。

当多个 guard 保留相同资源类型时，可以附加 immutable typed descriptor，并在不暴露
descriptor 值的情况下匹配：

```rust
#[derive(PartialEq, Eq)]
struct LeaseIdentity {
    scope: &'static str,
    generation: u64,
}

let guard = InvocationResourceGuard::new_identified(
    my_owned_lease,
    LeaseIdentity { scope: "workspace", generation: 7 },
);

assert!(guard.matches_identity(&LeaseIdentity {
    scope: "workspace",
    generation: 7,
}));
```

`matches_identity` 只有在 descriptor 的具体类型和值都相等时才返回 `true`；identity
缺失、类型错误或值不等都会返回 `false`。该 API 只返回布尔值，Debug 不输出 identity
值，也不提供 getter 或 downcast。

所有权和传播决策见
[ADR 0005](../adr/0005-invocation-resource-lifetime.md)。

---

## ToolRiskLevel（风险级别）

```rust
pub enum ToolRiskLevel {
    ReadOnly,   // 只读操作，无副作用
    Standard,   // 标准操作，有限副作用
    Dangerous,  // 危险操作，不可逆副作用
}
```

工具通过 `risk_level()` 声明风险：

```rust
impl Tool for DeleteFileTool {
    fn risk_level(&self) -> ToolRiskLevel { ToolRiskLevel::Dangerous }
    fn capability_description(&self) -> &str { "删除文件 — 不可逆操作" }
    // ...
}
```

`ReactAgentBuilder::readonly_tools()` 同时约束标准工具包和自定义工具。自定义工具
必须声明只读 `ToolCapabilities` 才会在构造时注册。调用期间后续注册的变更工具
也不会出现在模型工具面中，默认执行管线会拒绝其调用。此边界按能力声明判定，
不依赖工具名称。
框架观察工具 `task_list`、`list_cells` 和 `subagent_list` 声明只读能力。
`task_create`、`task_update`、`stop_cell` 和 `subagent_message` 仍是变更工具。
基于 Store 的记忆召回会更新持久化召回统计；分层记忆搜索可能先结算待处理
的持久化变更，因此两类记忆搜索都按变更工具处理。

风险分类器 `ToolRiskClassifier`（在 `echo-execution` 中）会自动根据工具名称细分为 7 类风险：

| 类别 | 风险等级 | 示例工具 |
|------|---------|---------|
| `ReadOnly` | 0 | `read_file`、`grep`、`git_status` |
| `NetworkCall` | 1 | `web_fetch`、`web_search` |
| `FileWrite` | 2 | `apply_patch` |
| `GitWrite` | 2 | `git_commit`、`git_push` |
| `DatabaseWrite` | 2 | `db_execute`、`sql` |
| `ShellExec` | 3 | `shell`、`execute` |
| `Destructive` | 3 | `delete_file`、`drop_table` |

详见 [安全与权限](./security.md) 了解完整的权限模型、规则引擎和风险分类。

---

## ToolCallParams（类型安全参数）

从 LLM 传来的原始 JSON 参数可以通过 `ToolCallParams` 做类型安全的提取和校验：

```rust
use echo_agent::tools::{ToolCallParams, ParamValue};

let params = ToolCallParams::from_value(&raw_json);

// 类型安全提取
let path: Option<&str> = params.get_str("path");
let count: Option<f64> = params.get_number("count");
let force: Option<bool> = params.get_bool("force");

// 必填参数校验
params.validate_required("path", "string")?;
```

---

## 如何实现一个自定义工具

实现 `Tool` trait（注意：不再使用 `#[async_trait]`，`execute` 返回 `BoxFuture`）：

```rust
use echo_agent::tools::{Tool, ToolParameters, ToolResult, ToolRiskLevel};
use echo_agent::tools::permission::ToolPermission;
use echo_agent::error::Result;
use echo_agent::tools::ToolCallParams;
use serde_json::{Value, json};
use futures::future::BoxFuture;

struct TranslateTool;

impl Tool for TranslateTool {
    fn name(&self) -> &str {
        "translate"
    }

    fn description(&self) -> &str {
        "将文本翻译为目标语言"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text":   { "type": "string", "description": "要翻译的文本" },
                "target": { "type": "string", "description": "目标语言，如 'en', 'zh', 'ja'" }
            },
            "required": ["text", "target"]
        })
    }

    fn execute<'a>(
        &'a self,
        params: ToolParameters,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let typed = ToolCallParams::from_params(&params);
            let text = typed.get_str("text").unwrap_or("");
            let target = typed.get_str("target").unwrap_or("en");
            // 调用实际翻译 API ...
            let result = format!("（已翻译到 {}）{}", target, text);
            Ok(ToolResult::success(result))
        })
    }

    // ── 可选：声明权限和风险 ──

    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Network]  // 需要网络访问
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::ReadOnly  // 只读操作
    }

    // ── 可选：参数校验 ──

    fn validate_parameters<'a>(
        &'a self,
        params: &'a ToolParameters,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let typed = ToolCallParams::from_params(params);
            typed.validate_required("text", "string")
                .map_err(|e| echo_agent::error::ReactError::Other(e))?;
            typed.validate_required("target", "string")
                .map_err(|e| echo_agent::error::ReactError::Other(e))?;
            Ok(())
        })
    }
}
```

---

## 注册与使用

```rust
use echo_agent::prelude::*;

let config = AgentConfig::new("qwen3-max", "agent", "你是一个翻译助手")
    .enable_tool(true);

let mut agent = ReactAgent::new(config);
agent.add_tool(Box::new(TranslateTool));
// 或批量注册：agent.add_tools(vec![...]);

let answer = agent.execute("把'你好世界'翻译成英文").await?;
```

---

## 工具执行配置（超时 / 重试 / 并发）

`ToolExecutionConfig` 控制所有工具的执行行为：

```rust
use echo_agent::tools::ToolExecutionConfig;

let exec_config = ToolExecutionConfig {
    timeout_ms:      5_000,  // 单次超时 5 秒（0 = 不限制）
    retry_on_fail:   true,   // 失败自动重试
    max_retries:     2,      // 最多重试 2 次
    retry_delay_ms:  300,    // 首次重试延迟 300ms，指数退避
    max_concurrency: Some(3),// 并行工具调用最多 3 个同时执行
};

let config = AgentConfig::new("qwen3-max", "agent", "...")
    .tool_execution(exec_config);
```

**指数退避重试**：第 1 次重试延迟 300ms，第 2 次 600ms，第 3 次 1200ms...

---

## 限制特定工具

通过 `allowed_tools` 白名单，限制 Agent 只能使用指定工具，常用于 Subagent 的能力边界控制：

```rust
use echo_agent::tools::others::math::{AddTool, SubtractTool};

let config = AgentConfig::new("qwen3-max", "math_only", "只做加减法")
    .allowed_tools(vec!["add".to_string(), "subtract".to_string()]);

let mut agent = ReactAgent::new(config);
// 即使注册了其他工具，只有 add 和 subtract 会实际暴露给 LLM
agent.add_tools(vec![
    Box::new(AddTool),
    Box::new(SubtractTool),
]);
```

---

## 内置工具列表

| 工具名 | 模块 | 说明 |
|--------|------|------|
| `task_create` | builtin | 原子创建任务图或追加任务 |
| `task_update` | builtin | 应用乐观并发任务图 patch |
| `task_list` | builtin | 读取已提交任务图版本 |
| `agent_tool` | builtin | 分派任务到 Subagent |
| `human_in_loop` | builtin | 请求人类输入 |
| `remember` | builtin | 向 Store 写入记忆 |
| `recall` | builtin | 从 Store 检索记忆 |
| `forget` | builtin | 从 Store 删除记忆 |
| `read_file` | files | 读取文件内容 |
| `write_file` | files | 写入文件内容 |
| `shell` | shell | 执行 Shell 命令 |
| `add`/`subtract`/... | others | 数学运算（示例） |
| `get_weather` | others | 天气查询（示例） |
| `web_search` | web | Web 搜索（需 `web` feature） |
| `web_fetch` | web | 获取网页内容并转文本（需 `web` feature） |
| `arxiv_search` | research | 搜索 ArXiv 学术论文（需 `research` feature） |
| `semantic_scholar_search` | research | 搜索 Semantic Scholar（需 `research` feature） |
| `pdf_fetch` | research | 从 URL 下载并解析 PDF（需 `research` feature） |
| `bibtex_generate` | research | 从论文元数据生成 BibTeX（需 `research` feature） |
| `rag_index` | rag | 文档分块和向量索引（需 `rag` feature） |
| `rag_search` | rag | 索引文档的语义搜索（需 `rag` feature） |
| `rag_chunk_document` | rag | 预览文档分块，不写入索引（需 `rag` feature） |
| `excel_read` / `excel_write` / ... | media | Excel 读写/分析（6 个工具，需 `media` feature） |
| `data_read` / `data_filter` / ... | data | Polars 数据分析（13 个工具，需 `data` feature） |
| `generate_chart` | chart | 图表生成（需 `chart` feature） |
| `db_query` / `db_schema` | database | SQL 数据库工具（需 `database` feature） |

对应示例：`echo-agent-learning/examples/demo01_tools.rs`、`echo-agent-learning/examples/demo09_file_shell.rs`、`echo-agent-learning/examples/demo13_tool_execution.rs`、`echo-agent-learning/tests/example_contracts/demo64_tool_pipeline.rs`

`rag_chunk_document` 的 `chunk_size`、`overlap` 和每个块的 `char_count` 均以 Unicode
标量值计数。`preview` 最多包含 200 个标量值，仅在省略了字符时 `truncated` 才为 true。
例如 `中文😀甲` 的 `char_count` 为 4；70 个中文字符虽然占 210 个 UTF-8 字节，预览仍
完整，`truncated` 为 false。该预览操作不修改 RAG 索引。

`generate_chart` 的 width/height 使用 `0..=4294967295` 范围的无符号整数，保持原
`u32` 表示，不回绕、不截断。只有缺省才使用 600/400；显式 null、负数、非整数、
字符串、布尔值和超范围整数返回明确错误，零尺寸仍被支持。原工具 schema 约束数值范围，直接
执行还要求 serde_json 整数表示；`1.0` 等浮点表示明确报错，不使用默认值。此约束
不新增资源限额。

`generate_chart` 的默认 JSON 分支保留原 pretty JSON `output`，保留原 Text kind，并以 `data` 和 `mime_type=application/vnd.vegalite.v5+json`
声明完整公开 spec；这是新增的可选公开副本，不能据 output 未变就称整个序列化返回无变化。
只在原 pretty JSON 不超过既有 `DEFAULT_TOOL_OUTPUT_ARTIFACT_THRESHOLD_BYTES`（1MiB）的
字节预算时附加 data/MIME；这是副本资格，不限制原工具执行或截断返回。超大 spec 仍保留原
output，由既有 artifact/截断机制处理。没有 Guard 改写或预算截断时，tool→Message 仍消费原 output，新增 data 不直接替代它。
配置了 Guard 或输出预算时仍由原 pipeline 决定；新增 data/MIME 也会参加 Guard 检查，
可能影响该路径，不能泛称全部模型 wire 不变。内容替换后原 pipeline 会清理这些投影，
不在其后补回。
HTML 分支保持原独立页面文本，
不冒充 JSON spec。MIME 使用 [JupyterLab 的既有 Vega-Lite 格式](https://github.com/jupyterlab/jupyterlab/blob/main/packages/vega5-extension/src/index.ts)，不是应用私有协议。
该声明只说明公开产物格式，不证明工具是 builtin、不赋予额外权限或执行/最终发布资格。
消费方须核对原调用/执行来源以及成功、未截断和完整 schema；失败或经 Guard 替换后
缺失的结构化投影不能靠输出字符串补造。扩展主动声明相同格式时可被视为公开图表，
同名但只返回普通文本的工具不因此成为图表 producer。

---

## ToolChoice 枚举（v0.2.1 新增）

控制 LLM 如何调用工具的类型安全枚举：

| 变体 | 含义 | OpenAI 格式 |
|------|------|------------|
| `Auto` | 模型自行决定是否调用工具（默认） | `"auto"` |
| `None` | 禁止调用任何工具 | `"none"` |
| `Required` | 必须调用至少一个工具 | `"required"` |
| `Function { name }` | 强制调用指定工具 | `{"type":"function","function":{"name":"..."}}` |

```rust
use echo_agent::llm::ToolChoice;

// 让模型自行决定
let choice = ToolChoice::Auto;

// 强制调用特定工具
let choice = ToolChoice::function("web_search");

// 禁止工具调用
let choice = ToolChoice::None;
```

---

## 工具执行管线（ToolExecutionPipeline）

> **新增于 v0.2.0。** 可配置的多阶段工具执行流水线。

工具调用不再直接执行，而是经过一条可插拔的管线处理。每个阶段可以检查、修改、拦截或增强工具执行行为。

### 管线阶段

默认管线在发布调用或执行工具前检查可见性、计划模式、Hook、权限和最终有效输入。
执行后，PostToolUse Hook 与输出守卫先于输出预算、Trace、Audit 和终态回调。
执行后拦截不会抹去已经发生的副作用，也不会跳过其终态观察。工具参数由
ToolManager 在执行边界校验；不存在独立的 ParseValidate 阶段。

[demo64 可执行合同](../../echo-agent-learning/tests/example_contracts/demo64_tool_pipeline.rs)
从真实默认管线调用发出的结构化事件打印完整阶段顺序，并对生产顺序检查上述约束。

### 配置管线

```rust
use echo_agent::agent::ToolExecutionPipeline;
use echo_agent::prelude::*;

let pipeline = ToolExecutionPipeline::default();

let agent = ReactAgentBuilder::new()
    .model("your-model")
    .tool_execution_pipeline(pipeline)
    .build()?;
```

详见 [demo64_tool_pipeline.rs](../../echo-agent-learning/tests/example_contracts/demo64_tool_pipeline.rs)。

### 宿主的物理尝试前准入

`ToolExecutionScope.before_effect(context, invocation)` 提供可选异步宿主合同，默认透传。ToolManager 在最终输入/权限、执行 permit、重试等待与取消检查后，于每次实际工具尝试前等待该合同；流式与非流式路径均适用。原管线通过 `ToolContext.canonical_invocation` 传递 Hook/HITL 改写后的实际调用，Manager 核工具名与参数一致。宿主可以在此用已捕获的原 owner 验证必要准入，失败则该尝试不调用工具；Framework 不规定宿主表结构，也不从 `InvocationResourceGuard` 读取服务。

`ToolExecutionScope.terminal_result(context, result)` 是同一原调用绑定上的可选默认空操作。Framework 在一次逻辑调用已得到规范 `ToolResult` 后调用它，位置晚于权限/HITL、物理重试、后置 hook、输出 guard 与预算截断，且早于结果进入 Agent 上下文和事件通知。缓存命中和已有 typed 失败也沿此边界保存；缓存不会调用 `before_effect`，只保留 `metadata.framework_result_source=read_cache`，不冒充新的物理尝试。拒绝发生在形成 typed 结果之前或执行仍为 `ExecutionNotSettled` 时不调用终态保存。宿主可用该回调把原 owner 的最终 typed 结果直接写入 SQLite；写失败会阻止结果交给模型或事件消费者，但不会重跑工具或声称外部效果已回滚。`before_effect` 仍只负责物理尝试前准入，`scope` 仍只安装宿主资源。`ToolResult.model_content` 仍为只用于当前模型对话的 live 投影，按其 `serde(skip)` 合同不承诺重启后恢复模型专用富媒体内容。

`ToolExecutionScope.stream_output(context, channel, chunk)` 默认空操作，由 ToolManager 在原物理准入后消费真实 stdout/stderr/log 分块时等待。无输出 Guard 时，宿主可由原调用绑定批量保存分块；有 Guard 时，私有管线保留原准入/资源行为并屏蔽 raw 分块回调和提前展示，只交付经 Guard 的最终结果。流分块保存失败不会取消、停止排空或重试物理工具。Echo 将已提交分块保留、丢弃未提交失败尾部，并在持久化的最终 `ToolResult.metadata.stream_capture_complete=false` 明示详情不完整；真实工具 success/failure 与 runtime 事件保持原值。分页的 `complete` 只表示当前可读页已读尽，不能代替流捕获完整性。

`ToolExecutionScope.resolve_artifact(context, original_path, expected_sha256)` 是只读的可选路径解析合同，默认返回 `None`，独立宿主沿原配置根读取。宿主可以对当前调用的确切 artifact 引用返回有界根、相对路径、完整字节数和 SHA-256；Framework 仍使用原 artifact reader 验证内容、长度及分页 cursor。宿主若有已验证恢复包但找不到该引用，必须返回错误而不能退回旧绝对路径；`None` 只表示未安装此恢复映射。

此终态是 `ToolResult` 的可序列化权威字段；`ToolResult.model_content` 仍是只用于当前模型对话的 live 投影，遵守其既有 `serde(skip)` 合同，不承诺重启后恢复模型专用富媒体内容。

## 绑定实际位置的文件工具

原标准 files 块的 `read_file`、`list_dir`、`grep`、`glob`、`apply_patch`、
`diff`、`repo_map`、`code_search` 可使用一个不可变的
`tools::filesystem::FileSystem`。通过 `StandardToolPack::with_file_system`
或 `ReactAgentBuilder::file_system` 注入；未注入时继续本机 I/O。
每次调用仍使用真实 `ToolContext.working_dir`，包括隔离 checkout，
不新增 remote 工具名或模型可见的目标参数。

`read_file` 在解码和分页前对实际读取的完整 raw bytes 形成 `metadata.content_hash`，另保 `metadata.path` 与原分页/编码信息；返回的局部正文只表示选中范围。宿主采纳文件证据时仍须从原 FileSystem 复核完整 SHA/字节数和实际 canonical 路径、位置绑定，不能用片段正文、文件名或缓存命中替代一次新的完整观测。

同步 provider 操作在调用方已有 blocking 边界执行，原工具将 invocation guards
保留至实际 I/O 结算。本机错误保留实际种类，远端错误保留原类型化恢复事实。
不确定写入不能自动重放，也不能假称已经回滚；原子写必须在目标上确实原子，
无法支持时明确报错。原 Git checkpoint 算法提供文件/结构化执行适配入口，
Git 查询失败不代表可以静默跳过恢复保护。

文件工具注入不会自动替换模型前项目上下文。已有 InstructionProvider 的应用应
经同一 provider 成功准备规则，再显式配置 `auto_project_rules(false)`，
避免框架自动本机规则流重复读取。原 InstructionResolver 也提供
`resolve_with_file_system`，复用优先级并返回来源错误。
Skill 后续激活、资源和脚本保持自身来源；用户级来源不继承项目远端 executor。

执行复用现有 `ReactAgent::set_sandbox_executor`。绑定目标的 Git、持久化
`run_code` 脚本校验使用匹配环境；`run_code` 仍要求真实 OsSandbox 收据。
后台 command cell 携实际 executor 和原 guards，请求停止后由原物理 owner
等待 backend 结算。命令 guards/cancel 只在运行时传递，不序列化。
已捕获的 `read_artifact` 工具日志继续由原本机产物 owner 读取。


`discover_skills_with_sources` 分别接收项目与已有本机 executor，每个 Skill
及其命令 hook 保留对应来源。应用可用 `HookRegistry::bind_source_executor`
绑定原 UserConfig/Plugin 项；混合 UserConfig 经
`register_user_hooks_with_sources` 保留原追加顺序、同一清理/重载身份。
原 descriptor/prepared 注册也有 `with_source` 入口。
替换 host executor 不会迁移已绑定 hook。
目标缺 executor 不裸跑本机，也不以客户端路径检查或覆盖目标 cwd/环境。

应用可一次调用 `set_default_skill_source` 注入已有本机资源，原注册入口捕获
该来源，不跟随之后的 host executor 变更；项目发现仍显式传入目标来源。

`FileSystem::open_read` 返回标准 reader，不预先读取整个文件。证据摘要和大小校验
继续使用原有固定大小缓冲区；provider 保留实际 operation 至真实关闭/结算。
不支持流式读取时明确 Unsupported，不读本机同名文件。

`grep` 另有可选的内容搜索接缝：`tools::search::ContentSearchProvider` 可在远端
完成匹配、只回传已经排版的记录，避免把候选文件正文逐文件拉回本机。通过
`StandardToolPack::with_content_search_provider` 或
`ReactAgentBuilder::content_search_provider` 注入，默认 `None` 表示既有本机
遍历。提供者返回 `None` 表示不支持该请求，工具落回本机路径且输出与未注入时
一致；返回错误则按工具既有映射失败，不降级成“没有匹配”。远端结果只沿用原
`PageRequest` 分页与输出格式，不新增工具名或模型可见参数。

`list_worktrees` 经同一目标 Git executor 和文件 provider 检查原 marker。
原本机 worktree 创建/清理仍保留目录身份保护。当前非本机
`enter_worktree`/`exit_worktree` 在预留目录、合并或删除前明确不可用：
标准 SFTP 缺少原算法要求的 no-follow 持有目录身份和路径重开比较保证，
路径、mode、mtime 均不能代替。产品另有隔离路径不构成这组公共工具已验收。

决策与验收边界见 [ADR 0098](../adr/0098-project-file-system-adapter.md)。
此机制本身不提供 SSH 凭据、连接服务或已经合格的 EKO 远程项目工作流。

原生消息与最终候选不占工具注册项。`think`/`final_answer` 控制工具已退役；详见[原生消息合同](../zh/43-native-message-execution.md)。
