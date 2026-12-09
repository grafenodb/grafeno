//! Experience consolidation (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase
//! 3): the memories used in a task that finished and was checked become an
//! engram, with the task as its reason and its checkpoint beside it.

use std::collections::BTreeSet;

use grafeno::{NodeId, Result, Timestamp, WriteTx};

use super::{Dynamics, NewEngram, Origin, Written, create_engram};
use crate::recall::ARCHIVED;
use serde_json::Value;

/// State kind of what was used in a task: key `"{task}\u{1f}{memory}"`
/// (the task as [`crate::checkpoint::task_key`] writes it), value the
/// uses (u32, little-endian) and the last one (micros, i64).
pub const TASK_USES: &str = "engram-task";

/// The role of an experience's checkpoint among its participants.
pub const TASK_ROLE: &str = "task";

/// An experience's strength: above a stated engram's, since the task was
/// checked.
pub const EXPERIENCE_STRENGTH: f32 = 0.7;

/// Memories an experience holds at most, the most used first.
pub const EXPERIENCE_MEMBERS: usize = 12;

/// Prop of an experience engram: every task checked with its members.
pub const TASKS: &str = "tasks";

/// Prop of an engram that became an experience: the reason it was stated
/// with before.
pub const FORMER_REASON: &str = "former_reason";

const SEP: char = '\u{1f}';

fn prefix(task: &str) -> String {
    format!("{}{SEP}", crate::checkpoint::task_key(task))
}

/// Counts one use in `task` of each of these memories.
pub fn use_in_task(
    tx: &mut WriteTx,
    ns: &str,
    task: &str,
    used: &[NodeId],
    at: Timestamp,
) -> Result<()> {
    let prefix = prefix(task);
    if prefix.len() <= 1 {
        return Ok(());
    }
    let unique: BTreeSet<NodeId> = used.iter().copied().collect();
    for node in unique {
        let key = format!("{prefix}{node}");
        let count = tx
            .state(ns, TASK_USES, &key)?
            .as_deref()
            .and_then(|bytes| bytes.get(..4)?.try_into().ok())
            .map(u32::from_le_bytes)
            .unwrap_or(0)
            .saturating_add(1);
        let mut value = [0u8; 12];
        value[..4].copy_from_slice(&count.to_le_bytes());
        value[4..].copy_from_slice(&at.as_micros().to_le_bytes());
        tx.put_state(ns, TASK_USES, &key, &value)?;
    }
    Ok(())
}

/// The memories used in `task`, the most used first.
pub fn task_uses(tx: &WriteTx, ns: &str, task: &str) -> Result<Vec<(NodeId, u32)>> {
    let prefix = prefix(task);
    let mut out: Vec<(NodeId, u32)> = tx
        .state_entries(ns, TASK_USES, &prefix, usize::MAX)?
        .into_iter()
        .filter_map(|(key, value)| {
            let node = key
                .strip_prefix(&prefix)?
                .parse::<uuid::Uuid>()
                .ok()
                .map(NodeId::from)?;
            let count = u32::from_le_bytes(value.get(..4)?.try_into().ok()?);
            Some((node, count))
        })
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(out)
}

/// Forgets what was used in `task` (a failed or abandoned task forms
/// nothing). Returns how many memories it had.
pub fn forget_task(tx: &mut WriteTx, ns: &str, task: &str) -> Result<usize> {
    let keys: Vec<String> = tx
        .state_entries(ns, TASK_USES, &prefix(task), usize::MAX)?
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    for key in &keys {
        tx.delete_state(ns, TASK_USES, key)?;
    }
    Ok(keys.len())
}

/// Consolidates a task that finished and was checked: the memories used
/// in it (the most used first, up to [`EXPERIENCE_MEMBERS`]) and `extra`
/// form an engram with origin `experience`, strength
/// [`EXPERIENCE_STRENGTH`] and the task as its reason, with `checkpoint`
/// beside it in the role [`TASK_ROLE`]. The same members again strengthen
/// the engram. What was used in the task is then forgotten. `None` when
/// fewer than two memories qualify (archived memories and a palace's
/// structure do not).
pub fn consolidate_experience(
    tx: &mut WriteTx,
    ns: &str,
    task: &str,
    extra: &[NodeId],
    checkpoint: Option<NodeId>,
    at: Timestamp,
    dynamics: &Dynamics,
) -> Result<Option<Written>> {
    let mut members: Vec<NodeId> = Vec::new();
    let candidates: Vec<NodeId> = extra
        .iter()
        .copied()
        .chain(task_uses(tx, ns, task)?.into_iter().map(|(node, _)| node))
        .collect();
    for node in candidates {
        let node = super::current_of(tx, ns, node, at)?;
        if members.len() >= EXPERIENCE_MEMBERS || members.contains(&node) {
            continue;
        }
        let usable = tx.node(ns, node)?.is_some_and(|found| {
            !found.has_label(ARCHIVED) && !crate::palace::is_structure(&found)
        });
        if usable {
            members.push(node);
        }
    }
    forget_task(tx, ns, task)?;
    if members.len() < 2 {
        return Ok(None);
    }
    let reason = task.split_whitespace().collect::<Vec<_>>().join(" ");
    let new = NewEngram {
        members,
        strength: EXPERIENCE_STRENGTH,
        origin: Origin::Experience,
        reason: Some(reason.clone()),
    };
    let mut written = create_engram(tx, ns, new, at, dynamics)?;
    // The same memories already made an engram (stated, learned, or the
    // experience of another task): it becomes this task's experience too,
    // so a checked task is never lost in one that was there.
    if !written.created {
        let edge = tx
            .hyperedge(ns, written.engram.id)?
            .ok_or(grafeno::Error::HyperEdgeNotFound(written.engram.id))?;
        let mut tasks: Vec<Value> = match edge.props.get(TASKS) {
            Some(Value::Array(tasks)) => tasks.clone(),
            _ => written
                .engram
                .reason
                .iter()
                .filter(|_| written.engram.origin == Origin::Experience)
                .map(|task| Value::from(task.clone()))
                .collect(),
        };
        if !tasks
            .iter()
            .any(|known| known.as_str() == Some(reason.as_str()))
        {
            tasks.push(Value::from(reason.clone()));
        }
        let mut props = grafeno::Props::new();
        if written.engram.origin != Origin::Experience {
            props.insert("origin".into(), Value::from(Origin::Experience.as_str()));
            if let Some(former) = &written.engram.reason {
                props.insert(FORMER_REASON.into(), Value::from(former.clone()));
            }
        }
        props.insert("reason".into(), Value::from(reason.clone()));
        props.insert(TASKS.into(), Value::Array(tasks));
        if written.engram.strength < EXPERIENCE_STRENGTH {
            props.insert(
                "strength".into(),
                Value::from(f64::from(EXPERIENCE_STRENGTH)),
            );
            written.engram.strength = EXPERIENCE_STRENGTH;
            written.engram.effective = written.engram.effective.max(EXPERIENCE_STRENGTH);
        }
        tx.set_hyperedge_props(ns, written.engram.id, props)?;
        written.engram.origin = Origin::Experience;
        written.engram.reason = Some(reason.clone());
    }
    if let Some(checkpoint) = checkpoint
        && tx.node(ns, checkpoint)?.is_some()
    {
        let edge = tx
            .hyperedge(ns, written.engram.id)?
            .ok_or(grafeno::Error::HyperEdgeNotFound(written.engram.id))?;
        let mut participants: Vec<grafeno::Participant> = edge
            .participants
            .iter()
            .filter(|p| p.role.as_deref() != Some(TASK_ROLE))
            .cloned()
            .collect();
        participants.push(grafeno::Participant::with_role(checkpoint, TASK_ROLE));
        tx.set_hyperedge_participants(ns, written.engram.id, participants)?;
    }
    Ok(Some(written))
}
