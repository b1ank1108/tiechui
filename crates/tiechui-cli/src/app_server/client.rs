//! Bounded per-client outbound queue and in-flight request admission for `chui app-server`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

pub(super) const MAX_CLIENT_OUT_MESSAGES: usize = 512;
pub(super) const MAX_CLIENT_OUT_BYTES: usize = 8 << 20;
pub(super) const MAX_CLIENT_INFLIGHT: usize = 64;

#[derive(Debug, Clone, Copy)]
pub(super) struct ClientLimits {
    pub max_messages: usize,
    pub max_bytes: usize,
    pub max_inflight: usize,
}

impl Default for ClientLimits {
    fn default() -> Self {
        Self {
            max_messages: MAX_CLIENT_OUT_MESSAGES,
            max_bytes: MAX_CLIENT_OUT_BYTES,
            max_inflight: MAX_CLIENT_INFLIGHT,
        }
    }
}

struct QueueState {
    queue: VecDeque<String>,
    bytes: usize,
    closed: bool,
    aborted: bool,
}

struct ClientQueue {
    limits: ClientLimits,
    state: Mutex<QueueState>,
    notify: Notify,
    disconnect: CancellationToken,
}

impl ClientQueue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn try_push(&self, line: String) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let len = line.len();
        let over_messages = state.queue.len() >= self.limits.max_messages;
        let over_bytes =
            !state.queue.is_empty() && state.bytes.saturating_add(len) > self.limits.max_bytes;
        if over_messages || over_bytes {
            state.closed = true;
            state.aborted = true;
            state.queue.clear();
            state.bytes = 0;
            drop(state);
            self.disconnect.cancel();
            self.notify.notify_waiters();
            return false;
        }
        state.bytes = state.bytes.saturating_add(len);
        state.queue.push_back(line);
        drop(state);
        self.notify.notify_one();
        true
    }

    fn close_graceful(&self) {
        let mut state = self.lock();
        state.closed = true;
        drop(state);
        self.notify.notify_waiters();
    }

    fn abort(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.aborted = true;
        state.queue.clear();
        state.bytes = 0;
        drop(state);
        self.disconnect.cancel();
        self.notify.notify_waiters();
    }

    fn pop_next(&self) -> PopResult {
        let mut state = self.lock();
        if state.aborted {
            return PopResult::Closed;
        }
        if let Some(line) = state.queue.pop_front() {
            state.bytes = state.bytes.saturating_sub(line.len());
            return PopResult::Item(line);
        }
        if state.closed {
            PopResult::Closed
        } else {
            PopResult::Empty
        }
    }
}

enum PopResult {
    Item(String),
    Empty,
    Closed,
}

struct ClientOutInner {
    queue: Arc<ClientQueue>,
    inflight: Arc<Semaphore>,
    next_inbound_seq: AtomicU64,
}

impl Drop for ClientOutInner {
    fn drop(&mut self) {
        self.queue.close_graceful();
    }
}

#[derive(Clone)]
pub(super) struct ClientOut {
    inner: Arc<ClientOutInner>,
}

pub(super) struct ClientRx {
    queue: Arc<ClientQueue>,
}

pub(super) fn channel(limits: ClientLimits) -> (ClientOut, ClientRx) {
    let queue = Arc::new(ClientQueue {
        limits,
        state: Mutex::new(QueueState {
            queue: VecDeque::new(),
            bytes: 0,
            closed: false,
            aborted: false,
        }),
        notify: Notify::new(),
        disconnect: CancellationToken::new(),
    });
    let out = ClientOut {
        inner: Arc::new(ClientOutInner {
            queue: queue.clone(),
            inflight: Arc::new(Semaphore::new(limits.max_inflight.max(1))),
            next_inbound_seq: AtomicU64::new(0),
        }),
    };
    (out, ClientRx { queue })
}

impl ClientOut {
    pub(super) fn try_send(&self, line: String) -> bool {
        self.inner.queue.try_push(line)
    }

    pub(super) fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.inner.queue.disconnect.cancelled()
    }

    pub(super) fn is_disconnected(&self) -> bool {
        self.inner.queue.disconnect.is_cancelled()
    }

    pub(super) fn inflight(&self) -> &Arc<Semaphore> {
        &self.inner.inflight
    }

    pub(super) fn next_inbound_seq(&self) -> u64 {
        self.inner.next_inbound_seq.fetch_add(1, Ordering::Relaxed) + 1
    }
}

impl ClientRx {
    pub(super) async fn recv(&mut self) -> Option<String> {
        loop {
            let notified = self.queue.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.queue.pop_next() {
                PopResult::Item(line) => return Some(line),
                PopResult::Closed => return None,
                PopResult::Empty => notified.await,
            }
        }
    }

    pub(super) fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.queue.disconnect.cancelled()
    }

    pub(super) fn abort(&self) {
        self.queue.abort();
    }

    #[cfg(test)]
    pub(super) fn try_recv(&mut self) -> Option<String> {
        match self.queue.pop_next() {
            PopResult::Item(line) => Some(line),
            PopResult::Empty | PopResult::Closed => None,
        }
    }
}
