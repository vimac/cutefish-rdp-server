//! Connection confirmation gate shared between the RDP accept path, the
//! system notification and the tray.
//!
//! The gate is consulted right after TCP accept and before the socket is
//! handed to IronRDP, i.e. before any RDP protocol bytes are exchanged.
//!
//! A single RDP login from a client such as Windows App opens several TCP
//! connections (retries, IPv4/IPv6 races). All handshakes that arrive while a
//! decision is pending share that ONE decision — one prompt, one answer — and
//! every one of them is admitted or rejected together. Once a decision is
//! made the pending slot is cleared immediately: a late handshake then starts
//! a fresh prompt instead of hanging on an already-resolved id.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

/// How incoming client connections are approved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmMode {
    /// Confirm every connection locally (the default).
    Ask,
    /// Accept every connection; credential validation still applies.
    Auto,
}

impl ConfirmMode {
    /// Parse a `CUTEFISH_RDP_CONFIRM` value; `None` means invalid input.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// Value accepted by `CUTEFISH_RDP_CONFIRM`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
        }
    }
}

/// How long a connection may wait for a local decision; the connection is
/// rejected after the timeout.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(300);

/// A connection waiting for a local decision, published to the UI.
#[derive(Debug, Clone)]
pub struct PendingConnection {
    pub id: u64,
    /// What is shown to the user, e.g. the remote peer address.
    pub label: String,
}

/// Lifecycle events of pending connections, consumed by the main loop to
/// keep the tray and the notification in sync.
#[derive(Debug)]
pub enum ConfirmEvent {
    Requested(PendingConnection),
    Finished(u64),
}

struct Inner {
    mode: ConfirmMode,
    next_id: u64,
    /// The decision currently awaiting the user, if any. Every handshake of
    /// the same login piggybacks on it.
    pending: Option<PendingConnection>,
    /// All handshakes sharing the pending decision.
    waiters: HashMap<u64, Vec<oneshot::Sender<bool>>>,
    /// Deadline of the pending decision; each retry refreshes it.
    deadline: Option<tokio::time::Instant>,
    /// Wakes the waiter task when a retry extends the deadline.
    deadline_changed: Arc<tokio::sync::Notify>,
    /// Ids whose decision has been made and whose prompt was closed. Used so
    /// a late handshake never piggybacks on an already-resolved decision.
    resolved: HashSet<u64>,
}

/// Shared gate: the TCP source awaits [`ConfirmGate::request`], the
/// notification and tray resolve through [`ConfirmGate::resolve`], and the
/// mode can be switched at runtime without touching pending decisions.
pub struct ConfirmGate {
    inner: Mutex<Inner>,
    events: UnboundedSender<ConfirmEvent>,
    timeout: Duration,
}

impl ConfirmGate {
    /// Create the gate and the receiver of its lifecycle events.
    pub fn new(mode: ConfirmMode) -> (Arc<Self>, UnboundedReceiver<ConfirmEvent>) {
        Self::with_timeout(mode, CONFIRM_TIMEOUT)
    }

    pub fn with_timeout(
        mode: ConfirmMode,
        timeout: Duration,
    ) -> (Arc<Self>, UnboundedReceiver<ConfirmEvent>) {
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(Self {
            inner: Mutex::new(Inner {
                mode,
                next_id: 0,
                pending: None,
                waiters: HashMap::new(),
                deadline: None,
                deadline_changed: Arc::new(tokio::sync::Notify::new()),
                resolved: HashSet::new(),
            }),
            events: events_tx,
            timeout,
        });
        (gate, events_rx)
    }

    pub fn mode(&self) -> ConfirmMode {
        self.inner.lock().expect("confirm gate mutex").mode
    }

    /// Switch the approval mode. Pending decisions and established sessions
    /// are unaffected; only connections accepted afterwards see the new mode.
    pub fn set_mode(&self, mode: ConfirmMode) {
        self.inner.lock().expect("confirm gate mutex").mode = mode;
    }

    /// Wait for a local decision on a connection identified by `label`.
    /// Returns `true` only when the user explicitly allows it; a timeout, a
    /// deny, or a vanished consumer rejects the connection.
    ///
    /// Must only be awaited from an owned per-connection task in the TCP
    /// source, where stalling that one connection is exactly the point.
    pub async fn request(&self, label: String) -> bool {
        let (tx, mut rx) = oneshot::channel();
        let (id, is_owner) = {
            let mut inner = self.inner.lock().expect("confirm gate mutex");
            match inner.pending.as_ref().map(|pending| pending.id) {
                // A handshake of the same login: join the pending decision.
                Some(id) => {
                    inner.waiters.entry(id).or_default().push(tx);
                    inner.deadline = Some(tokio::time::Instant::now() + self.timeout);
                    inner.deadline_changed.notify_one();
                    (id, false)
                }
                // First handshake of a new login: raise one prompt.
                None => {
                    let id = inner.next_id;
                    inner.next_id += 1;
                    inner.pending = Some(PendingConnection {
                        id,
                        label: label.clone(),
                    });
                    inner.waiters.entry(id).or_default().push(tx);
                    inner.deadline = Some(tokio::time::Instant::now() + self.timeout);
                    let _ = self
                        .events
                        .send(ConfirmEvent::Requested(PendingConnection { id, label }));
                    (id, true)
                }
            }
        };

        if is_owner {
            // The owner also enforces the (refreshed) timeout for the whole
            // group. A decision from the UI clears `pending`, so once the UI
            // answers this loop exits via the channel and must NOT re-clear
            // anything: a later handshake may already own a new decision.
            let changed = Arc::clone(
                &self
                    .inner
                    .lock()
                    .expect("confirm gate mutex")
                    .deadline_changed,
            );
            loop {
                let deadline = self
                    .inner
                    .lock()
                    .expect("confirm gate mutex")
                    .deadline
                    .unwrap_or_else(|| tokio::time::Instant::now() + self.timeout);
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {
                        // Only the group that is still pending may time out.
                        let timed_out = {
                            let inner = self.inner.lock().expect("confirm gate mutex");
                            inner.pending.as_ref().map(|p| p.id) == Some(id)
                        };
                        if timed_out {
                            self.finish(id, false);
                        }
                        return false;
                    }
                    decision = &mut rx => {
                        return decision.unwrap_or(false);
                    }
                    _ = changed.notified() => continue,
                }
            }
        } else {
            rx.await.unwrap_or(false)
        }
    }

    /// Resolve a pending request from the UI; unknown or already-finished
    /// ids are ignored. EVERY handshake sharing the decision is answered, so
    /// one approval grants the whole login and no connection is left hanging.
    pub fn resolve(&self, id: u64, allow: bool) {
        let waiters = {
            let mut inner = self.inner.lock().expect("confirm gate mutex");
            // A decision can only be made once.
            if inner.pending.as_ref().map(|p| p.id) != Some(id) {
                return;
            }
            inner.waiters.remove(&id).unwrap_or_default()
        };
        // Clear the pending slot BEFORE waking anyone, so a handshake that
        // arrives in the meantime opens a fresh prompt instead of joining an
        // already-decided group.
        self.finish(id, allow);
        for tx in waiters {
            let _ = tx.send(allow);
        }
    }

    /// Close out a decision: clear its prompt state and notify the UI.
    fn finish(&self, id: u64, _decision: bool) {
        {
            let mut inner = self.inner.lock().expect("confirm gate mutex");
            inner.waiters.remove(&id);
            if inner.pending.as_ref().map(|p| p.id) == Some(id) {
                inner.pending = None;
                inner.deadline = None;
            }
            inner.resolved.insert(id);
        }
        let _ = self.events.send(ConfirmEvent::Finished(id));
    }
}

#[cfg(test)]
impl ConfirmGate {
    /// Test helper: number of waiters registered for the current pending
    /// decision, or 0 when nothing is pending.
    fn pending_waiter_count(&self) -> usize {
        let inner = self.inner.lock().expect("confirm gate mutex");
        match &inner.pending {
            Some(pending) => inner
                .waiters
                .get(&pending.id)
                .map(|waiters| waiters.len())
                .unwrap_or(0),
            None => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirm_mode_is_parsed() {
        assert_eq!(ConfirmMode::parse("ask"), Some(ConfirmMode::Ask));
        assert_eq!(ConfirmMode::parse("AUTO"), Some(ConfirmMode::Auto));
        assert_eq!(ConfirmMode::parse(" auto "), Some(ConfirmMode::Auto));
        assert_eq!(ConfirmMode::parse(""), None);
        assert_eq!(ConfirmMode::parse("yes"), None);
        assert_eq!(ConfirmMode::Ask.as_str(), "ask");
        assert_eq!(ConfirmMode::Auto.as_str(), "auto");
    }

    #[tokio::test]
    async fn request_resolves_when_allowed() {
        let (gate, mut events) =
            ConfirmGate::with_timeout(ConfirmMode::Ask, Duration::from_secs(5));
        let handle = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(pending) =
            events.recv().await.expect("request event is published")
        else {
            panic!("first event must be Requested");
        };
        assert_eq!(pending.label, "10.0.0.2");
        gate.resolve(pending.id, true);
        assert!(handle.await.expect("request task completes"));
        match events.recv().await.expect("finish event is published") {
            ConfirmEvent::Finished(id) => assert_eq!(id, pending.id),
            other => panic!("unexpected event: {other:?}"),
        }
        // A stale resolve is a no-op.
        gate.resolve(pending.id, false);
    }

    #[tokio::test]
    async fn request_resolves_when_denied() {
        let (gate, mut events) =
            ConfirmGate::with_timeout(ConfirmMode::Ask, Duration::from_secs(5));
        let handle = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(pending) =
            events.recv().await.expect("request event is published")
        else {
            panic!("first event must be Requested");
        };
        gate.resolve(pending.id, false);
        assert!(!handle.await.expect("request task completes"));
    }

    #[tokio::test]
    async fn all_handshakes_of_one_login_share_one_decision() {
        // This is the regression that produced two prompts for a single
        // Windows App login: every handshake must be admitted by one Allow.
        let (gate, mut events) =
            ConfirmGate::with_timeout(ConfirmMode::Ask, Duration::from_secs(5));
        let first = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(pending) =
            events.recv().await.expect("request event is published")
        else {
            panic!("first event must be Requested");
        };
        let second = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let third = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        while gate.pending_waiter_count() < 3 {
            tokio::task::yield_now().await;
        }
        // Only one prompt was raised.
        assert!(events.try_recv().is_err(), "one login = one prompt");
        gate.resolve(pending.id, true);
        // All three handshakes are admitted by that single decision.
        assert!(first.await.expect("first completes"));
        assert!(second.await.expect("second completes"));
        assert!(third.await.expect("third completes"));
        match events.recv().await.expect("finish event is published") {
            ConfirmEvent::Finished(id) => assert_eq!(id, pending.id),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_handshake_after_resolve_raises_a_fresh_prompt() {
        // Regression for "reconnect hangs with no new prompt": a late
        // handshake must not join an already-resolved decision.
        let (gate, mut events) =
            ConfirmGate::with_timeout(ConfirmMode::Ask, Duration::from_secs(5));
        let first = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(pending) =
            events.recv().await.expect("request event is published")
        else {
            panic!("first event must be Requested");
        };
        gate.resolve(pending.id, true);
        assert!(first.await.expect("first completes"));
        let _ = events.recv().await; // Finished

        let second = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(fresh) =
            tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("a fresh prompt is raised")
                .expect("event is published")
        else {
            panic!("reconnect must produce Requested");
        };
        assert_ne!(fresh.id, pending.id, "reconnect gets a new decision id");
        gate.resolve(fresh.id, true);
        assert!(second.await.expect("second completes"));
    }

    #[tokio::test]
    async fn request_times_out_and_rejects() {
        let (gate, mut events) =
            ConfirmGate::with_timeout(ConfirmMode::Ask, Duration::from_millis(80));
        let handle = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(pending) =
            events.recv().await.expect("request event is published")
        else {
            panic!("first event must be Requested");
        };
        assert!(!handle.await.expect("request task completes"));
        match events.recv().await.expect("finish event is published") {
            ConfirmEvent::Finished(id) => assert_eq!(id, pending.id),
            other => panic!("unexpected event: {other:?}"),
        }
        // A late handshake after timeout gets a fresh prompt.
        let second = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(fresh) =
            tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("fresh prompt after timeout")
                .expect("event is published")
        else {
            panic!("must raise a new prompt");
        };
        assert_ne!(fresh.id, pending.id);
        gate.resolve(fresh.id, true);
        assert!(second.await.expect("second completes"));
    }

    #[tokio::test]
    async fn retries_refresh_the_deadline() {
        let (gate, mut events) =
            ConfirmGate::with_timeout(ConfirmMode::Ask, Duration::from_millis(120));
        let first = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(pending) =
            events.recv().await.expect("request event is published")
        else {
            panic!("first event must be Requested");
        };
        tokio::time::sleep(Duration::from_millis(70)).await;
        let retry = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        assert!(
            events.try_recv().is_err(),
            "retry must not publish a prompt"
        );
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(!first.is_finished(), "retry must refresh the deadline");
        gate.resolve(pending.id, true);
        assert!(first.await.expect("first request completes"));
        assert!(retry.await.expect("retry completes"));
    }

    #[tokio::test]
    async fn mode_switch_does_not_disturb_a_pending_decision() {
        let (gate, mut events) =
            ConfirmGate::with_timeout(ConfirmMode::Ask, Duration::from_secs(5));
        let handle = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.request("10.0.0.2".to_string()).await }
        });
        let ConfirmEvent::Requested(pending) =
            events.recv().await.expect("request event is published")
        else {
            panic!("first event must be Requested");
        };
        gate.set_mode(ConfirmMode::Auto);
        assert_eq!(gate.mode(), ConfirmMode::Auto);
        assert!(events.try_recv().is_err(), "no event from a mode switch");
        gate.resolve(pending.id, false);
        assert!(!handle.await.expect("request task completes"));
    }
}
