//! Associative navigation (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase
//! 4): from a room, the rooms its memories were used with, through
//! engrams, and the memories that bridge them.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use grafeno::{HyperEdgeId, NodeId, ReadTx, Result, Timestamp};
use serde::Serialize;

use super::{ARCHIVED, ROOM, anchored, anchors_of, doors_of, expect, loci_under, name_of};
use crate::EngramRecall;

/// Two memories an engram joins across rooms.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Bridge {
    /// The memory in the room asked about.
    pub here: NodeId,
    pub here_name: String,
    /// The memory elsewhere.
    pub there: NodeId,
    pub there_name: String,
    pub engram: HyperEdgeId,
    /// The engram's strength now.
    pub strength: f32,
}

/// A room the room's memories were used with.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Association {
    pub room: NodeId,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub palace: Option<NodeId>,
    /// The strengths of the distinct engrams that join the two rooms,
    /// added up.
    pub strength: f32,
    /// A door already joins the two rooms.
    pub door: bool,
    /// The strongest bridges first.
    pub bridges: Vec<Bridge>,
}

/// Where a room's memories lead through engrams.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Associations {
    pub room: NodeId,
    /// The rooms reached, strongest first.
    pub rooms: Vec<Association>,
    /// Members anchored nowhere: candidates to anchor.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unplaced: Vec<Bridge>,
}

/// The memories anchored in a room, archived ones left out.
pub(super) fn room_memories(read: &ReadTx, ns: &str, room: NodeId) -> Result<Vec<NodeId>> {
    let node = expect(read, ns, room, ROOM)?;
    let mut seen = BTreeSet::new();
    for locus in loci_under(read, ns, &node)? {
        for (_, memory) in anchored(read, ns, locus)? {
            if !memory.has_label(ARCHIVED) {
                seen.insert(memory.id);
            }
        }
    }
    Ok(seen.into_iter().collect())
}

/// The rooms a room's memories share engrams with (of `engrams.min_strength`
/// or more), strongest first, up to `limit`, each with up to `bridges`
/// bridges; and the members anchored nowhere.
pub fn associations(
    read: &ReadTx,
    ns: &str,
    room: NodeId,
    engrams: &EngramRecall,
    limit: usize,
    bridges: usize,
) -> Result<Associations> {
    let now = Timestamp::now();
    let here = room_memories(read, ns, room)?;
    let here_set: HashSet<NodeId> = here.iter().copied().collect();
    // Per room: bridges, and the engrams counted once.
    let mut by_room: BTreeMap<NodeId, (Vec<Bridge>, BTreeMap<HyperEdgeId, f32>)> = BTreeMap::new();
    let mut unplaced: Vec<Bridge> = Vec::new();
    let mut names: BTreeMap<NodeId, String> = BTreeMap::new();
    let mut name = |id: NodeId| -> Result<String> {
        if let Some(found) = names.get(&id) {
            return Ok(found.clone());
        }
        let found = read.node(ns, id)?.map(|n| name_of(&n)).unwrap_or_default();
        names.insert(id, found.clone());
        Ok(found)
    };
    for &memory in &here {
        for engram in crate::engram::engrams_of(read, ns, memory, now, &engrams.dynamics)? {
            if engram.effective < engrams.min_strength {
                continue;
            }
            for &member in &engram.members {
                if member == memory || here_set.contains(&member) {
                    continue;
                }
                let Some(node) = read.node(ns, member)? else {
                    continue;
                };
                if node.has_label(ARCHIVED) {
                    continue;
                }
                let bridge = Bridge {
                    here: memory,
                    here_name: name(memory)?,
                    there: member,
                    there_name: name(member)?,
                    engram: engram.id,
                    strength: engram.effective,
                };
                let places = anchors_of(read, ns, member)?;
                let rooms: BTreeSet<NodeId> = places
                    .iter()
                    .filter_map(|place| place.room)
                    .filter(|other| *other != room)
                    .collect();
                if places.is_empty() {
                    if !unplaced.iter().any(|b| b.there == member) {
                        unplaced.push(bridge);
                    }
                    continue;
                }
                for other in rooms {
                    let entry = by_room.entry(other).or_default();
                    entry.1.insert(engram.id, engram.effective);
                    entry.0.push(bridge.clone());
                }
            }
        }
    }
    let doors: HashSet<NodeId> = doors_of(read, ns, room)?
        .into_iter()
        .map(|(_, other)| other.id)
        .collect();
    let mut rooms: Vec<Association> = Vec::new();
    for (other, (mut found, engrams)) in by_room {
        let node = read.node(ns, other)?;
        let palace = super::parent(read, ns, other, super::HAS_ROOM, super::PALACE)?;
        found.sort_by(|a, b| {
            b.strength
                .total_cmp(&a.strength)
                .then(a.there.cmp(&b.there))
        });
        found.dedup_by(|a, b| a.here == b.here && a.there == b.there);
        found.truncate(bridges);
        rooms.push(Association {
            room: other,
            name: node.as_ref().map(name_of).unwrap_or_default(),
            palace: palace.map(|p| p.id),
            strength: engrams.values().sum(),
            door: doors.contains(&other)
                || doors_of(read, ns, other)?.iter().any(|(_, r)| r.id == room),
            bridges: found,
        });
    }
    rooms.sort_by(|a, b| b.strength.total_cmp(&a.strength).then(a.room.cmp(&b.room)));
    rooms.truncate(limit);
    unplaced.sort_by(|a, b| {
        b.strength
            .total_cmp(&a.strength)
            .then(a.there.cmp(&b.there))
    });
    unplaced.truncate(bridges);
    Ok(Associations {
        room,
        rooms,
        unplaced,
    })
}
