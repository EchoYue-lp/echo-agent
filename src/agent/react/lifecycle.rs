use crate::agent::CancellationToken;
use crate::error::{AgentError, ReactError, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::Notify;

struct CloseState {
    accepting: bool,
    next_turn_id: u64,
    turns: HashMap<u64, CancellationToken>,
    unsettled_turns: usize,
    uncertain: HashMap<u64, UncertainTurnResources>,
}

struct UncertainTurnResources {
    run_id: Option<String>,
    execution_id: Option<String>,
    _resources: Box<dyn Send>,
}

impl UncertainTurnResources {
    fn observation_error(&self) -> ReactError {
        match self.run_id.as_ref() {
            Some(run_id) => ReactError::ExecutionNotSettled {
                run_id: run_id.clone(),
                execution_id: self.execution_id.clone(),
            },
            None => ReactError::Other(
                "Agent close blocked by an admitted recovery whose physical settlement is unknown"
                    .to_string(),
            ),
        }
    }
}

impl Default for CloseState {
    fn default() -> Self {
        Self {
            accepting: true,
            next_turn_id: 0,
            turns: HashMap::new(),
            unsettled_turns: 0,
            uncertain: HashMap::new(),
        }
    }
}

/// Admission and cancellation owner for turns accepted by one ReactAgent.
///
/// Turn outcomes remain owned by the existing execution path. This authority
/// only fences new work, requests cancellation, and lets `Agent::close` wait
/// until every accepted turn releases its lease.
pub(crate) struct ReactAgentCloseAuthority {
    parent: Option<Arc<Self>>,
    state: Mutex<CloseState>,
    idle: Notify,
}

impl Default for ReactAgentCloseAuthority {
    fn default() -> Self {
        Self {
            parent: None,
            state: Mutex::new(CloseState::default()),
            idle: Notify::new(),
        }
    }
}

impl ReactAgentCloseAuthority {
    pub(crate) fn projection_of(parent: Arc<Self>) -> Self {
        Self {
            parent: Some(parent),
            ..Self::default()
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, CloseState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn admit(
        self: &Arc<Self>,
        cancel: Option<CancellationToken>,
    ) -> Result<(ReactAgentTurnLease, CancellationToken)> {
        let (parent, cancel) = match self.parent.as_ref() {
            Some(parent) => {
                let (lease, cancel) = parent.admit(cancel)?;
                (Some(Box::new(lease)), Some(cancel))
            }
            None => (None, cancel),
        };
        let mut state = self.lock_state();
        if let Some(unknown) = state.uncertain.values().next() {
            return Err(unknown.observation_error());
        }
        if state.unsettled_turns > 0 {
            return Err(ReactError::ExecutionNotSettled {
                run_id: "react-agent-unsettled-turn".to_string(),
                execution_id: None,
            });
        }
        if !state.accepting {
            return Err(ReactError::Agent(Box::new(AgentError::Cancelled(
                "Agent is closed to new turns".to_string(),
            ))));
        }
        let next_turn_id = state.next_turn_id.checked_add(1).ok_or_else(|| {
            ReactError::Other("Agent turn admission identity exhausted".to_string())
        })?;
        let turn_id = state.next_turn_id;
        state.next_turn_id = next_turn_id;
        // Never cancel the caller's scope when closing one Agent. A child
        // still observes caller cancellation, while Agent close remains local.
        let cancel = cancel
            .map(|parent| parent.child_token())
            .unwrap_or_default();
        state.turns.insert(turn_id, cancel.clone());
        Ok((
            ReactAgentTurnLease {
                authority: Arc::clone(self),
                turn_id,
                active: true,
                started: false,
                parent,
            },
            cancel,
        ))
    }

    pub(crate) fn begin_close(&self) {
        let turns = {
            let mut state = self.lock_state();
            state.accepting = false;
            state.turns.values().cloned().collect::<Vec<_>>()
        };
        for cancel in turns {
            cancel.cancel();
        }
    }

    pub(crate) async fn wait_until_idle(&self) -> Result<()> {
        loop {
            let notified = self.idle.notified();
            let unsettled_turns = {
                let state = self.lock_state();
                if let Some(unknown) = state.uncertain.values().next() {
                    return Err(unknown.observation_error());
                }
                state.turns.is_empty().then_some(state.unsettled_turns)
            };
            if let Some(unsettled_turns) = unsettled_turns {
                if unsettled_turns > 0 {
                    return Err(ReactError::Other(format!(
                        "Agent close blocked by {unsettled_turns} turn(s) that ended without canonical settlement"
                    )));
                }
                return Ok(());
            }
            notified.await;
        }
    }
}

#[must_use]
pub(crate) struct ReactAgentTurnLease {
    parent: Option<Box<Self>>,
    authority: Arc<ReactAgentCloseAuthority>,
    turn_id: u64,
    active: bool,
    started: bool,
}

impl ReactAgentTurnLease {
    /// Mark that the canonical turn authority now owes a terminal settlement.
    pub(crate) fn mark_started(&mut self) {
        self.started = true;
        if let Some(parent) = self.parent.as_mut() {
            parent.mark_started();
        }
    }

    /// Release the close lease only after canonical terminal settlement.
    pub(crate) fn settle(mut self) {
        self.release(false);
        if let Some(parent) = self.parent.take() {
            parent.settle();
        }
    }

    pub(crate) fn retain_unknown(
        self,
        run_id: String,
        execution_id: Option<String>,
        resources: Box<dyn Send>,
    ) {
        self.retain_observed(Some(run_id), execution_id, resources);
    }

    /// 显式Resume可能尚无业务run；保留同一admission及原资源，不能伪造run身份。
    pub(crate) fn retain_unidentified(self, resources: Box<dyn Send>) {
        self.retain_observed(None, None, resources);
    }

    fn retain_observed(
        mut self,
        run_id: Option<String>,
        execution_id: Option<String>,
        resources: Box<dyn Send>,
    ) {
        if let Some(parent) = self.parent.take() {
            parent.retain_observed(run_id.clone(), execution_id.clone(), Box::new(()));
        }
        let mut state = self.authority.lock_state();
        state.accepting = false;
        state.uncertain.insert(
            self.turn_id,
            UncertainTurnResources {
                run_id,
                execution_id,
                _resources: resources,
            },
        );
        // 原turn/token与资源保留在同一close authority；Drop不制造release或替代owner。
        self.active = false;
        self.authority.idle.notify_waiters();
    }

    fn release(&mut self, record_debt: bool) {
        if !self.active {
            return;
        }
        self.active = false;
        let idle = {
            let mut state = self.authority.lock_state();
            state.turns.remove(&self.turn_id);
            if record_debt {
                state.unsettled_turns = state.unsettled_turns.saturating_add(1);
            }
            state.turns.is_empty()
        };
        if idle {
            self.authority.idle.notify_waiters();
        }
    }
}

impl Drop for ReactAgentTurnLease {
    fn drop(&mut self) {
        self.release(self.started);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn projection_close_is_local_and_parent_close_retains_original_turn_drain() -> Result<()>
    {
        let parent = Arc::new(ReactAgentCloseAuthority::default());
        let projection = Arc::new(ReactAgentCloseAuthority::projection_of(Arc::clone(&parent)));
        let (parent_lease, parent_cancel) = parent.admit(None)?;
        let (mut projected_lease, projected_cancel) = projection.admit(None)?;
        projected_lease.mark_started();
        projection.begin_close();
        assert!(projected_cancel.is_cancelled());
        assert!(!parent_cancel.is_cancelled());
        projected_lease.settle();
        projection.wait_until_idle().await?;
        parent_lease.settle();
        parent.wait_until_idle().await?;
        let projection = Arc::new(ReactAgentCloseAuthority::projection_of(Arc::clone(&parent)));
        let (lease, cancel) = projection.admit(None)?;
        parent.begin_close();
        assert!(cancel.is_cancelled());
        lease.settle();
        parent.wait_until_idle().await?;
        Ok(())
    }

    #[tokio::test]
    async fn projection_unknown_is_not_released_as_settled_by_parent_close() -> Result<()> {
        let parent = Arc::new(ReactAgentCloseAuthority::default());
        let projection = Arc::new(ReactAgentCloseAuthority::projection_of(Arc::clone(&parent)));
        let (mut lease, _) = projection.admit(None)?;
        lease.mark_started();
        lease.retain_unknown(
            "original-run".into(),
            Some("projected-execution".into()),
            Box::new(()),
        );
        let result = parent.wait_until_idle().await;
        assert!(
            matches!(result,Err(ReactError::ExecutionNotSettled { run_id, execution_id }) if run_id=="original-run" && execution_id.as_deref()==Some("projected-execution"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn close_cancels_only_the_agent_child_scope() -> Result<()> {
        let authority = Arc::new(ReactAgentCloseAuthority::default());
        let parent = CancellationToken::new();
        let (lease, child) = authority.admit(Some(parent.clone()))?;

        authority.begin_close();

        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        lease.settle();
        authority.wait_until_idle().await
    }

    #[tokio::test]
    async fn started_turn_drop_is_reported_as_close_debt() -> Result<()> {
        let authority = Arc::new(ReactAgentCloseAuthority::default());
        let (mut lease, _) = authority.admit(None)?;
        lease.mark_started();
        drop(lease);

        authority.begin_close();
        let error = authority.wait_until_idle().await.err().ok_or_else(|| {
            ReactError::Other("unsettled turn did not block Agent close".to_string())
        })?;
        assert!(error.to_string().contains("without canonical settlement"));
        Ok(())
    }
}
