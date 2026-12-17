# ADR 0121 机器人扫码和加密回调

日期 2026-12-17

## 决策

在 channels 特性中为 QQ 和钉钉增加接收回调的可选构造方法，在飞书现有回调入口增加官方加密格式。默认仍为现有长连接。保持已有配置构造和旧版飞书自定义 HMAC 签名接口兼容，不把它用作飞书 Encrypt Key。每个实例复用原消息处理器、发送队列、取消令牌及等待关闭的任务句柄。回调服务只发布本地监听状态。公网路由、凭据存储和启动策略由宿主管理。

- QQ 使用 [腾讯连接器](https://www.npmjs.com/package/@tencent-connect/qqbot-connector/v/1.2.0) 的绑定协议。临时密钥由本机生成，绑定结果用 AES-256-GCM 认证解密。宿主负责挑战过期和撤销。HTTP 接入参照 [腾讯插件](https://github.com/tencent-connect/openclaw-qqbot)，区分地址挑战与签名事件，事件只验证原始字节。
- 飞书加密入口按[飞书事件实现](https://github.com/larksuite/oapi-sdk-go/blob/v3_main/event/event.go)校验请求头及原始正文，解密事件，按挑战和事件分别核对 Token。拒绝向明文降级。
- 钉钉按[钉钉回调工具](https://github.com/open-dingtalk/DingTalk-Callback-Crypto)验证签名、加密填充、消息长度及应用身份，返回加密确认。仅沿用已有合法会话回复地址。
- 新监听器只在签名、时效和消息准入通过后登记已处理消息。去重记录局限于当前实例，达到上限时拒绝新增，重启不承诺跨实例去重。监听地址应默认使用本机回环地址，外部接入由已有 HTTPS 网关转发。

## 取舍

复用已锁定的 ring、aes、cbc 和 sha1 实现，避免引入独立 Node 服务。SHA-1 仅用于校验与生成钉钉指定的回调签名。真实平台权限、外部回调可达性和用户实际收件需要独立确认。
