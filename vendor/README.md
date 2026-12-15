# 第三方源码与审计归属

当前仅保留 [docx-rs 0.4.22](https://crates.io/crates/docx-rs/0.4.22)（MIT）。上游提交为 `f04cf8b47a925b2b6fff850dcb75069aae89dab4`，发布归档 SHA-256 为 `7fdf00e8af6d0b3e92d4bbf9b76f773d8b84ea80f310324ad16cbdc2e653e02c`，详见 [registry-origins.toml](registry-origins.toml)。生产 Rust 源码不变。上游依赖 ZIP 8.6，当前清单使用 ZIP 9.9.0。许可证来自同一上游提交。保留到官方版本可以使用修复后的 ZIP 且 Word 往返验证通过。

Excel 和 Polars 已直接使用 registry 版本，见 [ADR 0118](../docs/adr/0118-registry-media.md)。原补丁的适用范围和历史在 [ADR 0089](../docs/adr/0089-non-yanked-media-dependencies.md) 和 [ADR 0100](../docs/adr/0100-zstd-safe-chain-vendoring.md) 中保留。

## 审计

实际构建锁和原始来源视图均需扫描。运行 `python3 scripts/generate-vendored-media-audit-lock.py --output <新文件>`，独立消费者另传 `--lockfile <实际锁>`。只为 docx-rs 投影原 registry 来源与校验和，保留实际版本和依赖边，不将输出用作构建锁。

## 更新与退出

更新时保存原 archive/许可/精确差异和来源，针对真实消费图重验。上游兼容版本能提供安全、非 yanked 的闭包后可移除对应覆盖，但须重新验证原工具、依赖门禁、独立消费者和适用 workspace/feature/example。

Cargo registry 包装会剥离本地 path，不能据此宣称 registry 发布已具备资格。本轮不包含 crate/npm/PyPI/Maven 发布、官网部署或任何新的审计例外。完整门禁、实际消费者、精确 main/CI 和远端冷恢复分别验收，不由文档或 pin 改动自动继承。
