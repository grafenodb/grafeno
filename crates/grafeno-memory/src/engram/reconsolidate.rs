//! Reconsolidation (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase 1): when
//! what is known changes, the engrams that hold the memory change with it.
//! A memory replaced by a newer one gives it its place; one found obsolete
//! leaves; one found wrong leaves and halves its engrams' strength.

use std::collections::BTreeSet;

use grafeno::{HyperEdgeFilter, HyperEdgeId, NodeId, Props, ReadTx, Result, Timestamp, WriteTx};
use serde::Serialize;
use serde_json::Value;

use super::{ENGRAM, MEMBER, members_of};
use crate::recall::ARCHIVED;

/// How a member's knowledge changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    /// A newer memory replaces it (a current `supersedes` fact).
    Replaced { by: NodeId },
    /// Archived: no longer current.
    Obsolete,
    /// Found wrong (verdict `wrong`).
    Wrong,
}

/// One engram changed by reconsolidation.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Reconsolidated {
    pub engram: HyperEdgeId,
    pub node: NodeId,
    pub change: Change,
    /// Left with fewer than two members, it was deleted.
    pub dissolved: bool,
}

/// Updates the engrams holding `node` after its knowledge changed, in the
/// caller's write: a replaced member gives its place to the newer memory
/// (or leaves, when that one is a member already), an obsolete one leaves,
/// a wrong one leaves and halves the engram's strength. An engram left with
/// fewer than two members is deleted. Others participants (an experience's
/// checkpoint) stay.
pub fn reconsolidate(
    tx: &mut WriteTx,
    ns: &str,
    node: NodeId,
    change: Change,
    at: Timestamp,
) -> Result<Vec<Reconsolidated>> {
    if let Change::Replaced { by } = change {
        let usable = tx.node(ns, by)?.is_some_and(|newer| {
            !newer.has_label(ARCHIVED) && !crate::palace::is_structure(&newer)
        });
        if by == node || !usable {
            return reconsolidate(tx, ns, node, Change::Obsolete, at);
        }
    }
    let mut out = Vec::new();
    for id in tx.hyperedge_ids_of(ns, node, Some(ENGRAM))? {
        let Some(edge) = tx.hyperedge(ns, id)? else {
            continue;
        };
        if edge.expired_at.is_some() {
            continue;
        }
        let mut members: BTreeSet<NodeId> = members_of(&edge);
        if !members.remove(&node) {
            continue;
        }
        if let Change::Replaced { by } = change {
            members.insert(by);
        }
        let dissolved = members.len() < 2;
        if dissolved {
            tx.delete_hyperedge(ns, id)?;
        } else {
            let mut participants: Vec<grafeno::Participant> = members
                .iter()
                .map(|&member| grafeno::Participant::with_role(member, MEMBER))
                .collect();
            participants.extend(
                edge.participants
                    .iter()
                    .filter(|p| p.role.as_deref() != Some(MEMBER))
                    .cloned(),
            );
            tx.set_hyperedge_participants(ns, id, participants)?;
            let mut props = Props::new();
            props.insert("reconsolidated".into(), Value::from(at.iso()));
            let mut last = super::member_last(&edge);
            last.remove(&node);
            if let Change::Replaced { by } = change {
                last.entry(by).or_insert(at);
            }
            props.insert(super::MEMBER_LAST.into(), super::plasticity::encode(&last));
            let count = edge
                .props
                .get("reconsolidations")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            props.insert("reconsolidations".into(), Value::from(count + 1));
            if change == Change::Wrong {
                let strength = edge
                    .props
                    .get("strength")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                props.insert("strength".into(), Value::from(strength * 0.5));
            }
            tx.set_hyperedge_props(ns, id, props)?;
        }
        out.push(Reconsolidated {
            engram: id,
            node,
            change,
            dissolved,
        });
    }
    Ok(out)
}

/// A member whose knowledge changed while it stayed in an engram (the
/// change went through no tool that reconsolidates).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stale {
    pub engram: HyperEdgeId,
    pub node: NodeId,
    pub change: Change,
}

/// Engrams with a member replaced, archived or found wrong, up to `limit`.
pub fn stale_engrams(read: &ReadTx, ns: &str, now: Timestamp, limit: usize) -> Result<Vec<Stale>> {
    let mut out = Vec::new();
    let mut after = None;
    let filter = HyperEdgeFilter::any();
    loop {
        let page = read.hyperedges_with_label(ns, ENGRAM, &filter, after, 500)?;
        let Some(last) = page.last() else {
            break;
        };
        after = Some(last.id);
        for edge in &page {
            if edge.expired_at.is_some() {
                continue;
            }
            for member in members_of(edge) {
                let Some(node) = read.node(ns, member)? else {
                    continue;
                };
                let wrong = node.props.get("feedback").and_then(Value::as_str) == Some("wrong");
                let change = if wrong {
                    Some(Change::Wrong)
                } else if let Some((by, _)) = crate::knowledge::replaced_by(read, ns, member, now)?
                    .into_iter()
                    .next()
                {
                    Some(Change::Replaced { by })
                } else if node.has_label(ARCHIVED) {
                    Some(Change::Obsolete)
                } else {
                    None
                };
                if let Some(change) = change {
                    out.push(Stale {
                        engram: edge.id,
                        node: member,
                        change,
                    });
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Reconsolidates what [`stale_engrams`] found, each memory once.
pub fn reconsolidate_stale(
    tx: &mut WriteTx,
    ns: &str,
    stale: &[Stale],
    at: Timestamp,
) -> Result<Vec<Reconsolidated>> {
    let mut done: BTreeSet<NodeId> = BTreeSet::new();
    let mut out = Vec::new();
    for item in stale {
        if done.insert(item.node) {
            out.extend(reconsolidate(tx, ns, item.node, item.change, at)?);
        }
    }
    Ok(out)
}

/// After a fact is recorded: a current `supersedes` fact reconsolidates the
/// engrams of the memory it replaces (the newer memory takes its place).
/// Other facts change nothing.
pub fn after_fact(
    tx: &mut WriteTx,
    ns: &str,
    edge: &grafeno::NewEdge,
    at: Timestamp,
) -> Result<Vec<Reconsolidated>> {
    let current =
        edge.valid_from.is_none_or(|from| from <= at) && edge.valid_to.is_none_or(|to| to > at);
    if edge.label != crate::knowledge::SUPERSEDES || !current {
        return Ok(Vec::new());
    }
    reconsolidate(tx, ns, edge.to, Change::Replaced { by: edge.from }, at)
}
