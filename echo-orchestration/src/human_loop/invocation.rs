//! Value-scoped routing for one invocation's human interaction transport.

use std::future::Future;
use std::sync::Arc;

use super::HumanLoopProvider;

tokio::task_local! {
    static INVOCATION_PROVIDER: Option<Arc<dyn HumanLoopProvider>>;
}

/// Return the provider captured by the current invocation, if any.
///
/// This scope is not inherited by `tokio::spawn`. A caller starting an owned
/// task must capture this value before spawning and re-establish it there.
pub fn invocation_provider() -> Option<Arc<dyn HumanLoopProvider>> {
    INVOCATION_PROVIDER.try_with(Clone::clone).ok().flatten()
}

/// Route human requests made by `future` to this invocation's provider.
pub async fn with_invocation_provider<F: Future>(
    provider: Arc<dyn HumanLoopProvider>,
    future: F,
) -> F::Output {
    with_optional_invocation_provider(Some(provider), future).await
}

/// Re-establish a captured provider, including an explicitly absent override.
///
/// Keeping `None` explicit prevents a previously captured standalone invocation
/// from borrowing an unrelated caller's transport when it is polled later.
/// Without an override, tools and permission handlers retain their own provider.
pub async fn with_optional_invocation_provider<F: Future>(
    provider: Option<Arc<dyn HumanLoopProvider>>,
    future: F,
) -> F::Output {
    INVOCATION_PROVIDER.scope(provider, future).await
}
