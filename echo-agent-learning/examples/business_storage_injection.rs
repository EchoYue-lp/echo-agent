//! 不调用模型的业务存储注入示例。
//!
//! 运行方将 `TMPDIR` 指向已存在的隔离目录，再执行：
//! `cargo run -p echo-agent-learning --example business_storage_injection --features sqlite --locked`。
//! 本例只创建该目录下的 UUID 子目录；设置 `ECHO_STORAGE_EXAMPLE_KEEP=1`
//! 可保留成功运行的数据库，失败现场始终保留，不读取任何用户数据根。

use chrono::{DateTime, Utc};
use echo_agent::evolution::layer::WARM_NAMESPACE;
use echo_agent::evolution::{
    Curator, CuratorConfig, CuratorStateStore, CuratorStorageSnapshot, MemoryMutationCommitter,
    MemoryRuntimeIntegrationBuilder, SqliteCuratorStateStore, SqliteMemoryMutationCommitter,
};
use echo_agent::memory::{MemoryMeta, MemorySource, MemoryStatus, MemoryType, TypedMemoryValue};
use echo_agent::sqlite::SqliteDatabase;
use serde_json::Value;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

type ExampleResult<T> = Result<T, Box<dyn Error>>;

const WORKSPACE_ID: &str = "business-storage-example";
const GENERATION: &str = "business-storage-example-generation";
const MEMORY_KEY: &str = "storage-injection";
const MEMORY_CONTENT: &str = "同一业务 owner 保存中文与 emoji 🚀，重开后逐值读取。";

/// 调用方可以装饰业务 trait；这里的契约和实现均不需要数据库句柄或文件路径。
struct ObservedCuratorStore {
    inner: Arc<dyn CuratorStateStore>,
    reads: AtomicUsize,
}

impl ObservedCuratorStore {
    fn new(inner: Arc<dyn CuratorStateStore>) -> Self {
        Self {
            inner,
            reads: AtomicUsize::new(0),
        }
    }
}

impl CuratorStateStore for ObservedCuratorStore {
    fn read(&self) -> echo_agent::error::Result<CuratorStorageSnapshot> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read()
    }

    fn update(
        &self,
        update: &mut dyn FnMut(&mut CuratorStorageSnapshot) -> echo_agent::error::Result<bool>,
    ) -> echo_agent::error::Result<()> {
        self.inner.update(update)
    }
}

fn require(condition: bool, message: &str) -> ExampleResult<()> {
    if !condition {
        return Err(std::io::Error::other(message).into());
    }
    Ok(())
}

fn allocate_root() -> ExampleResult<PathBuf> {
    let temporary = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| std::io::Error::other("TMPDIR 必须是已存在的绝对隔离目录"))?;
    let root = temporary.canonicalize()?.join(format!(
        "business-storage-injection-{}",
        uuid::Uuid::new_v4()
    ));
    // 不覆盖已存在的目录，也不允许清理调用方指定的整个 TMPDIR。
    std::fs::create_dir(&root)?;
    Ok(root)
}

fn check_no_jsonl(root: &Path) -> ExampleResult<()> {
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        require(
            !metadata.file_type().is_symlink(),
            "示例目录出现了意外符号链接",
        )?;
        if metadata.is_dir() {
            check_no_jsonl(&path)?;
        } else {
            require(
                path.extension()
                    .is_none_or(|extension| extension != "jsonl"),
                "显式注入后仍创建了 JSONL 文件",
            )?;
            require(
                path.file_name()
                    .is_none_or(|name| name != "curator-state.json"),
                "显式 Curator 注入后仍创建了文件状态",
            )?;
        }
    }
    Ok(())
}

fn open(root: &Path) -> ExampleResult<SqliteDatabase> {
    Ok(SqliteDatabase::open_workspace_core(
        root.join("state.sqlite"),
        GENERATION,
        WORKSPACE_ID,
    )?)
}

async fn write_current_state(root: &Path) -> ExampleResult<(String, Value, DateTime<Utc>)> {
    let database = open(root)?;
    let committer: Arc<dyn MemoryMutationCommitter> = Arc::new(SqliteMemoryMutationCommitter::new(
        database.clone(),
        WORKSPACE_ID,
    )?);
    let selected_store = committer.memory_store();
    let operations = committer.operations();
    let manager = MemoryRuntimeIntegrationBuilder::new(root.to_path_buf(), selected_store.clone())
        .change_log(committer.change_log())
        .mutation_operations(operations.clone())
        .warm_mutation_committer(committer)
        .build_layer_manager_reconciled()
        .await?;
    manager
        .write_memory(
            MEMORY_KEY,
            MEMORY_CONTENT,
            MemoryMeta::new(
                MemoryType::ProjectFact,
                MemorySource::AutoExtracted,
                "存储注入",
            ),
        )
        .await?;
    let stored = selected_store
        .get(WARM_NAMESPACE, MEMORY_KEY)
        .await?
        .ok_or_else(|| std::io::Error::other("写入后未能从原 Store 读取记忆"))?;
    let typed = TypedMemoryValue::from_value(&stored.value)?;
    require(typed.content == MEMORY_CONTENT, "记忆正文发生变化")?;
    require(
        typed.meta.status == MemoryStatus::Draft,
        "写入不应绕过 Draft 接纳流程",
    )?;
    require(
        operations.incomplete("memory_operation")?.is_empty(),
        "记忆操作尚未结算",
    )?;

    let observed = Arc::new(ObservedCuratorStore::new(Arc::new(
        SqliteCuratorStateStore::new(database.clone(), WORKSPACE_ID)?,
    )));
    let curator_store: Arc<dyn CuratorStateStore> = observed.clone();
    let recorded_at = Utc::now();
    curator_store.update(&mut |snapshot| {
        snapshot.state.last_run_at = Some(recorded_at);
        Ok(true)
    })?;
    let curator = Curator::with_store(CuratorConfig::default(), curator_store);
    require(
        curator.load_state()?.last_run_at == Some(recorded_at)
            && observed.reads.load(Ordering::Relaxed) == 1,
        "Curator 未通过注入的业务 trait 读取当前状态",
    )?;
    check_no_jsonl(root)?;
    Ok((database.database_id().to_owned(), stored.value, recorded_at))
}

async fn reopen_current_state(
    root: &Path,
    database_id: &str,
    expected_value: &Value,
    recorded_at: DateTime<Utc>,
) -> ExampleResult<()> {
    let database_path = root.join("state.sqlite");
    // 独占 lease 成功证明前一装配已释放同一物理库的所有受控 owner。
    let closed_owner = echo_agent::utils::fs::try_exclusive_file_lease(&database_path)?;
    drop(closed_owner);
    let database = open(root)?;
    require(
        database.database_id() == database_id,
        "重开后数据库身份发生变化",
    )?;
    let committer: Arc<dyn MemoryMutationCommitter> = Arc::new(SqliteMemoryMutationCommitter::new(
        database.clone(),
        WORKSPACE_ID,
    )?);
    let selected_store = committer.memory_store();
    let manager = MemoryRuntimeIntegrationBuilder::new(root.to_path_buf(), selected_store.clone())
        .warm_mutation_committer(committer)
        .build_layer_manager_reconciled()
        .await?;
    let stored = selected_store
        .get(WARM_NAMESPACE, MEMORY_KEY)
        .await?
        .ok_or_else(|| std::io::Error::other("重开后当前记忆行缺失"))?;
    require(&stored.value == expected_value, "重开后当前值未能逐值保持")?;
    let located = manager
        .locate(MEMORY_KEY)
        .await?
        .ok_or_else(|| std::io::Error::other("重开后的领域读取未找到记忆"))?;
    require(located.1.content == MEMORY_CONTENT, "领域读取正文发生变化")?;
    let curator_store: Arc<dyn CuratorStateStore> =
        Arc::new(SqliteCuratorStateStore::new(database, WORKSPACE_ID)?);
    let curator = Curator::with_store(CuratorConfig::default(), curator_store);
    require(
        curator.load_state()?.last_run_at == Some(recorded_at),
        "Curator 当前行未恢复",
    )?;
    check_no_jsonl(root)
}

#[tokio::main]
async fn main() -> ExampleResult<()> {
    let root = allocate_root()?;
    let result = async {
        let (database_id, value, recorded_at) = write_current_state(&root).await?;
        reopen_current_state(&root, &database_id, &value, recorded_at).await
    }
    .await;
    if let Err(error) = result {
        eprintln!("示例未通过，现场保留于 {}", root.display());
        return Err(error);
    }
    if std::env::var_os("ECHO_STORAGE_EXAMPLE_KEEP").is_some_and(|value| value == "1") {
        println!(
            "业务 trait 注入、同库写入与关闭重开读取通过；现场保留于 {}",
            root.display()
        );
    } else {
        std::fs::remove_dir_all(&root)?;
        println!("业务 trait 注入、同库写入与关闭重开读取通过；无模型调用、无 JSONL。");
    }
    Ok(())
}
