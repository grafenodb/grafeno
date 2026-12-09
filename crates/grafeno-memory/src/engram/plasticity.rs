//! Plasticity (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase 2): engrams
//! change shape with use. Each remembers when each member was last used
//! with the group; members unused with it for a half-life leave it, and a
//! memory holds a bounded number of engrams, the weakest going first.

use std::collections::{BTreeMap, BTreeSet};

use grafeno::{HyperEdge, HyperEdgeId, NodeId, Props, Result, Timestamp, WriteTx};
use serde_json::{Map, Value};

use super::{Dynamics, ENGRAM, Engram, MEMBER, members_of};

/// The engram prop holding, per member, when it was last used with the
/// group (ISO time).
pub const MEMBER_LAST: &str = "member_last";

/// When each member was last used with the group: what the engram
/// recorded, else its last activation.
pub fn member_last(edge: &HyperEdge) -> BTreeMap<NodeId, Timestamp> {
    let fallback = edge
        .props
        .get("last_activation")
        .and_then(Value::as_str)
        .and_then(|text| Timestamp::parse(text).ok())
        .unwrap_or(edge.recorded_at);
    let recorded = edge.props.get(MEMBER_LAST).and_then(Value::as_object);
    members_of(edge)
        .into_iter()
        .map(|member| {
            let at = recorded
                .and_then(|map| map.get(&member.to_string()))
                .and_then(Value::as_str)
                .and_then(|text| Timestamp::parse(text).ok())
                .unwrap_or(fallback);
            (member, at)
        })
        .collect()
}

pub(super) fn encode(map: &BTreeMap<NodeId, Timestamp>) -> Value {
    let mut out = Map::new();
    for (member, at) in map {
        out.insert(member.to_string(), Value::from(at.iso()));
    }
    Value::Object(out)
}

/// Records that these members were used with the engram at `at`, then
/// lets the members unused with it for a half-life go (keeping the two
/// used last). Returns the members that left.
pub(super) fn use_members(
    tx: &mut WriteTx,
    ns: &str,
    id: HyperEdgeId,
    used: &[NodeId],
    at: Timestamp,
    half_life_secs: f64,
) -> Result<Vec<NodeId>> {
    let Some(edge) = tx.hyperedge(ns, id)? else {
        return Ok(Vec::new());
    };
    let mut last = member_last(&edge);
    for member in used {
        if let Some(when) = last.get_mut(member) {
            *when = at;
        }
    }
    let horizon = at.as_micros() - (half_life_secs * 1e6) as i64;
    let mut by_recency: Vec<(NodeId, Timestamp)> = last.iter().map(|(m, t)| (*m, *t)).collect();
    by_recency.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let gone: Vec<NodeId> = by_recency
        .iter()
        .skip(2)
        .filter(|(_, when)| when.as_micros() < horizon)
        .map(|(member, _)| *member)
        .collect();
    for member in &gone {
        last.remove(member);
    }
    if !gone.is_empty() {
        let mut participants: Vec<grafeno::Participant> = last
            .keys()
            .map(|&member| grafeno::Participant::with_role(member, MEMBER))
            .collect();
        participants.extend(
            edge.participants
                .iter()
                .filter(|p| p.role.as_deref() != Some(MEMBER))
                .cloned(),
        );
        tx.set_hyperedge_participants(ns, id, participants)?;
    }
    let mut props = Props::new();
    props.insert(MEMBER_LAST.into(), encode(&last));
    tx.set_hyperedge_props(ns, id, props)?;
    Ok(gone)
}

/// Keeps `node` in at most `max` engrams: beyond that, its weakest
/// engrams other than `keep` are deleted. Returns them.
pub(super) fn bound(
    tx: &mut WriteTx,
    ns: &str,
    node: NodeId,
    keep: HyperEdgeId,
    max: usize,
    at: Timestamp,
    dynamics: &Dynamics,
) -> Result<Vec<HyperEdgeId>> {
    if max == 0 {
        return Ok(Vec::new());
    }
    let mut engrams: Vec<Engram> = Vec::new();
    let ids: BTreeSet<HyperEdgeId> = tx
        .hyperedge_ids_of(ns, node, Some(ENGRAM))?
        .into_iter()
        .collect();
    for id in ids {
        if let Some(edge) = tx.hyperedge(ns, id)?
            && let Some(engram) = Engram::from_hyperedge(&edge, at, dynamics)
            && engram.members.contains(&node)
        {
            engrams.push(engram);
        }
    }
    if engrams.len() <= max {
        return Ok(Vec::new());
    }
    engrams.sort_by(|a, b| a.effective.total_cmp(&b.effective).then(a.id.cmp(&b.id)));
    let mut dropped = Vec::new();
    let excess = engrams.len() - max;
    for engram in engrams.iter().filter(|e| e.id != keep).take(excess) {
        tx.delete_hyperedge(ns, engram.id)?;
        dropped.push(engram.id);
    }
    Ok(dropped)
}
