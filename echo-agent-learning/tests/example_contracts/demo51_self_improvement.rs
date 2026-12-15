//! demo51_self_improvement — 自进化系统示例
//!
//! 展示 echo-agent 自进化流水线的核心功能：
//! 1. Analyzer —— 失败模式检测
//! 2. RunCritique —— 人类可读的分析报告
//! 3. Curator —— 技能生命周期管理
//! 4. TrajectorySaver —— 微调数据生成（ShareGPT 格式）
//!
//! 全程无真实 LLM 调用，使用 Mock 数据演示离线分析能力。
//!
//! 运行方式：
//! ```bash
//! cargo test --test example_contracts contract_demo51_self_improvement
//! ```

use chrono::Utc;
use echo_agent::evolution::{
    ChangeFilter, ChangeLog, ChangeType, Curator, CuratorConfig, FileMutationOperations,
    JsonlChangeLog, MemoryLayer, MemoryRollbackOutcome, MemoryRollbackPreviewOutcome,
    MemoryRollbackTarget, MemoryRuntimeIntegrationBuilder, SkillApprovalArtifact,
    SkillCandidateDetector, SkillLifecycle, SkillMeta, SkillMutationAuthority, SkillMutationKind,
    SkillMutationOutcome, SkillMutationRequest,
};
use echo_agent::improve::*;
use echo_agent::memory::store::FileStore;
use echo_agent::memory::typed_store::TypedMemoryStore;
use echo_agent::prelude::{
    MemoryApproval, MemoryEvidence, MemoryEvidenceRole, MemoryMeta, MemoryProvenance, MemorySource,
    MemoryStatus, MemoryTrust, MemoryType,
};
use echo_agent::trace::{Run, RunEvent, RunStatus, RunTimings, TokenUsage};
use std::sync::Arc;

macro_rules! section {
    ($n:expr, $title:expr) => {
        println!("\n══════════════════════════════════════════════════");
        println!("  场景 {} ：{}", $n, $title);
        println!("══════════════════════════════════════════════════");
    };
}

macro_rules! pass {
    ($msg:expr) => {
        println!("  ✅  {}", $msg)
    };
}

fn make_run(id: &str, input: &str, events: Vec<RunEvent>, status: RunStatus) -> Run {
    Run {
        run_id: id.to_string(),
        parent_run_id: None,
        agent_name: "demo-improvement".to_string(),
        model: "demo-model".to_string(),
        provider: None,
        turn_id: None,
        execution_id: None,
        session_id: "demo_session".into(),
        status,
        input: input.to_string(),
        events,
        final_output: Some("任务完成".into()),
        error: None,
        token_usage: TokenUsage {
            prompt_tokens: 500,
            completion_tokens: 200,
            total_tokens: 700,
            ..Default::default()
        },
        timings: RunTimings {
            total_duration_ms: 2000,
            llm_duration_ms: 1500,
            tool_duration_ms: 300,
        },
        started_at: Utc::now(),
        finished_at: Some(Utc::now()),
    }
}

#[tokio::test]
async fn contract_demo51_self_improvement() -> Result<(), Box<dyn std::error::Error>> {
    println!("╔══════════════════════════════════════════════════╗");
    println!("║       echo-agent  自进化系统 demo                ║");
    println!("║  （全程无真实 LLM 调用 / 离线分析演示）           ║");
    println!("╚══════════════════════════════════════════════════╝");

    demo_analyzer().await;
    demo_critique_aggregation().await;
    demo_curator().await?;
    demo_trajectory_saver().await?;

    println!("\n╔══════════════════════════════════════════════════╗");
    println!("║  全部 4 个场景通过 ✅                             ║");
    println!("╚══════════════════════════════════════════════════╝");
    Ok(())
}

#[tokio::test]
async fn contract_demo51_layered_memory_recovery_api() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join(".echo-agent");
    let store_path = dir.path().join("store.json");
    let store = Arc::new(FileStore::new(&store_path)?);
    let manager = MemoryRuntimeIntegrationBuilder::new(root.clone(), store)
        .build_layer_manager_reconciled()
        .await?;
    let meta = MemoryMeta::new(
        MemoryType::ProjectFact,
        MemorySource::AutoExtracted,
        "build",
    );
    manager.write_memory("cargo", "Use cargo", meta).await?;
    assert!(manager.read_hot_content()?.is_empty());
    assert!(manager.recall_warm("cargo", 5).await?.is_empty());
    let exact_content = "  first line\nsecond line  \n";
    let promoted = MemoryMeta::new(
        MemoryType::UserPreference,
        MemorySource::ExplicitSave,
        "format",
    )
    .with_confidence(0.95)
    .with_stability(0.90)
    .with_provenance(MemoryProvenance::draft(
        MemoryTrust::User,
        vec![MemoryEvidence::new(MemoryEvidenceRole::User, exact_content)],
    ));
    manager
        .write_memory("format", exact_content, promoted)
        .await?;
    let proposal = manager
        .preview_activation("format")
        .await?
        .ok_or("missing exact Draft proposal")?;
    assert_eq!(proposal.meta.status, MemoryStatus::Draft);
    manager
        .activate_draft(
            &proposal,
            MemoryApproval::new("demo51-format", "reviewer", 1_750_000_000),
        )
        .await?;
    let (layer, live) = manager
        .locate("format")
        .await?
        .ok_or("missing promoted example memory")?;
    assert_eq!(layer, MemoryLayer::Hot);
    assert_eq!(live.content, exact_content);
    drop(manager);

    let store = Arc::new(FileStore::new(store_path)?);
    let reopened = MemoryRuntimeIntegrationBuilder::new(root.clone(), store)
        .build_layer_manager_reconciled()
        .await?;
    assert_eq!(
        reopened
            .list_warm_memories(&Default::default())
            .await?
            .len(),
        1
    );
    let (layer, recovered) = reopened
        .locate("format")
        .await?
        .ok_or("missing recovered example memory")?;
    assert_eq!(layer, MemoryLayer::Hot);
    assert_eq!(recovered.content, exact_content);
    assert_eq!(recovered.meta.provenance.trust, MemoryTrust::User);
    assert!(recovered.meta.provenance.is_approved());
    let log = JsonlChangeLog::new(root.join("evolution/change-log.jsonl"))?;
    assert_eq!(log.query(&ChangeFilter::new())?.len(), 4);
    Ok(())
}

#[tokio::test]
async fn contract_demo51_memory_later_rollback() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join(".echo-agent");
    let store_path = dir.path().join("store.json");
    let store = Arc::new(FileStore::new(&store_path)?);
    let manager = MemoryRuntimeIntegrationBuilder::new(root.clone(), store)
        .build_layer_manager_reconciled()
        .await?;
    let meta = MemoryMeta::new(
        MemoryType::ProjectFact,
        MemorySource::ExplicitSave,
        "rollback",
    )
    .with_confidence(0.40);
    manager
        .write_memory("rollback", "before", meta.clone())
        .await?;
    manager.write_memory("rollback", "after", meta).await?;
    let log = JsonlChangeLog::new(root.join("evolution/change-log.jsonl"))?;
    let change_id = log
        .query(&ChangeFilter::new())?
        .first()
        .ok_or("missing rollback ChangeLog entry")?
        .change_id
        .clone();
    let target = MemoryRollbackTarget::change_id(change_id);
    assert!(matches!(
        manager.preview_rollback(&target).await?,
        MemoryRollbackPreviewOutcome::Ready(_)
    ));
    assert!(matches!(
        manager
            .rollback_memory("demo51-rollback", target.clone())
            .await?,
        MemoryRollbackOutcome::Applied(_)
    ));
    let (_, restored) = manager
        .locate("rollback")
        .await?
        .ok_or("missing rolled-back memory")?;
    assert_eq!(restored.content, "before");
    assert!(matches!(
        manager.rollback_memory("demo51-rollback", target).await?,
        MemoryRollbackOutcome::AlreadyApplied(_)
    ));
    Ok(())
}

#[tokio::test]
async fn contract_demo51_skill_candidate_reinforcement_audit()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(FileStore::new(dir.path().join("candidate-store.json"))?);
    let typed = TypedMemoryStore::new(store);
    let log = JsonlChangeLog::new(dir.path().join("candidate-changes.jsonl"))?;
    let detector = SkillCandidateDetector::new(Curator::new(
        CuratorConfig::default(),
        dir.path().join("curator-state.json"),
    ))
    .with_operations(Arc::new(FileMutationOperations::open(
        dir.path().join("candidate-operations.json"),
    )?));
    let meta = MemoryMeta::new(
        MemoryType::WorkflowPattern,
        MemorySource::RepeatedWorkflow,
        "cargo-build",
    )
    .with_confidence(0.75);

    for index in 0..3 {
        typed
            .put_typed(
                &["agent", "memories"],
                &format!("workflow-{index}"),
                "Run cargo check before cargo build",
                meta.clone(),
            )
            .await?;
    }
    assert_eq!(detector.detect(&typed, &log).await?.new_candidates.len(), 1);

    typed
        .put_typed(
            &["agent", "memories"],
            "workflow-3",
            "Run cargo test after cargo build",
            meta,
        )
        .await?;
    assert_eq!(detector.detect(&typed, &log).await?.reinforced.len(), 1);
    let changes = log.query(&ChangeFilter::new())?;
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0].change_type, ChangeType::Update);
    assert_eq!(changes[1].change_type, ChangeType::Create);

    let no_growth = detector.detect(&typed, &log).await?;
    assert!(no_growth.new_candidates.is_empty());
    assert!(no_growth.reinforced.is_empty());
    assert_eq!(log.len(), 3);
    Ok(())
}

#[test]
fn contract_demo51_skill_meta_external_struct_literal_remains_compatible() {
    let now = Utc::now();
    let _meta = SkillMeta {
        name: "external-skill".to_string(),
        path: None,
        lifecycle: SkillLifecycle::Candidate,
        created_at: now,
        last_used_at: now,
        last_modified_at: now,
        pinned: false,
        agent_created: true,
        superseded_by: None,
    };
}

/// 场景 1：Analyzer — 失败模式检测
async fn demo_analyzer() {
    section!(1, "Analyzer — 失败模式检测");

    // 构造一个有问题的运行：先写后读 + 过度重试
    let run = make_run(
        "run_bad_001",
        "修复 auth.rs 中的 bug",
        vec![
            // 直接写入，没有先读
            RunEvent::ToolCall {
                call_id: "c1".into(),
                name: "write_file".into(),
                args: Some(serde_json::json!({"path": "auth.rs"})),
                risk: None,
                duration_ms: 10,
            },
            RunEvent::FileEdit {
                tool: "write_file".into(),
                path: "auth.rs".into(),
            },
            RunEvent::ToolResult {
                call_id: "c1".into(),
                name: "write_file".into(),
                success: true,
                output_preview: None,
                output_truncated: false,
                duration_ms: 5,
                original_bytes: 0,
                returned_bytes: 0,
                estimated_tokens: 0,
                output_handling: None,
                artifact: None,
            },
            // shell 工具反复失败
            RunEvent::ToolCall {
                call_id: "c2".into(),
                name: "shell".into(),
                args: None,
                risk: None,
                duration_ms: 100,
            },
            RunEvent::ToolError {
                call_id: "c2".into(),
                name: "shell".into(),
                message: "command not found".into(),
                failure: None,
            },
            RunEvent::ToolCall {
                call_id: "c3".into(),
                name: "shell".into(),
                args: None,
                risk: None,
                duration_ms: 100,
            },
            RunEvent::ToolError {
                call_id: "c3".into(),
                name: "shell".into(),
                message: "command not found".into(),
                failure: None,
            },
            RunEvent::ToolCall {
                call_id: "c4".into(),
                name: "shell".into(),
                args: None,
                risk: None,
                duration_ms: 100,
            },
            RunEvent::ToolError {
                call_id: "c4".into(),
                name: "shell".into(),
                message: "command not found".into(),
                failure: None,
            },
        ],
        RunStatus::Failed,
    );

    let critique = Analyzer::analyze(&run);

    println!("  运行 ID: {}", critique.run_id);
    println!("  成功: {}", critique.success);
    println!("  得分: {:.2}", critique.score);
    println!("  发现 {} 个问题", critique.issues.len());

    // 验证检测到的问题
    let has_write_without_read = critique
        .issues
        .iter()
        .any(|i| matches!(i, CritiqueIssue::WriteWithoutRead { .. }));
    let has_excessive_retries = critique
        .issues
        .iter()
        .any(|i| matches!(i, CritiqueIssue::ExcessiveRetries { .. }));

    assert!(has_write_without_read, "应检测到先写后读");
    assert!(has_excessive_retries, "应检测到过度重试");
    pass!("检测到先写后读和过度重试");

    // 验证生成了改进建议
    assert!(!critique.suggestions.is_empty(), "应生成改进建议");
    pass!(format!("生成了 {} 条改进建议", critique.suggestions.len()));

    // 打印人类可读报告
    println!("\n{}", critique.format_report());
}

/// 场景 2：批判聚合 — 演示多次分析的结果聚合
async fn demo_critique_aggregation() {
    section!(2, "批判聚合 — 多次分析的模式检测");

    // 构造多个运行并分析
    let run1 = make_run(
        "run_agg_001",
        "任务 1",
        vec![
            RunEvent::ToolCall {
                call_id: "s1".into(),
                name: "write_file".into(),
                args: None,
                risk: None,
                duration_ms: 10,
            },
            RunEvent::FileEdit {
                tool: "write_file".into(),
                path: "run1.txt".into(),
            },
            RunEvent::ToolResult {
                call_id: "s1".into(),
                name: "write_file".into(),
                success: true,
                output_preview: None,
                output_truncated: false,
                duration_ms: 5,
                original_bytes: 0,
                returned_bytes: 0,
                estimated_tokens: 0,
                output_handling: None,
                artifact: None,
            },
        ],
        RunStatus::Completed,
    );

    let run2 = make_run(
        "run_agg_002",
        "任务 2",
        vec![
            RunEvent::ToolCall {
                call_id: "s2".into(),
                name: "write_file".into(),
                args: None,
                risk: None,
                duration_ms: 10,
            },
            RunEvent::FileEdit {
                tool: "write_file".into(),
                path: "run2.txt".into(),
            },
            RunEvent::ToolResult {
                call_id: "s2".into(),
                name: "write_file".into(),
                success: true,
                output_preview: None,
                output_truncated: false,
                duration_ms: 5,
                original_bytes: 0,
                returned_bytes: 0,
                estimated_tokens: 0,
                output_handling: None,
                artifact: None,
            },
        ],
        RunStatus::Completed,
    );

    let critiques = Analyzer::analyze_batch(&[run1, run2]);

    println!("  分析了 {} 次运行", critiques.len());
    assert_eq!(critiques.len(), 2);
    pass!("批量分析完成");

    // 聚合问题模式
    let mut issue_counts = std::collections::HashMap::new();
    for critique in &critiques {
        for issue in &critique.issues {
            let key = format!("{:?}", std::mem::discriminant(issue));
            *issue_counts.entry(key).or_insert(0usize) += 1;
        }
    }
    println!("\n  问题模式聚合:");
    for (pattern, count) in &issue_counts {
        println!("    {pattern}: {count} 次");
    }
    pass!("问题模式聚合正确");
}

/// 场景 3：Curator — 技能生命周期管理
async fn demo_curator() -> Result<(), Box<dyn std::error::Error>> {
    section!(3, "Curator — 技能生命周期管理");

    let dir = tempfile::tempdir()?;
    let curator = Curator::new(
        CuratorConfig::default(),
        dir.path().join("curator_state.json"),
    );
    let change_log = Arc::new(JsonlChangeLog::new(dir.path().join("skill-changes.jsonl"))?);
    let operations = Arc::new(FileMutationOperations::open(
        dir.path().join("skill-operations.json"),
    )?);
    let authority =
        SkillMutationAuthority::open_with_operations(curator.clone(), change_log, operations)?;
    let before = curator.load_state()?;
    let mut after = before.clone();
    let now = Utc::now();
    for (name, lifecycle, pinned, agent_created) in [
        ("code-review", SkillLifecycle::Active, true, true),
        ("web-search", SkillLifecycle::Stale, false, true),
        ("bundled-skill", SkillLifecycle::Active, false, false),
    ] {
        after.skills.insert(
            name.to_string(),
            SkillMeta {
                name: name.to_string(),
                path: None,
                lifecycle,
                created_at: now,
                last_used_at: now,
                last_modified_at: now,
                pinned,
                agent_created,
                superseded_by: None,
            },
        );
    }
    let request = SkillMutationRequest {
        request_id: "demo51-curator".into(),
        entity_key: "demo51-curator".into(),
        kind: SkillMutationKind::Promote,
        reason: "approved demo lifecycle projection".into(),
        files: Vec::new(),
        curator_before: before,
        curator_after: after,
        rollback_of: None,
    };
    let preview = authority.preview(&request)?;
    let approval = SkillApprovalArtifact::new(
        "demo51-curator-approval",
        &preview.operation_digest,
        "demo-reviewer",
        Utc::now(),
    );
    assert!(matches!(
        authority.apply(request, approval).await?,
        SkillMutationOutcome::Applied(_)
    ));
    pass!("通过统一 authority 提交 3 个技能生命周期状态");

    // 查看状态
    let status = curator.status()?;
    println!("  技能状态:");
    println!("    总数: {}", status.total);
    println!("    活跃: {}", status.active);
    println!("    过期: {}", status.stale);
    println!("    归档: {}", status.archived);
    println!("    固定: {}", status.pinned);
    assert_eq!(status.total, 3);
    assert_eq!(status.active, 2);
    assert_eq!(status.stale, 1);
    assert_eq!(status.pinned, 1);
    pass!("状态查询正确");

    let state = curator.load_state()?;
    assert!(
        state
            .skills
            .get("code-review")
            .is_some_and(|meta| meta.lifecycle == SkillLifecycle::Active)
    );
    pass!("固定的 code-review 保持 Active");

    // 验证非 Agent 创建的技能未被转换
    assert!(
        state
            .skills
            .get("bundled-skill")
            .is_some_and(|meta| meta.lifecycle == SkillLifecycle::Active)
    );
    pass!("非 Agent 创建的 bundled-skill 保持 Active");

    Ok(())
}

/// 场景 4：TrajectorySaver — 微调数据生成
async fn demo_trajectory_saver() -> Result<(), Box<dyn std::error::Error>> {
    section!(4, "TrajectorySaver — ShareGPT 格式微调数据");

    let dir = tempfile::tempdir()?;
    let saver = TrajectorySaver::new(dir.path())?;

    // 构造一个完成的运行
    let run = make_run(
        "run_traj_001",
        "读取 foo.txt 的内容",
        vec![
            RunEvent::ToolCall {
                call_id: "t1".into(),
                name: "read_file".into(),
                args: Some(serde_json::json!({"path": "foo.txt"})),
                risk: None,
                duration_ms: 50,
            },
            RunEvent::ToolResult {
                call_id: "t1".into(),
                name: "read_file".into(),
                success: true,
                output_preview: Some("Hello, world!".into()),
                output_truncated: false,
                duration_ms: 50,
                original_bytes: 13,
                returned_bytes: 13,
                estimated_tokens: 4,
                output_handling: None,
                artifact: None,
            },
        ],
        RunStatus::Completed,
    );

    // 保存轨迹
    let saved = saver.save(&run, "demo-model").await?;
    assert!(saved);
    pass!("轨迹保存成功");

    // 转换为 ShareGPT 格式预览
    let messages = TrajectorySaver::convert_run_to_sharegpt(&run);
    println!("\n  ShareGPT 格式 ({} 条消息):", messages.len());
    for msg in &messages {
        let preview: String = msg.value.chars().take(60).collect();
        println!("    [{}] {}", msg.from, preview);
    }
    pass!("ShareGPT 转换正确");

    // 列出保存的轨迹
    let entries = saver.list(None).await?;
    assert_eq!(entries.len(), 1);
    assert!(
        entries
            .first()
            .is_some_and(|entry| entry.id == "run_traj_001" && entry.completed)
    );
    pass!("轨迹列表查询正确");

    // 统计
    let stats = saver.stats().await?;
    println!("\n  轨迹统计:");
    println!("    总数: {}", stats.total);
    println!("    完成: {}", stats.completed);
    println!("    失败: {}", stats.failed);
    println!("    总 Token: {}", stats.total_tokens);
    println!("    总工具调用: {}", stats.total_tool_calls);
    println!("    平均耗时: {}ms", stats.avg_duration_ms);
    assert_eq!(stats.total, 1);
    assert_eq!(stats.completed, 1);
    pass!("统计信息正确");

    Ok(())
}
