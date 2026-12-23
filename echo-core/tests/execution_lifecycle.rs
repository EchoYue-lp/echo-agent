//! 原执行资源和单次续跑权的独立合同。
use echo_core::execution::{
    ContinuationAdmission, ContinuationLeases, ContinuationSettlement, ExecutionCancellations,
    ExecutionResourceReceipt, ExecutionResources,
};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct Held {
    key: u8,
    releases: Arc<Mutex<Vec<u8>>>,
    gate: Arc<Notify>,
    entered: Arc<Notify>,
}
impl ExecutionResourceReceipt for Held {
    fn release(self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async move {
            if self.key == 2 {
                self.entered.notify_one();
                self.gate.notified().await;
            }
            self.releases
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(self.key);
        })
    }
}

#[tokio::test]
async fn cancellation_of_one_waiter_does_not_release_or_duplicate_the_original_cleanup()
-> Result<(), Box<dyn std::error::Error>> {
    let resources = Arc::new(ExecutionResources::default());
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let releases = Arc::new(Mutex::new(vec![]));
    let item = |key| Held {
        key,
        entered: entered.clone(),
        gate: gate.clone(),
        releases: releases.clone(),
    };
    assert!(resources.retain(item(1)).is_ok());
    resources.observe_unsettled("worker", Some("original"));
    assert!(!resources.is_active_and_confirmed());
    assert!(resources.retain(item(2)).is_ok());
    let first = resources.clone();
    let observer = tokio::spawn(async move {
        first.release().await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified()).await?;
    assert!(!resources.is_released());
    assert!(resources.retain(item(3)).is_err());
    observer.abort();
    assert!(observer.await.is_err_and(|e| e.is_cancelled()));
    let second = resources.release();
    tokio::pin!(second);
    assert!(futures::poll!(&mut second).is_pending());
    assert!(
        releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    gate.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), second).await?;
    assert!(resources.is_released());
    resources.release().await;
    assert_eq!(*releases.lock().unwrap_or_else(|e| e.into_inner()), [2, 1]);
    Ok(())
}

#[tokio::test]
async fn cancellation_is_observed_until_the_last_original_registration_drops()
-> Result<(), Box<dyn std::error::Error>> {
    let owner = Arc::new(ExecutionCancellations::default());
    let a = owner.register("same", CancellationToken::new())?;
    let b = owner.register("same", CancellationToken::new())?;
    let peer = owner.register("peer", CancellationToken::new())?;
    for token in owner.tokens("same") {
        token.cancel();
    }
    assert_eq!(owner.tokens("same").len(), 2);
    assert!(
        owner
            .tokens("same")
            .iter()
            .all(CancellationToken::is_cancelled)
    );
    assert!(
        owner
            .tokens("peer")
            .iter()
            .all(|token| !token.is_cancelled())
    );
    drop(a);
    let wait = owner.wait_idle("same");
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());
    drop(b);
    tokio::time::timeout(std::time::Duration::from_secs(1), wait).await?;
    assert!(owner.is_active("peer"));
    drop(peer);
    Ok(())
}

#[test]
fn wakeups_coalesce_and_stale_continuations_cannot_take_a_new_generation() {
    let mut leases = ContinuationLeases::<()>::default();
    assert!(matches!(
        leases.admit("run", 4),
        ContinuationAdmission::Started(..)
    ));
    assert!(matches!(
        leases.admit("run", 4),
        ContinuationAdmission::Joined(_)
    ));
    assert!(leases.wake("run") && leases.wake("run"));
    assert_eq!(
        leases.settle("run", 3, None, false),
        ContinuationSettlement::Stale
    );
    assert_eq!(
        leases.settle("run", 4, Some(6), false),
        ContinuationSettlement::Restart(6)
    );
    assert!(!leases.is_pending("run"));
    assert!(leases.wake("run"));
    assert_eq!(
        leases.settle("run", 6, Some(4), false),
        ContinuationSettlement::Restart(6)
    );
    assert_eq!(
        leases.settle("run", 4, None, true),
        ContinuationSettlement::Stale
    );
    assert_eq!(
        leases.settle("run", 6, None, true),
        ContinuationSettlement::Complete
    );
    assert!(leases.is_empty());
}
