//! 进程内的物理资源、取消注册与续跑交接。宿主保留调度资格和业务完成条件。

use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

/// 已由执行者取得的资源。未知结果保留原租约，实际收尾后再按逆序释放。
pub trait ExecutionResourceReceipt: Send {
    fn observe_unsettled(&self, _key: &str, _execution_id: Option<&str>) {}
    fn release(self: Box<Self>) -> futures::future::BoxFuture<'static, ()>;
}

/// 同一资源还可能由前台入口保有。观察者只能投影不确定性，不能取走原租约。
impl<T: ExecutionResourceReceipt + 'static> ExecutionResourceReceipt for Arc<Mutex<Option<T>>> {
    fn observe_unsettled(&self, key: &str, execution_id: Option<&str>) {
        if let Some(resource) = self.lock().unwrap_or_else(|err| err.into_inner()).as_ref() {
            resource.observe_unsettled(key, execution_id);
        }
    }
    fn release(self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async move { drop(self) })
    }
}

type Resource = Arc<Mutex<Option<Box<dyn ExecutionResourceReceipt>>>>;

#[derive(Default)]
struct ResourceState {
    receipts: Vec<Resource>,
    observation: Option<(String, Option<String>)>,
    release: Option<Shared<BoxFuture<'static, ()>>>,
}

/// 原执行者保留的资源组。宿主索引使用弱引用，避免资源与宿主循环持有。
#[derive(Default)]
pub struct ExecutionResources {
    state: Mutex<ResourceState>,
}

impl ExecutionResources {
    pub fn retain<R: ExecutionResourceReceipt + 'static>(&self, receipt: R) -> Result<(), R> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.release.is_some() {
            return Err(receipt);
        }
        let receipt: Resource = Arc::new(Mutex::new(Some(Box::new(receipt))));
        state.receipts.push(receipt.clone());
        let observation = state.observation.clone();
        drop(state);
        if let Some((key, execution)) = observation {
            Self::observe_receipt(&receipt, &key, execution.as_deref());
        }
        Ok(())
    }

    fn observe_receipt(receipt: &Resource, key: &str, execution: Option<&str>) {
        let receipt = receipt.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(receipt) = receipt.as_ref() {
            receipt.observe_unsettled(key, execution);
        }
    }

    pub fn observe_unsettled(&self, key: &str, execution: Option<&str>) {
        let receipts = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.observation = Some((key.to_owned(), execution.map(str::to_owned)));
            state.receipts.clone()
        };
        for receipt in receipts {
            Self::observe_receipt(&receipt, key, execution);
        }
    }

    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .receipts
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 在同一临界区内确认仍持有资源且没有观察到未结算状态。锁损坏时拒绝继续。
    pub fn is_active_and_confirmed(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.release.is_none() && state.observation.is_none())
    }

    pub fn is_released(&self) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .release
                .as_ref()
                .is_some_and(|receipt| receipt.peek().is_some())
        })
    }

    /// 并发等待同一份收尾。开始回收后禁止追加，只有原异步资源全部释放才可宣告完成。
    pub async fn release(&self) {
        let (receipt, first) = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(receipt) = &state.release {
                (receipt.clone(), false)
            } else {
                let receipts = std::mem::take(&mut state.receipts);
                let receipt = async move {
                    for entry in receipts.into_iter().rev() {
                        let item = entry
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .take();
                        if let Some(item) = item {
                            item.release().await;
                        }
                    }
                }
                .boxed()
                .shared();
                state.release = Some(receipt.clone());
                (receipt, true)
            }
        };
        if first && let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // 调用者可以提前停止观察。原共享 future 继续持有并按逆序释放所有物理租约。
            drop(runtime.spawn(receipt.clone()));
        }
        receipt.await;
    }
}

#[derive(Default)]
struct CancellationState {
    next: u64,
    registrations: HashMap<String, Vec<(u64, CancellationToken)>>,
}

/// 每个执行宿主持有一份注册表。取消请求保留注册，只有原 guard 析构才移除。
#[derive(Default)]
pub struct ExecutionCancellations {
    state: Mutex<CancellationState>,
    idle: Notify,
}

#[must_use]
pub struct CancellationRegistration {
    owner: Weak<ExecutionCancellations>,
    key: String,
    id: u64,
}

impl ExecutionCancellations {
    pub fn register(
        self: &Arc<Self>,
        key: &str,
        token: CancellationToken,
    ) -> crate::error::Result<CancellationRegistration> {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        let id = state.next.checked_add(1).ok_or_else(|| {
            crate::error::ReactError::Other("cancellation registrations exhausted".into())
        })?;
        state.next = id;
        state
            .registrations
            .entry(key.to_owned())
            .or_default()
            .push((id, token));
        Ok(CancellationRegistration {
            owner: Arc::downgrade(self),
            key: key.to_owned(),
            id,
        })
    }

    pub fn is_active(&self, key: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .registrations
            .contains_key(key)
    }

    pub fn tokens(&self, key: &str) -> Vec<CancellationToken> {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state
            .registrations
            .get(key)
            .into_iter()
            .flatten()
            .map(|(_, token)| token.clone())
            .collect()
    }

    pub async fn wait_idle(&self, key: &str) {
        loop {
            let released = self.idle.notified();
            if !self.is_active(key) {
                return;
            }
            released.await;
        }
    }
}

impl Drop for CancellationRegistration {
    fn drop(&mut self) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let mut state = owner.state.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(tokens) = state.registrations.get_mut(&self.key) {
            tokens.retain(|(id, _)| *id != self.id);
            if tokens.is_empty() {
                state.registrations.remove(&self.key);
                drop(state);
                owner.idle.notify_waiters();
            }
        }
    }
}

/// 同一个 key 在一个时间点只有一个活动续跑者。后来的观察者加入同一回执。
pub struct ContinuationLease<T> {
    pub generation: u64,
    pub completion_tx: watch::Sender<Option<T>>,
    pub cancel: CancellationToken,
    pending_wakeup: bool,
}

pub enum ContinuationAdmission<T> {
    Joined(watch::Receiver<Option<T>>),
    Started(
        watch::Sender<Option<T>>,
        watch::Receiver<Option<T>>,
        CancellationToken,
    ),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationSettlement {
    Stale,
    Complete,
    Restart(u64),
}

/// 宿主用原登记锁同时保护 launcher 和本表，无需第二个调度器或第二份运行状态。
pub struct ContinuationLeases<T> {
    entries: HashMap<String, ContinuationLease<T>>,
}

impl<T> Default for ContinuationLeases<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<T> ContinuationLeases<T> {
    pub fn admit(&mut self, key: &str, generation: u64) -> ContinuationAdmission<T> {
        if let Some(active) = self.entries.get(key) {
            return ContinuationAdmission::Joined(active.completion_tx.subscribe());
        }
        let (tx, rx) = watch::channel(None);
        let cancel = CancellationToken::new();
        self.entries.insert(
            key.to_owned(),
            ContinuationLease {
                generation,
                completion_tx: tx.clone(),
                cancel: cancel.clone(),
                pending_wakeup: false,
            },
        );
        ContinuationAdmission::Started(tx, rx, cancel)
    }

    pub fn get(&self, key: &str) -> Option<&ContinuationLease<T>> {
        self.entries.get(key)
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = (&String, &ContinuationLease<T>)> {
        self.entries.iter()
    }

    /// 活跃期间合并多次唤醒。无活动租约时由宿主按原有资格决定是否启动。
    pub fn wake(&mut self, key: &str) -> bool {
        let Some(active) = self.entries.get_mut(key) else {
            return false;
        };
        active.pending_wakeup = true;
        true
    }
    pub fn is_pending(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(|e| e.pending_wakeup)
    }
    pub fn clear_wake(&mut self, key: &str) {
        if let Some(active) = self.entries.get_mut(key) {
            active.pending_wakeup = false;
        }
    }
    pub fn clear_wakes(&mut self) {
        for item in self.entries.values_mut() {
            item.pending_wakeup = false;
        }
    }

    pub fn settle(
        &mut self,
        key: &str,
        generation: u64,
        launcher: Option<u64>,
        terminal: bool,
    ) -> ContinuationSettlement {
        let Some(lease) = self
            .entries
            .get_mut(key)
            .filter(|lease| lease.generation == generation)
        else {
            return ContinuationSettlement::Stale;
        };
        if launcher.is_some_and(|next| next > generation) || (lease.pending_wakeup && !terminal) {
            lease.generation = launcher.unwrap_or(generation).max(generation);
            lease.cancel = CancellationToken::new();
            lease.pending_wakeup = false;
            return ContinuationSettlement::Restart(lease.generation);
        }
        self.entries.remove(key);
        ContinuationSettlement::Complete
    }
}
