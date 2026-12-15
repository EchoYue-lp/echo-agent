# 数据库工具

**Feature**：`database`；支持 SQLite、MySQL、PostgreSQL。`sql_query`、`list_tables`、
`describe_table` 保持只读；`sql_execute` 执行参数化建表、造数及修改，`database_sandbox`
创建和清理任务自有 SQLite 测试库。它们注册在同一个 StandardToolPack，readonly 投影排除后两个工具。

## 驱动和连接

SQLite 使用 `rusqlite`，与框架其它 SQLite 存储共用原生绑定版本；MySQL/PostgreSQL
使用 SQLx 具体驱动。SQLx 关闭默认 features，不启用 `sqlite` 或 `any`，避免其
SQLite 原生绑定约束阻塞修复版本。数据库工具与框架内部状态库各自持有连接和生命周期。

连接参数名统一为 `connection_url`，支持：

```text
sqlite:///absolute/path/database.db
mysql://user:password@host:port/database
postgresql://user:password@host:port/database
```

SQLite 查询只打开已有文件；即使 URL 带 `mode=rwc`，也不因只读查询创建一个缺失的
用户数据库。支持 `mode=ro/rw/rwc/memory`、`cache=private/shared`、`immutable=true/false/1/0`
和 `vfs`，连接参数按 URL 表单编码解析；未知选项和无效值返回错误。
`sqlite://?mode=memory` 与 `:memory:` 的未命名库仅在一次调用内存在，不能跨调用保留数据。

原 `ToolPermission::Network` 和只读能力声明保持。这里的只读约束用于兑现工具查询合同，
不代表用户交办的数据库修改任务只能只读，也不增加 `require_full_auto` 门控。

## sql_query

| 参数 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `connection_url` | string | 是 | 数据库连接 URL |
| `query` | string | 是 | SELECT/SHOW/DESCRIBE/DESC/EXPLAIN/WITH 查询 |
| `parameters` | array | 否 | 按序绑定的显式类型参数，最多 256 项 |
| `limit` | integer | 否 | 每页行数，默认 50，最多 100 |
| `cursor` | string | 否 | 原页的不透明续页位置，只能用于相同连接、查询、参数值及页大小 |

结果中的行按 columns 顺序排列，SQL NULL 保持 JSON null。例如：

```json
{
  "columns": ["id", "name"],
  "rows": [[1, "Alice"], [2, "Bob"]],
  "page": {
    "next_cursor": null,
    "truncated": false,
    "total_known": false,
    "total": null,
    "returned": 2
  }
}
```

结构化 JSON 位于 `ToolResult.data`。存在后续页时，模型可见 output 在 JSON 后追加已有
`[page]` 提示，因此调用方不能把整段 output 当作唯一 JSON 文档解析。原分页 metadata、
大结果产物和完整内容引用继续保留。用于判定 has_more 的预读行不进行可见单元格解码。

SQLite 按单元格实际类型解码；SQLx 具体后端按其类型及 NULL 状态解码。整数、有限浮点、
UTF-8 文字保持原值，二进制使用
`{"type":"binary","encoding":"base64","data":"..."}`。不支持的显式类型、缺失单元格、
非法文字或非有限浮点返回明确错误，不默认补 NULL 或转字符串。

## list_tables 与 describe_table

`list_tables` 接受 `connection_url`，返回原 `columns`、数组形式的 `rows` 和
`total_rows`；不改变后端表发现范围。`describe_table` 另需 `table_name`，沿用原表名
校验和各后端的结构查询。

SQLite 对 `records(id INTEGER PRIMARY KEY, label TEXT NOT NULL,
quantity INTEGER DEFAULT 7, note TEXT)` 的结构返回为：

```json
{
  "columns": ["cid", "name", "type", "notnull", "dflt_value", "pk"],
  "rows": [
    [0, "id", "INTEGER", 0, null, 1],
    [1, "label", "TEXT", 1, null, 0],
    [2, "quantity", "INTEGER", 0, "7", 0],
    [3, "note", "TEXT", 0, null, 0]
  ],
  "total_rows": 4
}
```

MySQL/PostgreSQL 继续返回原 information_schema 查询列名和对应结构值。

## 只读与失败结算

sql_query 在检查语句族时区分字符串、引号标识符与注释，避免把文字中的修改关键字误当操作；
外部副作用函数仍受限制。SQLite 使用只读文件打开、连接 query_only
和原生 statement readonly 判断。MySQL/PostgreSQL 直接建立 READ ONLY 事务，使用
SQLx Transaction guard，在查询错误或调用方撤回时保留原生回滚路径。

MySQL 的 DDL 可能隐式提交，不能仅依赖 READ ONLY 事务阻止它。远端查询适配复用原
查询语句族判断，在连接执行前拒绝 DDL；只读事务继续约束允许的查询执行。
本工具不承诺任意用户 SQL 的外部效果都能回滚，也不在连接失败时重放操作。

SQLite 同步 I/O 进入框架已有 blocking owner，已准入操作由 owner 持有连接至实际结束。
Query/结构工具不取得 Echo 内部状态库的句柄，不把工具查询结果当作 Agent/TaskRun 终态。

## 参数化执行与事务

`sql_execute` 接受 `connection_url`、1–32 项 `statements` 和可选 `transaction`。
每项是 `{"sql":"...","parameters":[...]}`，使用后端原生占位符，SQLite/MySQL 为 `?`，
PostgreSQL 为 `$1` 等。语句由驱动原生 prepare 判断边界，不按分号切割，不拼接参数。

参数对象使用 `type` 和 `value`：`null` 省略 value；`bool`、`integer`（有符号64位）、
`real`（有限浮点）、`text`、`binary`（标准 base64）保持显式类型。未知类型、超界整数和
无效二进制报错。PostgreSQL 的 NULL 使用未知 OID 由原生语句推断，不假定为 text。

```json
{
  "connection_url": "sqlite:///task/test.sqlite",
  "statements": [
    {"sql": "CREATE TABLE echo_agent_example(id INTEGER PRIMARY KEY, label TEXT)"},
    {"sql": "INSERT INTO echo_agent_example VALUES(?, ?)", "parameters": [
      {"type": "integer", "value": 1}, {"type": "text", "value": "中文🙂"}
    ]}
  ]
}
```

`transaction` 是布尔值，默认 true，在同一连接使用驱动原生事务；false 不把整批包进事务。
MySQL 的 DDL、非事务引擎等遵循数据库自身的隐式提交规则，工具不承诺任意 SQL 都能整体回滚，
也不要求额外的引擎、触发器或账号元数据权限。受管理事务中拒绝 BEGIN/COMMIT/ROLLBACK/ABORT
等显式事务控制，避免调用和 SQL 同时管理事务；需要手写事务命令时明确使用 false 并在同一批内完成。

结果中的 statements 保存逐项执行结果，可得的 DML 行数放入 rows_affected，DDL 等使用 null。
这些是语句结果，不是额外的提交证明。每项最多保留100行、256KiB 已编码行数据，超限明确
truncated；原生执行继续完成。产物保存本次有界回执，执行工具不提供会重放写入的分页游标。

失败返回原生错误和已有语句结果，说明此前操作可能已生效；按需要查询目标后修正任务。
连接中断、取消或提交回应丢失沿原工具失败事实标记可能副作用，不自动重发写入。
不建立五态提交状态机、用户库 operation-log 表、恰好一次或专用取消清算协议。
连接/事务资源复用驱动与现有运行时生命周期；凭据从诊断中移除，完整 URL 不进入游标。

## 任务自有测试库

`database_sandbox({"action":"create"})` 需要宿主 ToolContext 的 conversation 和
output_artifacts 归属，独占创建文件型 SQLite，返回 sandbox_id 和 connection_url。
同一逻辑任务可跨调用复用；测试库不含应用内部状态表，不取得内部状态库句柄。

`database_sandbox({"action":"cleanup","sandbox_id":"..."})` 只接受仍由本任务拥有的
资源，等待活动读写及取消后仍在运行的物理操作结算；只删除身份已核实的数据库及侧文件。
用户库、任意路径、跨任务资源、替换过的文件、未知侧文件或目录内容均不能被当作自有资源删除。
活动资源持有原 artifact scope 租约，普通 TTL/作用域清理不能删掉活动库。
任务结束前由 Agent 检查失败样本并显式清理；本实现不增加持久化测试库注册表或后台调度器。

自建业务表沿项目约定使用 `echo_agent_` 前缀；工具仍原样执行明确提供的外部 SQL，不改写用户库表名。
公开 `database_development` learning 示例演示建库、参数化写入、读取和清理，无需模型或数据库服务。

## 验证边界

SQLite 的 PRAGMA、动态类型、分页、缺失文件和只读回归可在临时文件中执行。
MySQL/PostgreSQL 的专项测试使用明确提供的隔离目标：

```text
ECHO_DATABASE_TEST_MYSQL_URL
ECHO_DATABASE_TEST_POSTGRES_URL
```

live-driver 用例在普通单元测试中显式 ignored；必须选择对应 exact 用例并带
`--ignored` 实际执行，才能声明该后端的验证通过。SQLite 通过、框架编译、mock 或
缺少目标的测试列表不能替代真实驱动结果。不要把用户数据库当作模拟数据夹具。
