# ADR 0126 受审技能在原准备事务核对宿主来源

## 状态

本地工作树实现，验证结果由本轮日志单列。未提交、合并或发布。

## 决策

`SkillMutationAuthority::apply_with_sqlite_prepare_check` 保留原 Skill 串行 owner，核对注入的 SqliteMutationOperations 与原权威的 durable destination identity。在同库 prepare 事务内调用宿主只读校验，通过后才写原 Skill 操作行。

宿主检查使用同一事务读取原候选，核对用户看到的摘要及草稿。检查失败回滚且返回 Conflict，不留下可恢复意图。SQLite 写入或提交失败保留原错误，调用者不能据此推断零写或自动重试。已提交意图继续使用原恢复机制。检查闭包不能联网、询问用户或开启另一数据库事务。

旧 `apply` 与独立存储消费者行为保留。新接口按 sqlite feature 暴露，未新增表、列或第二份操作记录。文件投影继续由原 SkillFileMutation 的 before 内容及 curator 比较保护。

## 消费者与验证

Echo 受审技能草稿生成与激活在原 SQLite memory owner 读取候选并校验草稿。框架新增 prepare 校验失败零写测试，应用已有换代、手改和重复激活测试与统一回归继续适用。此接缝不代表外部编辑器参与 SQLite 事务，文件恢复仍需原 before/after 校验。
