//! What happened, for an agent catching up: the domain events of the
//! change log (`task.claimed`, `knowledge.superseded`, `agent.connected`),
//! filtered, from a cursor the agent keeps on the server.
//!
//! Nothing new is stored for this: the events ride on the change log's
//! entries ([`grafeno::ChangeEvent`]), so the server-sent events stream and
//! webhooks carry them too, and they are kept, pruned and replicated with
//! the log. A cursor is a sequence number of the namespace's log; a reader
//! that hands back the cursor it was given gets exactly what came after
//! it, in order, whatever it missed while away. When the log no longer
//! holds what came after a cursor (pruned), the answer says so (`gap`) and
//! carries a snapshot of the tasks open now, read in the same snapshot as
//! the new cursor, so nothing is lost between the two.

use std::collections::HashMap;

use grafeno::{Change, ChangeEvent, ChangeOp, NodeId, ReadTx, Result, Timestamp, WriteTx};
use serde::{Deserialize, Serialize};

use super::identity::{load, store};
use super::kinds;
use super::tasks::{self, Status};

/// At most this many entries of the log read by one call.
pub const MAX_SCAN: usize = 10_000;
/// At most this many events returned by one call.
pub const MAX_LIMIT: usize = 1_000;
/// At most this many open tasks in a snapshot.
pub const SNAPSHOT_TASKS: usize = 1_000;

/// Which events a reader wants; everything when empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Filter {
    /// Event types or families (`task`, `task.claimed`, `knowledge.`).
    pub types: Vec<String>,
    /// Only events of this task (by key).
    pub task: Option<String>,
    /// Only events of this record, or naming it (an edge's end, the
    /// version replaced).
    pub entity: Option<u128>,
    /// Only events of records anchored in this room (or palace) of the
    /// memory palace, or of edges with an end anchored there.
    pub room: Option<NodeId>,
    /// Also ordinary changes (no event), as `change`, matched by `entity`
    /// and `room` alone.
    pub changes: bool,
}

/// One event, for an agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub seq: u64,
    pub at: Timestamp,
    /// The event's type; `change` for an ordinary change.
    #[serde(rename = "type")]
    pub kind: String,
    /// The record it happened to (node, edge or hyperedge id).
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
    /// The principal that wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// For an ordinary change: created, updated or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<ChangeOp>,
}

/// An open task, in a snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Open {
    pub key: String,
    pub status: Status,
    pub v: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// What the reader missed when the log no longer holds it: what is open
/// now, as of `Synced::cursor`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub tasks: Vec<Open>,
    /// More open tasks than a snapshot lists.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// What [`sync`] returns.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Synced {
    /// Where to continue: hand it back to get what came after.
    pub cursor: u64,
    pub items: Vec<Item>,
    /// More is waiting after `cursor`.
    pub more: bool,
    /// What came after the cursor given was pruned from the log: the
    /// snapshot stands for it.
    pub gap: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    /// Entries of the log read.
    pub scanned: usize,
}

/// A cursor kept on the server for a reader.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    pub seq: u64,
    pub at: Timestamp,
}

fn cursor_key(reader: &str, name: &str) -> String {
    format!("{reader}\u{1f}{name}")
}

/// The cursor `reader` keeps under `name` (0, the start, if none).
pub fn cursor(read: &ReadTx, ns: &str, reader: &str, name: &str) -> Result<u64> {
    Ok(load::<Cursor>(read, ns, kinds::CURSOR, &cursor_key(reader, name))?.map_or(0, |c| c.seq))
}

/// Keeps `seq` as the cursor of `reader` under `name`: what it handled.
pub fn set_cursor(
    tx: &mut WriteTx,
    ns: &str,
    reader: &str,
    name: &str,
    seq: u64,
    now: Timestamp,
) -> Result<()> {
    super::check_key("cursor name", name)?;
    store(
        tx,
        ns,
        kinds::CURSOR,
        &cursor_key(reader, name),
        &Cursor { seq, at: now },
    )
}

fn record_id(change: &Change) -> u128 {
    change
        .node
        .map(|id| id.as_u128())
        .or(change.edge.map(|id| id.as_u128()))
        .or(change.hyperedge.map(|id| id.as_u128()))
        .unwrap_or(0)
}

fn names(change: &Change, event: Option<&ChangeEvent>, entity: u128) -> bool {
    let text = || NodeId::from_u128(entity).to_string();
    record_id(change) == entity
        || change.from.is_some_and(|id| id.as_u128() == entity)
        || change.to.is_some_and(|id| id.as_u128() == entity)
        || change.nodes.iter().any(|id| id.as_u128() == entity)
        || event.is_some_and(|e| e.other.as_deref() == Some(text().as_str()))
}

/// Whether a node is anchored in the room (or palace), remembered per node.
struct Rooms<'a> {
    read: &'a ReadTx,
    ns: &'a str,
    room: NodeId,
    known: HashMap<NodeId, bool>,
}

impl Rooms<'_> {
    fn holds(&mut self, node: NodeId) -> Result<bool> {
        if let Some(known) = self.known.get(&node) {
            return Ok(*known);
        }
        let inside = node == self.room
            || crate::palace::anchors_of(self.read, self.ns, node)?
                .iter()
                .any(|place| place.room == Some(self.room) || place.palace == Some(self.room));
        self.known.insert(node, inside);
        Ok(inside)
    }

    fn change(&mut self, change: &Change) -> Result<bool> {
        let mut ends: Vec<NodeId> = change.node.into_iter().collect();
        ends.extend(change.from);
        ends.extend(change.to);
        ends.extend(change.nodes.iter().copied());
        for node in ends {
            if self.holds(node)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn item(change: &Change, event: Option<&ChangeEvent>) -> Item {
    Item {
        seq: change.seq,
        at: change.at,
        kind: event.map_or_else(|| "change".to_owned(), |e| e.kind.clone()),
        id: NodeId::from_u128(record_id(change)).to_string(),
        v: event.and_then(|e| e.v),
        key: event.and_then(|e| e.key.clone()),
        agent: event.and_then(|e| e.agent.clone()),
        other: event.and_then(|e| e.other.clone()),
        by: change.by.clone(),
        op: event.is_none().then_some(change.op),
    }
}

/// The open tasks now, for a reader that missed what the log pruned.
pub fn snapshot(read: &ReadTx, ns: &str, now: Timestamp) -> Result<Snapshot> {
    let open = [
        Status::Pending,
        Status::Reserved,
        Status::InProgress,
        Status::Blocked,
    ];
    let mut found = tasks::list(read, ns, &open, None, SNAPSHOT_TASKS + 1, now)?;
    let truncated = found.len() > SNAPSHOT_TASKS;
    found.truncate(SNAPSHOT_TASKS);
    Ok(Snapshot {
        tasks: found
            .into_iter()
            .map(|task| Open {
                status: task.status_at(now),
                v: task.version,
                agent: task
                    .lease
                    .as_ref()
                    .filter(|lease| lease.expires_at > now)
                    .map(|lease| lease.agent.clone()),
                key: task.key,
            })
            .collect(),
        truncated,
    })
}

/// Up to `limit` events after `since` that pass `filter`, oldest first,
/// reading at most [`MAX_SCAN`] entries of the log. The cursor returned
/// is past every entry read, those filtered out included.
pub fn sync(
    read: &ReadTx,
    ns: &str,
    since: u64,
    filter: &Filter,
    limit: usize,
    now: Timestamp,
) -> Result<Synced> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let mut out = Synced {
        cursor: since,
        ..Synced::default()
    };
    let mut rooms = filter.room.map(|room| Rooms {
        read,
        ns,
        room,
        known: HashMap::new(),
    });
    let mut first = true;
    loop {
        let page = read.changes(ns, out.cursor, 500.min(MAX_SCAN - out.scanned).max(1))?;
        if first && page.gap {
            // What came after `since` is gone: the state now stands for it.
            out.gap = true;
            out.snapshot = Some(snapshot(read, ns, now)?);
            out.cursor = page.last;
            return Ok(out);
        }
        first = false;
        for change in &page.changes {
            if out.items.len() >= limit {
                out.more = true;
                return Ok(out);
            }
            out.scanned += 1;
            out.cursor = change.seq;
            let events: Vec<Option<&ChangeEvent>> = if change.events.is_empty() {
                if filter.changes {
                    vec![None]
                } else {
                    Vec::new()
                }
            } else {
                change.events.iter().map(Some).collect()
            };
            let mut in_room = None;
            for event in events {
                let wanted = match event {
                    Some(event) => {
                        (filter.types.is_empty() || filter.types.iter().any(|t| event.is(t)))
                            && filter.task.as_deref().is_none_or(|task| {
                                event.is("task") && event.key.as_deref() == Some(task)
                            })
                    }
                    None => filter.types.is_empty() && filter.task.is_none(),
                } && filter
                    .entity
                    .is_none_or(|entity| names(change, event, entity));
                if !wanted {
                    continue;
                }
                if let Some(rooms) = rooms.as_mut() {
                    let inside = match in_room {
                        Some(inside) => inside,
                        None => *in_room.insert(rooms.change(change)?),
                    };
                    if !inside {
                        continue;
                    }
                }
                out.items.push(item(change, event));
            }
        }
        out.cursor = page.next(out.cursor);
        if page.changes.is_empty() || out.cursor >= page.last {
            return Ok(out);
        }
        if out.scanned >= MAX_SCAN {
            out.more = true;
            return Ok(out);
        }
    }
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
