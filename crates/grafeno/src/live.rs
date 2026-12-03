//! Live traversal: the nodes and edges reads walk, sent as they are walked
//! to whoever watches. Nothing of it is stored: with no watcher the hooks
//! cost one atomic load, and a watcher that falls behind loses events (it
//! is told how many) rather than slowing the reads down.
//!
//! What counts as walked:
//!
//! - a node read by id ([`crate::ReadTx::node`]): [`Activation::Node`];
//! - a node's edges read ([`crate::ReadTx::neighbors`],
//!   [`crate::ReadTx::neighbor_ids`], hops, paths, and
//!   [`crate::WriteTx::neighbor_ids`]): an [`Activation::Node`] for the node
//!   and an [`Activation::Edge`] for each edge followed, `from` the node
//!   `to` the other end (the way it was walked, not the edge's direction).
//!
//! Algorithms over a projection (PageRank, communities…) read every node
//! at once and are not reported.
//!
//! Work can be grouped under an [`Activity`] (a query, a tool call) with
//! [`activity`]: its events are sent in batches that name it. [`quiet`]
//! keeps a thread's reads from being reported (a viewer's own reads).

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use grafeno_core::{EdgeId, NodeId};
use serde::Serialize;

/// Events a scoped activity gathers before it sends them.
const BATCH: usize = 256;

/// One step of a walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Activation {
    /// A node was read or expanded.
    Node { id: NodeId },
    /// An edge was followed, from the node being expanded to its other end.
    Edge {
        id: EdgeId,
        from: NodeId,
        to: NodeId,
    },
}

/// The work a batch of events came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Activity {
    /// Unique in this process.
    pub id: u64,
    /// What it was: `query`, `tool:recall`, `http:find`…
    pub source: String,
    /// Who asked, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// Events of one namespace, in the order they happened.
#[derive(Clone, Debug, Serialize)]
pub struct Batch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    pub ns: String,
    pub events: Vec<Activation>,
}

/// The watchers of one database.
#[derive(Default)]
pub(crate) struct Hub {
    watchers: AtomicUsize,
    next: AtomicU64,
    subs: Mutex<Vec<Sub>>,
}

struct Sub {
    id: u64,
    ns: Option<String>,
    tx: SyncSender<Batch>,
    lost: Arc<AtomicU64>,
}

impl Hub {
    #[inline]
    fn watched(&self) -> bool {
        self.watchers.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn watch(self: &Arc<Self>, ns: Option<&str>, capacity: usize) -> Watch {
        let (tx, rx) = sync_channel(capacity.max(1));
        let lost = Arc::new(AtomicU64::new(0));
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut subs = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        subs.push(Sub {
            id,
            ns: ns.map(str::to_owned),
            tx,
            lost: lost.clone(),
        });
        self.watchers.store(subs.len(), Ordering::Relaxed);
        Watch {
            hub: Arc::downgrade(self),
            id,
            rx,
            lost,
        }
    }

    pub(crate) fn watchers(&self) -> usize {
        self.watchers.load(Ordering::Relaxed)
    }

    fn dispatch(&self, activity: &Option<Arc<Activity>>, ns: &str, events: Vec<Activation>) {
        if events.is_empty() {
            return;
        }
        let subs = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        let wanted: Vec<&Sub> = subs
            .iter()
            .filter(|sub| sub.ns.as_deref().is_none_or(|wanted| wanted == ns))
            .collect();
        let mut events = Some(events);
        for (at, sub) in wanted.iter().enumerate() {
            // The last watcher takes the events; the others get copies.
            let events = if at + 1 == wanted.len() {
                events.take().unwrap_or_default()
            } else {
                events.clone().unwrap_or_default()
            };
            let batch = Batch {
                activity: activity.as_deref().cloned(),
                ns: ns.to_owned(),
                events,
            };
            if let Err(TrySendError::Full(batch)) = sub.tx.try_send(batch) {
                sub.lost
                    .fetch_add(batch.events.len() as u64, Ordering::Relaxed);
            }
        }
    }
}

/// A subscription to a database's walks; it ends when dropped.
pub struct Watch {
    hub: Weak<Hub>,
    id: u64,
    rx: Receiver<Batch>,
    lost: Arc<AtomicU64>,
}

impl Watch {
    /// The next batch, waiting up to `timeout`; `None` when none came.
    pub fn next(&self, timeout: Duration) -> Option<Batch> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// The next batch if one is waiting.
    pub fn try_next(&self) -> Option<Batch> {
        self.rx.try_recv().ok()
    }

    /// The events lost since the last call because this watcher fell behind.
    pub fn take_lost(&self) -> u64 {
        self.lost.swap(0, Ordering::Relaxed)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            let mut subs = hub.subs.lock().unwrap_or_else(|e| e.into_inner());
            subs.retain(|sub| sub.id != self.id);
            hub.watchers.store(subs.len(), Ordering::Relaxed);
        }
    }
}

// ------------------------------------------------------------ thread scope

#[derive(Default)]
struct Scope {
    activity: Option<Arc<Activity>>,
    quiet: usize,
    held: usize,
    /// Events not sent yet, grouped by database and namespace.
    buffer: Vec<(Arc<Hub>, String, Vec<Activation>)>,
}

impl Scope {
    fn flush(&mut self) {
        let activity = self.activity.clone();
        for (hub, ns, events) in self.buffer.drain(..) {
            hub.dispatch(&activity, &ns, events);
        }
        self.held = 0;
    }
}

thread_local! {
    static SCOPE: RefCell<Scope> = RefCell::default();
}

static ACTIVITIES: AtomicU64 = AtomicU64::new(1);

/// Groups the walks of this thread under one activity until the guard is
/// dropped; they are sent in batches that name it. Nested activities
/// stand for their outer one while they last.
pub fn activity(source: impl Into<String>, by: Option<&str>) -> ActivityGuard {
    let activity = Arc::new(Activity {
        id: ACTIVITIES.fetch_add(1, Ordering::Relaxed),
        source: source.into(),
        by: by.map(str::to_owned),
    });
    let previous = SCOPE.with(|scope| {
        let mut scope = scope.borrow_mut();
        scope.flush();
        scope.activity.replace(activity)
    });
    ActivityGuard {
        previous,
        _thread: std::marker::PhantomData,
    }
}

/// Ends an [`activity`]: what it gathered is sent.
pub struct ActivityGuard {
    previous: Option<Arc<Activity>>,
    /// Bound to the thread it started on.
    _thread: std::marker::PhantomData<*const ()>,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        SCOPE.with(|scope| {
            let mut scope = scope.borrow_mut();
            scope.flush();
            scope.activity = previous;
        });
    }
}

/// Keeps this thread's walks from being reported until the guard is
/// dropped.
pub fn quiet() -> QuietGuard {
    SCOPE.with(|scope| scope.borrow_mut().quiet += 1);
    QuietGuard {
        _thread: std::marker::PhantomData,
    }
}

/// Ends a [`quiet`] stretch.
pub struct QuietGuard {
    _thread: std::marker::PhantomData<*const ()>,
}

impl Drop for QuietGuard {
    fn drop(&mut self) {
        SCOPE.with(|scope| {
            let mut scope = scope.borrow_mut();
            scope.quiet = scope.quiet.saturating_sub(1);
        });
    }
}

fn record(hub: &Arc<Hub>, ns: &str, events: impl Iterator<Item = Activation>) {
    SCOPE.with(|scope| {
        let Ok(mut scope) = scope.try_borrow_mut() else {
            return;
        };
        if scope.quiet > 0 {
            return;
        }
        if scope.activity.is_none() {
            hub.dispatch(&None, ns, events.collect());
            return;
        }
        let at = match scope.buffer.last() {
            Some((last, last_ns, _)) if Arc::ptr_eq(last, hub) && last_ns == ns => {
                scope.buffer.len() - 1
            }
            _ => {
                scope.buffer.push((hub.clone(), ns.to_owned(), Vec::new()));
                scope.buffer.len() - 1
            }
        };
        let before = scope.buffer[at].2.len();
        scope.buffer[at].2.extend(events);
        scope.held += scope.buffer[at].2.len() - before;
        if scope.held >= BATCH {
            scope.flush();
        }
    });
}

/// A node read by id.
#[inline]
pub(crate) fn node(hub: &Arc<Hub>, ns: &str, id: NodeId) {
    if hub.watched() {
        record(hub, ns, std::iter::once(Activation::Node { id }));
    }
}

/// A node's edges read: the node, then each edge followed.
#[inline]
pub(crate) fn expand(hub: &Arc<Hub>, ns: &str, from: NodeId, entries: &[crate::store::Adjacent]) {
    if hub.watched() {
        record(
            hub,
            ns,
            std::iter::once(Activation::Node { id: from }).chain(entries.iter().map(|entry| {
                Activation::Edge {
                    id: entry.edge,
                    from,
                    to: entry.other,
                }
            })),
        );
    }
}

impl crate::Grafeno {
    /// Watches the walks of reads on this database, of namespace `ns` or
    /// of all; up to `capacity` batches wait for the watcher before the
    /// rest are lost (and counted). Nothing is stored: a walk nobody
    /// watches is gone.
    pub fn watch(&self, ns: Option<&str>, capacity: usize) -> Watch {
        self.shared.live.watch(ns, capacity)
    }

    /// How many watchers the walks of this database have.
    pub fn watchers(&self) -> usize {
        self.shared.live.watchers()
    }
}
