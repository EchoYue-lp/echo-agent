//! 独立消费者只使用公开管理器、真实执行存储和可控制 EOF 的沙箱。
#![cfg(feature = "sqlite")]

use echo_core::error::{ReactError, Result as CoreResult, SandboxError};
use echo_core::execution::{ExecutionReceipt, ExecutionStatus, ExecutionStore, TerminalStatus};
use echo_core::sandbox::{
    ExecutionResult, IsolationLevel, SandboxCommand, SandboxExecutor, SandboxOutputChannel,
    SandboxStreamEvent,
};
use echo_core::tools::cell::{
    CommandCellCancelReceipt, CommandCellError, CommandCellOwner, CommandCellPhase,
    CommandCellRegistry, CommandCellRequest, CommandCellRuntime, CommandCellTerminalCause,
};
use echo_orchestration::tasks::{
    BackgroundCommandManager, BackgroundCommandManagerConfig, CommandCellWatchConfig,
    CommandCellWatcher,
};
use echo_state::sqlite::{
    DatabaseKind, SqliteDatabase, SqliteExecutionStore, ensure_execution_schema,
};
use futures::{Stream, future::BoxFuture};
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

type Contract = Result<(), Box<dyn std::error::Error>>;
type EventStream<'a> = Pin<Box<dyn Stream<Item = SandboxStreamEvent> + Send + 'a>>;
const BUDGET: Duration = Duration::from_secs(5);

struct Fixture {
    db: SqliteDatabase,
    store: Arc<SqliteExecutionStore>,
    manager: BackgroundCommandManager,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let db = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "cell-generation",
            Some("workspace"),
        )?;
        ensure_execution_schema(&db)?;
        Ok(Self {
            store: Arc::new(SqliteExecutionStore::new(db.clone())),
            db,
            manager: BackgroundCommandManager::new(BackgroundCommandManagerConfig {
                max_terminal_history: 0,
                ..Default::default()
            })?,
        })
    }

    fn receipt(&self, id: &str) -> Result<ExecutionReceipt, Box<dyn std::error::Error>> {
        self.store
            .receipt(id)?
            .ok_or_else(|| "missing durable execution".into())
    }

    fn sql(&self, statement: &str) -> CoreResult<()> {
        self.db.transaction_blocking(None, |tx| {
            tx.execute_batch(statement)
                .map_err(|error| ReactError::Other(error.to_string()))
        })
    }
}

#[derive(Default)]
struct StreamGate {
    eof_pending: Notify,
    close: Notify,
    started: AtomicUsize,
    missing_terminal: bool,
    late_data: bool,
    cancel_during_start: bool,
}

impl SandboxExecutor for StreamGate {
    fn name(&self) -> &str {
        "cell-eof-contract"
    }
    fn isolation_level(&self) -> IsolationLevel {
        IsolationLevel::None
    }
    fn is_available(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
    fn execute(&self, _command: SandboxCommand) -> BoxFuture<'_, CoreResult<ExecutionResult>> {
        Box::pin(async {
            Err(ReactError::Other(
                "unexpected non-streaming invocation".into(),
            ))
        })
    }
    fn execute_stream<'a>(
        &'a self,
        command: SandboxCommand,
    ) -> BoxFuture<'a, CoreResult<EventStream<'a>>> {
        self.started.fetch_add(1, Ordering::AcqRel);
        Box::pin(async move {
            if self.cancel_during_start {
                self.eof_pending.notify_one();
                let cancel = command
                    .cancel
                    .ok_or_else(|| ReactError::Other("missing cell token".into()))?;
                cancel.cancelled().await;
                return Err(
                    SandboxError::Cancelled("physical cancellation confirmed".into()).into(),
                );
            }
            let stream: EventStream<'a> = Box::pin(async_stream::stream! {
                let _command = command;
                yield SandboxStreamEvent::Output {
                    channel: SandboxOutputChannel::Stdout,
                    chunk: "文".repeat(20_000),
                };
                if !self.missing_terminal {
                    yield SandboxStreamEvent::Complete(ExecutionResult {
                        exit_code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        duration: Duration::ZERO,
                        sandbox_type: self.name().into(),
                        timed_out: false,
                        cancelled: false,
                        output_truncated: false,
                        stdout_bytes: 60_000,
                        stderr_bytes: 0,
                    });
                }
                if self.late_data {
                    yield SandboxStreamEvent::Output {
                        channel: SandboxOutputChannel::Stderr,
                        chunk: "late".into(),
                    };
                }
                self.eof_pending.notify_one();
                self.close.notified().await;
            });
            Ok(stream)
        })
    }
}

#[tokio::test]
async fn cancellation_diagnostic_is_preserved_without_fabricating_output_bytes() -> Contract {
    let fixture = Fixture::new()?;
    let gate = Arc::new(StreamGate {
        cancel_during_start: true,
        ..Default::default()
    });
    let manager = &fixture.manager;
    let reservation = manager
        .prepare_persisted(launch(&gate), None, fixture.store.clone())
        .await?;
    let id = reservation.receipt().cell_id.clone();
    let _observer = manager.observe(&id)?;
    let _receipt = manager.start_prepared(reservation).await?;
    timeout(BUDGET, gate.eof_pending.notified()).await?;
    assert!(manager.stop(&id));
    let terminal = manager.wait(&id, 0, 5_000).await?;
    assert!(terminal.is_drained());
    assert_eq!(
        terminal.snapshot.terminal_cause,
        Some(CommandCellTerminalCause::Cancelled)
    );
    assert!(
        terminal
            .snapshot
            .terminal_message
            .as_deref()
            .is_some_and(|message| { message.contains("physical cancellation confirmed") })
    );
    assert_eq!(terminal.snapshot.total_output_bytes, 0);
    assert_eq!(terminal.next_cursor, 0);
    assert!(terminal.new_output.is_empty());
    let receipt = fixture.receipt(&id)?;
    assert!(receipt.cancel_requested);
    assert_eq!(
        receipt.status,
        ExecutionStatus::Terminal(TerminalStatus::Cancelled)
    );
    manager.shutdown().await?;
    Ok(())
}

fn launch(gate: &Arc<StreamGate>) -> CommandCellRequest {
    CommandCellRequest {
        command: "sandbox stream fixture".into(),
        require_sandbox: true,
        executor: Some(gate.clone()),
        owner: CommandCellOwner {
            execution_id: Some("parent".into()),
            call_id: Some("invocation".into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn checked_cancellation_keeps_original_owner_and_readers_until_eof() -> Contract {
    let fixture = Fixture::new()?;
    let gate = Arc::new(StreamGate::default());
    let request = launch(&gate);
    let owner = request.owner.clone();
    let manager = &fixture.manager;
    let prepared = manager
        .prepare_persisted(request, Some("scope-A".into()), fixture.store.clone())
        .await?;
    let id = prepared.receipt().cell_id.clone();
    let mut observer = manager.observe(&id)?;
    assert_eq!(fixture.receipt(&id)?.status, ExecutionStatus::Admitted);
    assert_eq!(gate.started.load(Ordering::Acquire), 0);
    let _receipt = manager.start_prepared(prepared).await?;
    timeout(BUDGET, gate.eof_pending.notified()).await?;
    assert_eq!(fixture.receipt(&id)?.status, ExecutionStatus::Running);
    let runtime: &dyn CommandCellRuntime = manager;
    let mut wrong = owner.clone();
    wrong.call_id = Some("another".into());
    assert!(matches!(
        runtime.cancel(&id, &wrong).await,
        Err(CommandCellError::NotFound { .. })
    ));
    assert!(matches!(
        manager.cancel_in_scope(&id, "scope-B"),
        Err(CommandCellError::NotFound { .. })
    ));
    assert!(!fixture.receipt(&id)?.cancel_requested);
    assert_eq!(
        runtime.cancel(&id, &owner).await?,
        CommandCellCancelReceipt::Requested
    );
    assert_eq!(
        manager.cancel_in_scope(&id, "scope-A")?,
        CommandCellCancelReceipt::AlreadyRequested
    );
    timeout(BUDGET, async {
        while !fixture.receipt(&id)?.cancel_requested {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Contract::Ok(())
    })
    .await??;
    assert_eq!(fixture.receipt(&id)?.status, ExecutionStatus::Running);
    assert_eq!(
        runtime.wait(&id, 60_000, 1).await?.snapshot.phase,
        CommandCellPhase::Running
    );
    gate.close.notify_one();
    let terminal = timeout(
        BUDGET,
        CommandCellWatcher::drain_retained(
            manager,
            &mut observer,
            CommandCellWatchConfig::default(),
        ),
    )
    .await??;
    assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
    assert_eq!(terminal.next_cursor, 60_000);
    assert_eq!(terminal.output_excerpt, "文".repeat(1_000));
    assert!(terminal.output_elided);
    assert_eq!(
        runtime.cancel(&id, &owner).await?,
        CommandCellCancelReceipt::AlreadyTerminal
    );
    let original = fixture.receipt(&id)?;
    assert_eq!(
        original.status,
        ExecutionStatus::Terminal(TerminalStatus::Cancelled)
    );
    assert!(manager.wait(&id, 60_000, 0).await?.is_drained());
    drop(observer);
    assert!(manager.wait(&id, 0, 0).await.is_err());
    manager.shutdown().await?;
    assert_eq!(Some(original), fixture.store.receipt(&id)?);
    assert_eq!(gate.started.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
async fn missing_or_late_terminal_preserves_unknown_without_relaunch() -> Contract {
    for missing_terminal in [true, false] {
        let fixture = Fixture::new()?;
        let gate = Arc::new(StreamGate {
            missing_terminal,
            late_data: !missing_terminal,
            ..Default::default()
        });
        let prepared = fixture
            .manager
            .prepare_persisted(launch(&gate), None, fixture.store.clone())
            .await?;
        let id = prepared.receipt().cell_id.clone();
        let mut observer = fixture.manager.observe(&id)?;
        let _receipt = fixture.manager.start_prepared(prepared).await?;
        timeout(BUDGET, gate.eof_pending.notified()).await?;
        gate.close.notify_one();
        let terminal = timeout(
            BUDGET,
            CommandCellWatcher::drain_retained(
                &fixture.manager,
                &mut observer,
                CommandCellWatchConfig::default(),
            ),
        )
        .await??;
        assert!(terminal.snapshot.effect_unknown());
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::OutputDrainFailed)
        );
        let original = fixture.receipt(&id)?;
        assert_eq!(
            original.status,
            ExecutionStatus::Terminal(TerminalStatus::Unknown)
        );
        assert!(
            fixture
                .store
                .reconcile_after_restart("workspace")?
                .is_empty()
        );
        assert_eq!(fixture.receipt(&id)?, original);
        assert_eq!(gate.started.load(Ordering::Acquire), 1);
        fixture.manager.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn admission_failure_or_dropped_reservation_never_start_the_process() -> Contract {
    let fixture = Fixture::new()?;
    let gate = Arc::new(StreamGate::default());
    fixture.sql("CREATE TRIGGER refuse_cell BEFORE INSERT ON echo_exec_command_cell BEGIN SELECT RAISE(ABORT,'reject admission'); END;")?;
    assert!(
        fixture
            .manager
            .prepare_persisted(launch(&gate), None, fixture.store.clone())
            .await
            .is_err()
    );
    assert!(fixture.manager.list().await.is_empty());
    assert_eq!(
        fixture.db.read_blocking(None, |db| db
            .query_row("SELECT COUNT(*) FROM echo_exec_execution", [], |r| r
                .get::<_, i64>(0))
            .map_err(|error| ReactError::Other(error.to_string())))?,
        0
    );
    fixture.sql("DROP TRIGGER refuse_cell;")?;
    let reservation = fixture
        .manager
        .prepare_persisted(launch(&gate), None, fixture.store.clone())
        .await?;
    let id = reservation.receipt().cell_id.clone();
    let mut observer = fixture.manager.observe(&id)?;
    drop(reservation);
    let terminal = timeout(
        BUDGET,
        CommandCellWatcher::drain_retained(
            &fixture.manager,
            &mut observer,
            CommandCellWatchConfig::default(),
        ),
    )
    .await??;
    assert_eq!(terminal.snapshot.phase, CommandCellPhase::LaunchFailed);
    assert_eq!(
        fixture.receipt(&id)?.terminal_reason.as_deref(),
        Some("launch_failed")
    );
    assert_eq!(gate.started.load(Ordering::Acquire), 0);
    fixture.manager.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn terminal_commit_failure_prevents_false_success_and_reports_shutdown_debt() -> Contract {
    let fixture = Fixture::new()?;
    let gate = Arc::new(StreamGate::default());
    fixture.sql("CREATE TRIGGER refuse_finish BEFORE UPDATE OF terminal_cause ON echo_exec_command_cell BEGIN SELECT RAISE(ABORT,'reject settlement'); END;")?;
    let prepared = fixture
        .manager
        .prepare_persisted(launch(&gate), None, fixture.store.clone())
        .await?;
    let id = prepared.receipt().cell_id.clone();
    let mut observer = fixture.manager.observe(&id)?;
    let _receipt = fixture.manager.start_prepared(prepared).await?;
    timeout(BUDGET, gate.eof_pending.notified()).await?;
    gate.close.notify_one();
    let terminal = timeout(
        BUDGET,
        CommandCellWatcher::drain_retained(
            &fixture.manager,
            &mut observer,
            CommandCellWatchConfig::default(),
        ),
    )
    .await??;
    assert!(terminal.snapshot.effect_unknown());
    assert_eq!(fixture.receipt(&id)?.status, ExecutionStatus::Running);
    let failure = fixture
        .manager
        .shutdown()
        .await
        .err()
        .ok_or("missing shutdown fault")?;
    assert!(failure.to_string().contains("reject settlement"));
    assert_eq!(fixture.manager.shutdown().await, Err(failure));
    assert_eq!(gate.started.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn stop_during_inherited_pipe_drain_does_not_wait_for_the_command_deadline() -> Contract {
    let manager = BackgroundCommandManager::default();
    let receipt = manager
        .launch(CommandCellRequest {
            command: "(sleep 0.15; printf ready; sleep 12) &".into(),
            timeout_secs: Some(20),
            ..Default::default()
        })
        .await?;
    let id = &receipt.cell_id;
    let mut lease = manager.observe(id)?;
    let output = manager.wait(id, 0, 2_000).await?;
    assert_eq!(output.new_output, "ready");
    assert!(manager.stop(id));
    let terminal = timeout(
        BUDGET,
        CommandCellWatcher::drain_retained(&manager, &mut lease, CommandCellWatchConfig::default()),
    )
    .await??;
    assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
    manager.shutdown().await?;
    Ok(())
}
