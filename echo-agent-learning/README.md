# echo-agent-learning

`echo-agent-learning` is the non-published learning and example package for
the `echo-agent` framework. It combines the Rust lessons, numbered `demo_*.rs`
walkthroughs, comprehensive examples, and deterministic public-facade
contracts in one place. It is not part of the production runtime.

The package depends on `echo_agent` through its public facade. It is therefore
useful both for new contributors learning the framework and for checking that
the documented public API remains usable by an external consumer.

## 标准 ACP 会话示例

从框架根目录运行 `cargo run --locked -p echo-agent-learning --example demo73_acp_sessions --features acp,testing`。示例从公开接口创建受管会话、完成一轮模拟对话、关闭、恢复并删除示例数据。全程使用新建的临时目录。参见 [demo73](examples/demo73_acp_sessions.rs)。

## 本地执行回执示例

在框架根目录运行 `cargo run -p echo-agent-learning --example execution_receipts --features sqlite --locked`。示例使用内存数据库和本地合成字节，演示取消请求、输出排空、按原游标读取与重复结算，不连接模型或用户数据库。源码见 [execution_receipts.rs](examples/execution_receipts.rs)。

## Start Here

From the `echo-agent` repository root:

```bash
cargo test -p echo-agent-learning
cargo run -p echo-agent-learning --example chapter_01_basics
cargo run -p echo-agent-learning --example demo00_quickstart --locked
cargo run -p echo-agent-learning --example demo01_tools --locked
```

The chapter examples are offline and need no model or network. Numbered demos
are progressively ordered but may require a feature, local service, credential,
or provider. Each demo documents its own prerequisites at the top of the file.

## Learning Route

Read [`docs/zh/README.md`](docs/zh/README.md) for the complete fifteen-chapter
Rust course. The course covers Cargo/workspaces, ownership, error handling,
traits and macros, async execution, serialization, testing, and how to read a
real `echo-agent` tool path.

Then run the numbered demos in increasing order. The early demos introduce
tools, tasks, streaming, memory, workflows, and structured output. Later demos
combine those capabilities with MCP, channels, sandboxes, Git worktrees,
research, data processing, and plugin systems.

## Examples

All existing numbered demos remain learning-oriented source files under
[`examples/`](examples/). New comprehensive walkthroughs should be added there
with a descriptive `comprehensive_*.rs` name and a clear prerequisite section.

The example disposition and maintenance rules are documented in
[`examples/README.md`](examples/README.md). Deterministic contracts that do not
have a `main` function live under
[`tests/example_contracts/`](tests/example_contracts/) and run through the
shared [`tests/example_contracts.rs`](tests/example_contracts.rs) harness.

## Validation

```bash
cargo check -p echo-agent-learning --all-targets --all-features --locked
cargo test -p echo-agent-learning --all-features --locked -- --test-threads=1
cargo clippy -p echo-agent-learning --all-targets --all-features --locked -- -D warnings
cargo fmt --all -- --check
```

The learning package follows the repository rules: no unchecked panic paths,
no UTF-8 byte slicing, no unbounded external output, and no framework-internal
or EKO application imports. Framework API tests remain in the parent package;
this crate tests the consumer boundary.

## Layout

```text
echo-agent-learning/
├── src/                         Rust lesson implementations
├── docs/zh/                     Rust and framework learning guides
├── examples/                    chapter examples and demo_*.rs walkthroughs
├── tests/example_contracts/     deterministic public-facade contracts
├── tests/learning_contract.rs   lesson-level contracts
└── src/bin/facade_consumer.rs   external consumer facade probe
```


## 已批准的专属示例退役

当前源码不再提供A2A/LSP feature，`demo23_a2a`独立示例与`demo55_lsp_tools`合同模块
随具名能力退出；其它示例和原`example_contracts`执行入口保留，不把专属测试删除算作
保留行为通过。ACP的demo72、IM的demo38、scheduler的demo70及Plugin/MCP继续适用。
恢复旧源码使用固定`pre-retirement-2026-10-24` tag，只读对照后另行评估移植，不恢复
已退役feature或覆写用户数据。根公开feature清单为25项（含full、不含default），README
全集合对照仍由`documentation_contract`测试执行；删后编译与依赖门禁待准确后继源验证。
