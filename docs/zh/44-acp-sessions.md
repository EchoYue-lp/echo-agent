# 标准 ACP v1 受管会话

需要从编辑器或独立进程访问一个可以恢复的 Echo Agent 时，启用 `echo_agent/acp`，构造 `AcpManagedHost`，用 `AcpAgentAdapter::managed` 建立连接。只需要一次性会话的调用方继续用 `AcpAgentAdapter::new` 或 `with_config`。旧入口的能力声明保持不变。

## 运行示例

在框架根目录执行下面的命令。示例使用官方客户端、临时会话和脚本化模型，不需要账号。

```sh
cargo run --locked -p echo-agent-learning --example demo73_acp_sessions --features acp,testing
```

`AcpHostFactory::create` 收到原会话上下文、已校验的模式与模型、当前客户端连接。它返回一份新的 `ReactAgent`。宿主应明确限定模型、授权目录、MCP 服务和可用工具，不得依赖当前桌面窗口。使用 `human-loop` 时可用 `AcpPermissionProvider::for_session` 绑定一次性批准和会话表单。若宿主要求认证，还要实现认证方法描述、认证验证和注销。

## 客户端能力

| 操作 | 语义 |
| --- | --- |
| `initialize`、`auth/status`、`authenticate`、`logout` | 按连接协商 v1。已由宿主完成认证时不提供交互认证方法。初始化成功不能证明模型可用 |
| `session/options`、`session/new` | 预览不创建会话。初始选择、模型和模式按允许清单验证，系统指令只允许追加非空文本 |
| `session/prompt`、`session/update`、`session/cancel`、`$/cancel_request` | 按原轮次运行、记录工具与回复、协作取消。原执行者结算后才能复用会话 |
| `session/set_mode`、`session/set_config_option` | 可在空闲会话切换模式和同一来源的允许模型。只读宿主不提供提权选项 |
| `session/list`、`session/set_title` | 按授权根与工作目录过滤，支持游标分页。标题去除首尾空白后限 160 个字符 |
| `session/load`、`session/resume` | 都恢复原模型窗口并保留轮次序号。前者回放历史消息与工具记录，后者静默恢复 |
| `session/close`、`session/delete` | 关闭释放执行资源并保留历史。删除只接受已关闭且有访问权的会话 |
| `session/request_permission`、`elicitation/create` | 反向确认只提供单次允许或拒绝，表单仅在客户端声明支持时发送 |

链接保留原始结构。图片、音频、嵌入资源、MCP HTTP/SSE 和附加目录按配置与实现协商。宿主必须拒绝无法落实的输入。未协商的功能不会静默转换为普通文本。稳定契约以 [ACP 会话](https://agentclientprotocol.com/protocol/v1/session-setup)和[配置选项](https://agentclientprotocol.com/protocol/v1/session-config-options)为准。

## 数据与关闭

- `state_root` 必须是独立私有目录。模型窗口可能含工具原文、提供商签名和私有上下文。使用受信存储，禁止提供 Web 静态访问。为不同用户、模型来源和项目策略划分独立 namespace。
- 每个活跃会话独占其文件锁。单快照上限 64 MiB，以同目录临时文件同步并替换。模型窗口使用 `AgentCheckpoint` 校验工具配对。对话回放使用单独保存的公开更新，不从显示文本重建模型上下文。
- 开始时先记录待结算轮次。写入未知或进程崩溃时拒绝自动续跑。同一轮次只由原驱动提交检查点。恢复旧执行的最后一个编号后才允许新输入。
- 在移动适配器之前保留 `close_owner()`。传输结束后检查连接与收尾的独立结果。连接丢失会触发关闭，远程产品应将浏览器订阅与 ACP 连接分开。

架构依据见 [ADR 0128](../adr/0128-managed-acp-sessions.md)。
