//! Restore an already-captured host binding around original physical work.
//! This bridge does not admit, start or settle an Agent invocation.

use crate::error::{ReactError, Result};

pub(crate) async fn scope_host_execution<'a, T: Send + 'a>(
    runtime: Option<&'a echo_core::tools::ExternalRunContext>,
    future: impl std::future::Future<Output = Result<T>> + Send + 'a,
) -> Result<T> {
    let Some((runtime, scope)) = runtime.and_then(|runtime| {
        runtime
            .delegation_scope
            .as_ref()
            .map(|scope| (runtime, scope))
    }) else {
        return future.await;
    };
    let mut result = None;
    let scoped = scope
        .scope_execution(
            runtime,
            Box::pin(async {
                result = Some(future.await);
                Ok(())
            }),
        )
        .await;
    match (result, scoped) {
        (Some(Err(original)), _) => Err(original),
        (Some(Ok(value)), Ok(())) => Ok(value),
        (_, Err(error)) => Err(error),
        (None, Ok(())) => Err(ReactError::Other(
            "host execution scope did not poll the original future".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::tools::{DelegationScope, ExternalRunContext};
    use futures::future::BoxFuture;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    enum Policy {
        Pass,
        Refuse,
        Unpolled,
        RefuseAfter,
    }
    struct Scope(Policy);
    impl DelegationScope for Scope {
        fn admit<'a>(
            &'a self,
            _: &'a serde_json::Value,
            _: &'a ExternalRunContext,
        ) -> BoxFuture<'a, Result<Arc<dyn DelegationScope>>> {
            Box::pin(async {
                Err(ReactError::Other(
                    "root bridge must not admit a child".into(),
                ))
            })
        }
        fn scope_execution<'a>(
            &'a self,
            _: &'a ExternalRunContext,
            future: BoxFuture<'a, Result<()>>,
        ) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                match self.0 {
                    Policy::Pass => future.await,
                    Policy::Refuse => Err(ReactError::Other("original scope refusal".into())),
                    Policy::Unpolled => Ok(()),
                    Policy::RefuseAfter => {
                        let _ = future.await;
                        Err(ReactError::Other("scope cleanup failure".into()))
                    }
                }
            })
        }
    }
    fn runtime(policy: Policy) -> ExternalRunContext {
        ExternalRunContext {
            delegation_scope: Some(Arc::new(Scope(policy))),
            ..Default::default()
        }
    }
    #[derive(Debug, PartialEq)]
    struct OriginalValue(u64);

    #[tokio::test]
    async fn original_typed_result_crosses_existing_scope_without_serialization() -> Result<()> {
        let runtime = runtime(Policy::Pass);
        assert_eq!(
            scope_host_execution(Some(&runtime), async { Ok(OriginalValue(19)) }).await?,
            OriginalValue(19)
        );
        assert_eq!(
            scope_host_execution(None, async { Ok(OriginalValue(23)) }).await?,
            OriginalValue(23)
        );
        assert_eq!(
            scope_host_execution(Some(&ExternalRunContext::default()), async {
                Ok(OriginalValue(29))
            })
            .await?,
            OriginalValue(29)
        );
        Ok(())
    }
    #[tokio::test]
    async fn refusal_never_polls_original_future_and_false_success_is_rejected() {
        for policy in [Policy::Refuse, Policy::Unpolled] {
            let original = runtime(policy);
            let polled = AtomicBool::new(false);
            let result = scope_host_execution(Some(&original), async {
                polled.store(true, Ordering::SeqCst);
                Ok(OriginalValue(1))
            })
            .await;
            assert!(result.is_err());
            assert!(!polled.load(Ordering::SeqCst));
        }
    }
    #[tokio::test]
    async fn original_failure_is_preserved_when_the_scope_also_fails() {
        let original = runtime(Policy::RefuseAfter);
        let result = scope_host_execution(Some(&original), async {
            Err::<OriginalValue, _>(ReactError::Other("original execution failure".into()))
        })
        .await;
        assert_eq!(
            result.map_err(|error| error.to_string()),
            Err("original execution failure".to_string())
        );
    }
}
