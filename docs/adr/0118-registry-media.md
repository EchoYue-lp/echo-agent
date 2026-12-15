# ADR 0118 回归上游的 Excel 与 Polars 依赖

2026-12-15

## 背景与决策

旧补丁固定了 ZIP 和 Zstd 的依赖版本。上游更新后，框架移除四份源码副本和 Polars 的路径覆盖。直接使用 calamine 0.40.0、rust_xlsxwriter 0.104.0、polars-arrow 和 polars-parquet 0.55.2。Zstd 0.13.6 可解析到 zstd-safe 7.4.2 和 zstd-sys 2.2.0，消费此框架的独立工作区也应移除旧 Polars 补丁。

docx-rs 0.4.22 仍依赖 ZIP 8。保留其清单补丁并采用 ZIP 9.9.0，以避开 RUSTSEC-2026-0548。实际锁与来源投影视图仍须分别审计。

## 影响和验证

calamine 0.38.0 受 RUSTSEC-2026-0628 影响。0.39 和 0.40 对截断的旧 XLS 均返回错误。采用 0.40 的严格拒绝行为，原始短目录和循环 DIFAT 样本分别检查 UnexpectedEof 与 InvalidData。完整工作簿单独验证 Sheet1 和单元格可读。Excel、Word 和 Parquet 继续使用原工具验证 Unicode、数值、压缩格式及异常文件处理。

SQLx 升至 0.9.1，原数据库工具在检查语句后分别绑定各参数。升级后的 MySQL 依赖图不再包含原 RSA 0.9.10。现有权限和事务边界保持不变。
