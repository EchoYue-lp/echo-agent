# 0117 按协议组织 Provider 适配器

2026-12-15

## 决策

在 `echo-integration/src/providers` 下按 Chat Completions、Responses 和 Anthropic Messages
划分三个协议目录。每个目录用 `mod.rs` 组装客户端，`request.rs` 构造请求，
`response.rs` 解析完整响应，`stream.rs` 处理流事件。Responses 的历史回放和未完成响应
分别放在 `replay.rs`、`partial.rs`。Anthropic 的内容块类型和缓存计划由本协议管理。
共享层负责传输、配置、能力检查和消息来源。测试使用 `#[cfg(test)]` 加载，放在相应的
`tests/` 目录中。共享传输的测试覆盖三个客户端。

原来按厂商名称分支处理阶段、推理摘要、签名和文件格式，导致同一协议产生多套请求。
现在由配置选择协议，模型目录与调用者提供的能力决定可用控制项。协议层读取
`ModelProfile`、`ThinkingProtocol` 和解析后的控制项。自动选工具、强制选工具、
函数参数严格模式、最终 JSON Schema 分别判断。已明确禁用的功能在发起请求前报错。
不根据输出内容推断服务商，也不为某个供应商改写工具结果和签名要求。

## 数据边界

完成的模型响应在 `ProviderResponseMetadata.replay` 记录端点指纹和回放所需的字段。
私有推理仅在协议、配置的提供商身份和端点指纹一致，且原生请求 ID 有效时回传。
缺失来源或切换服务时只转发可移植的正文和工具交互。构造请求不会修改原会话。
来源冲突仍然拒绝，失败观察不授予回放资格。端点指纹覆盖完整配置地址，地址中的查询
参数变化也会阻止私有推理回放。它不包含请求头或 API 密钥字段，也不用于授权。

Chat 拒答通过原正文通道呈现，历史保留拒答类型。Responses 使用原条目 ID 和内容段索引
保存状态与引用，缺失必要 ID 时拒绝生成虚假坐标。空的进行中消息可以在完成时确认阶段，
已经确认的阶段仍不可更改。Anthropic 对签名和脱敏推理保持原生格式。

## 接口与验收

直接使用 `providers::chat::OpenAiClient`、`providers::responses::ResponsesClient`
和 `providers::anthropic::AnthropicClient`，根模块保留三个客户端的公开导出。
缓存计划位于 `anthropic::AnthropicCachePlan`。Chat 思考字段由
`thinking::translate_chat_thinking` 生成，Responses 直接编码自身的 effort。
移除旧路径与重复的宽松转换入口。新增回放字段需要同步更新直接构造元数据的调用方。
本次未调整 SDK Host 的框架版本。

协议测试以请求体、真实本地 HTTP/SSE、工具调用与会话恢复为依据。原先要求跨服务转发
私有推理的测试改为检查隔离，同源用例单独验证完整回放。用于旧转换器的测试改为验证
实际请求路径，包括明确拒绝无效等级和保留关闭思考的语义。没有将供应商专用行为设为
原生协议验收条件。外部端点支持范围和实际应用体验仍需各自验证。
