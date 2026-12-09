//! Unified context (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase 5): what
//! surrounds a room's memories, for `enter` to pack with them into one
//! budget: decisions, experiences, and the memories used with them from
//! other rooms.

use std::collections::{BTreeSet, HashSet};

use grafeno::{Direction, EdgeFilter, HyperEdgeId, Node, NodeId, ReadTx, Result, Timestamp};
use serde::Serialize;

use super::ARCHIVED;
use crate::EngramRecall;
use crate::engram::{Origin, TASK_ROLE};

/// The label of a decision memory.
pub const DECISION: &str = "Decision";

/// An experience around a room: a checked task and what it used.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExperienceNote {
    pub engram: HyperEdgeId,
    /// The task, as its reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    pub strength: f32,
    pub members: Vec<NodeId>,
    /// Its checkpoint, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<NodeId>,
}

/// What surrounds a room's memories.
#[derive(Clone, Debug, Default)]
pub(super) struct Around {
    /// Decisions, newest first: (node, already in the room).
    pub decisions: Vec<(Node, bool)>,
    pub experiences: Vec<ExperienceNote>,
    /// Members of the room memories' engrams outside the room, strongest
    /// engram first, with that strength.
    pub associated: Vec<(Node, f32)>,
}

fn usable(node: &Node) -> bool {
    !node.has_label(ARCHIVED) && !super::is_structure(node)
}

/// Decisions among the room's memories or one relation or engram away,
/// experiences that hold a room memory, and the memories used with them
/// from elsewhere; up to `decisions`, `experiences` and `associated`.
pub(super) fn around(
    read: &ReadTx,
    ns: &str,
    room: &[Node],
    decisions: usize,
    experiences: usize,
    associated: usize,
    engrams: &EngramRecall,
) -> Result<Around> {
    let now = Timestamp::now();
    let inside: HashSet<NodeId> = room.iter().map(|node| node.id).collect();
    let mut out = Around::default();
    // The engrams of the room's memories, strongest first, each once.
    let mut seen: BTreeSet<HyperEdgeId> = BTreeSet::new();
    let mut held: Vec<crate::engram::Engram> = Vec::new();
    for memory in room {
        for engram in crate::engram::engrams_of(read, ns, memory.id, now, &engrams.dynamics)? {
            if engram.effective >= engrams.min_strength && seen.insert(engram.id) {
                held.push(engram);
            }
        }
    }
    held.sort_by(|a, b| b.effective.total_cmp(&a.effective).then(a.id.cmp(&b.id)));

    if experiences > 0 {
        for engram in held.iter().filter(|e| e.origin == Origin::Experience) {
            if out.experiences.len() >= experiences {
                break;
            }
            let checkpoint = read.hyperedge(ns, engram.id)?.and_then(|edge| {
                edge.participants
                    .iter()
                    .find(|p| p.role.as_deref() == Some(TASK_ROLE))
                    .map(|p| p.node)
            });
            out.experiences.push(ExperienceNote {
                engram: engram.id,
                task: engram.reason.clone(),
                strength: (engram.effective * 100.0).round() / 100.0,
                members: engram.members.clone(),
                checkpoint,
            });
        }
    }

    if associated > 0 {
        let mut taken: HashSet<NodeId> = HashSet::new();
        'engrams: for engram in &held {
            for &member in &engram.members {
                if out.associated.len() >= associated {
                    break 'engrams;
                }
                if inside.contains(&member) || !taken.insert(member) {
                    continue;
                }
                if let Some(node) = read.node(ns, member)?
                    && usable(&node)
                {
                    out.associated.push((node, engram.effective));
                }
            }
        }
    }

    if decisions > 0 {
        let mut found: Vec<(Node, bool)> = room
            .iter()
            .filter(|node| node.has_label(DECISION))
            .map(|node| (node.clone(), true))
            .collect();
        let mut taken: HashSet<NodeId> = found.iter().map(|(node, _)| node.id).collect();
        let mut near: Vec<NodeId> = Vec::new();
        for memory in room {
            for (_, other) in read.neighbor_ids(
                ns,
                memory.id,
                Direction::Both,
                &EdgeFilter::any().valid_at(now),
            )? {
                near.push(other);
            }
        }
        for engram in &held {
            near.extend(engram.members.iter().copied());
        }
        for id in near {
            if inside.contains(&id) || !taken.insert(id) {
                continue;
            }
            if let Some(node) = read.node(ns, id)?
                && node.has_label(DECISION)
                && usable(&node)
            {
                found.push((node, false));
            }
        }
        found.sort_by(|a, b| {
            b.0.updated_at
                .cmp(&a.0.updated_at)
                .then(a.0.id.cmp(&b.0.id))
        });
        found.truncate(decisions);
        out.decisions = found;
    }
    Ok(out)
}
