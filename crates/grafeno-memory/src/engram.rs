//! Engrams: groups of memories used together (`docs/roadmap/ENGRAMS.md`).
//!
//! An engram is a hyperedge with the label [`ENGRAM`], its members as
//! participants in the role [`MEMBER`], and a strength that grows each time
//! it is activated and halves every `half_life_secs` it is not. The decay is
//! computed at read time, as recency is for memories, so forgetting costs no
//! writes. [`engrams_of`] gives a node's engrams, strongest first;
//! [`complete`] brings back the rest of the engrams a few nodes share
//! (completion from part of a pattern); [`weak_engrams`] and [`dissolve`]
//! clear the ones that faded.
//!
//! No model runs here: counting, decay and index reads only. Recall does not
//! follow engrams yet (phase 2 of the roadmap).

use std::collections::{BTreeSet, HashMap};

use grafeno::{
    Error, HyperEdge, HyperEdgeFilter, HyperEdgeId, NewHyperEdge, NodeId, Props, ReadTx, Result,
    Timestamp, WriteTx,
};
use serde::Serialize;
use serde_json::Value;

use crate::recall::ARCHIVED;

/// The hyperedge label of an engram.
pub const ENGRAM: &str = "Engram";
/// The role of an engram's members.
pub const MEMBER: &str = "member";
/// The strength of an engram an agent states (0 to 1).
pub const STATED_STRENGTH: f32 = 0.5;

const DAY_SECS: f64 = 86_400.0;

/// How an engram came to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Learned from memories used together.
    Coactivation,
    /// An agent said the memories belong together.
    Stated,
    /// Offered from a consolidation group.
    Consolidation,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Coactivation => "coactivation",
            Origin::Stated => "stated",
            Origin::Consolidation => "consolidation",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "coactivation" => Some(Origin::Coactivation),
            "stated" => Some(Origin::Stated),
            "consolidation" => Some(Origin::Consolidation),
            _ => None,
        }
    }
}

/// How strength grows and fades.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dynamics {
    /// Strength halves every this many seconds without an activation.
    pub half_life_secs: f64,
    /// Share of what is missing to 1 that an activation adds:
    /// `strength ← effective + rate × (1 − effective)`.
    pub rate: f32,
}

impl Default for Dynamics {
    fn default() -> Self {
        Self {
            half_life_secs: 30.0 * DAY_SECS,
            rate: 0.2,
        }
    }
}

impl Dynamics {
    /// `strength` at `last`, decayed until `now`.
    pub fn effective(&self, strength: f32, last: Timestamp, now: Timestamp) -> f32 {
        let age = (now.as_micros() - last.as_micros()).max(0) as f64 / 1e6;
        (f64::from(strength) * 0.5f64.powf(age / self.half_life_secs.max(1.0))) as f32
    }

    /// The strength after one activation, from the effective one.
    pub fn reinforced(&self, effective: f32) -> f32 {
        (effective + self.rate * (1.0 - effective)).clamp(0.0, 1.0)
    }
}

/// An engram as read, with its strength decayed to the time of the read.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Engram {
    pub id: HyperEdgeId,
    /// Sorted, without duplicates.
    pub members: Vec<NodeId>,
    /// The strength at `last_activation` (0 to 1).
    pub strength: f32,
    /// `strength` decayed until the read.
    pub effective: f32,
    pub activations: u32,
    pub last_activation: Timestamp,
    pub origin: Origin,
    /// Why an agent stated it, when it said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Engram {
    /// The engram a hyperedge holds, or `None` when it is not one.
    pub fn from_hyperedge(edge: &HyperEdge, now: Timestamp, dynamics: &Dynamics) -> Option<Self> {
        if edge.label != ENGRAM || edge.expired_at.is_some() {
            return None;
        }
        let strength = edge.props.get("strength")?.as_f64()? as f32;
        let last_activation = edge
            .props
            .get("last_activation")
            .and_then(Value::as_str)
            .and_then(|text| Timestamp::parse(text).ok())
            .unwrap_or(edge.recorded_at);
        let members: BTreeSet<NodeId> = edge
            .participants
            .iter()
            .filter(|p| p.role.as_deref() == Some(MEMBER))
            .map(|p| p.node)
            .collect();
        Some(Self {
            id: edge.id,
            members: members.into_iter().collect(),
            strength,
            effective: dynamics.effective(strength, last_activation, now),
            activations: edge
                .props
                .get("activations")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            last_activation,
            origin: edge
                .props
                .get("origin")
                .and_then(Value::as_str)
                .and_then(Origin::parse)
                .unwrap_or(Origin::Stated),
            reason: edge
                .props
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }
}

/// An engram to write.
#[derive(Clone, Debug)]
pub struct NewEngram {
    pub members: Vec<NodeId>,
    pub strength: f32,
    pub origin: Origin,
    pub reason: Option<String>,
}

impl NewEngram {
    /// An engram an agent states, at [`STATED_STRENGTH`].
    pub fn stated(members: impl Into<Vec<NodeId>>) -> Self {
        Self {
            members: members.into(),
            strength: STATED_STRENGTH,
            origin: Origin::Stated,
            reason: None,
        }
    }

    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn strength(mut self, strength: f32) -> Self {
        self.strength = strength;
        self
    }

    pub fn origin(mut self, origin: Origin) -> Self {
        self.origin = origin;
        self
    }
}

/// What writing an engram did.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Written {
    pub engram: Engram,
    /// `false` when an engram with exactly these members existed and was
    /// activated instead.
    pub created: bool,
}

fn members_of(edge: &HyperEdge) -> BTreeSet<NodeId> {
    edge.participants
        .iter()
        .filter(|p| p.role.as_deref() == Some(MEMBER))
        .map(|p| p.node)
        .collect()
}

/// Writes an engram, or activates the one with exactly these members.
/// Members must be at least two distinct nodes of `ns` that exist.
pub fn create_engram(
    tx: &mut WriteTx,
    ns: &str,
    new: NewEngram,
    at: Timestamp,
    dynamics: &Dynamics,
) -> Result<Written> {
    let members: BTreeSet<NodeId> = new.members.iter().copied().collect();
    if members.len() < 2 {
        return Err(Error::Invalid(
            "an engram needs at least two distinct members".into(),
        ));
    }
    if !(0.0..=1.0).contains(&new.strength) || new.strength.is_nan() {
        return Err(Error::Invalid("strength goes from 0 to 1".into()));
    }
    let first = *members.iter().next().unwrap();
    for id in tx.hyperedge_ids_of(ns, first, Some(ENGRAM))? {
        if let Some(edge) = tx.hyperedge(ns, id)?
            && edge.expired_at.is_none()
            && members_of(&edge) == members
        {
            return Ok(Written {
                engram: activate(tx, ns, id, at, dynamics)?,
                created: false,
            });
        }
    }
    let mut edge = NewHyperEdge::new(ENGRAM)
        .prop("strength", f64::from(new.strength))
        .prop("activations", 1)
        .prop("last_activation", at.iso())
        .prop("origin", new.origin.as_str());
    if let Some(reason) = new.reason {
        edge = edge.prop("reason", reason);
    }
    for member in members {
        edge = edge.member(member, MEMBER);
    }
    let id = tx.create_hyperedge(ns, edge)?;
    let edge = tx
        .hyperedge(ns, id)?
        .ok_or_else(|| Error::Storage(format!("engram {id} was not written")))?;
    Ok(Written {
        engram: Engram::from_hyperedge(&edge, at, dynamics).expect("an engram"),
        created: true,
    })
}

/// Activates an engram at `at`: its strength moves toward 1 from its
/// effective strength, and its activations count one more.
pub fn activate(
    tx: &mut WriteTx,
    ns: &str,
    id: HyperEdgeId,
    at: Timestamp,
    dynamics: &Dynamics,
) -> Result<Engram> {
    let edge = tx.hyperedge(ns, id)?.ok_or(Error::HyperEdgeNotFound(id))?;
    let engram = Engram::from_hyperedge(&edge, at, dynamics)
        .ok_or_else(|| Error::Invalid(format!("hyperedge {id} is not an engram")))?;
    let strength = dynamics.reinforced(engram.effective);
    let mut props = Props::new();
    props.insert("strength".into(), Value::from(f64::from(strength)));
    props.insert(
        "activations".into(),
        Value::from(engram.activations.saturating_add(1)),
    );
    props.insert("last_activation".into(), Value::from(at.iso()));
    tx.set_hyperedge_props(ns, id, props)?;
    Ok(Engram {
        strength,
        effective: strength,
        activations: engram.activations.saturating_add(1),
        last_activation: at,
        ..engram
    })
}

/// The engram `id`, if it is one and the reader sees it.
pub fn engram(
    read: &ReadTx,
    ns: &str,
    id: HyperEdgeId,
    now: Timestamp,
    dynamics: &Dynamics,
) -> Result<Option<Engram>> {
    Ok(read
        .hyperedge(ns, id)?
        .and_then(|edge| Engram::from_hyperedge(&edge, now, dynamics)))
}

/// The engrams `node` is a member of, strongest (effective) first.
pub fn engrams_of(
    read: &ReadTx,
    ns: &str,
    node: NodeId,
    now: Timestamp,
    dynamics: &Dynamics,
) -> Result<Vec<Engram>> {
    let mut out = Vec::new();
    for id in read.hyperedge_ids_of(ns, node, Some(ENGRAM))? {
        if let Some(engram) = engram(read, ns, id, now, dynamics)?
            && engram.members.contains(&node)
        {
            out.push(engram);
        }
    }
    out.sort_by(|a, b| b.effective.total_cmp(&a.effective).then(a.id.cmp(&b.id)));
    Ok(out)
}

/// What [`complete`] considers.
#[derive(Clone, Debug)]
pub struct CompleteOptions {
    pub now: Timestamp,
    pub dynamics: Dynamics,
    /// Engrams weaker than this (effective) are not followed.
    pub min_strength: f32,
    pub limit: usize,
}

impl Default for CompleteOptions {
    fn default() -> Self {
        Self {
            now: Timestamp::now(),
            dynamics: Dynamics::default(),
            min_strength: 0.0,
            limit: 20,
        }
    }
}

/// A node [`complete`] brought back.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Completed {
    pub node: NodeId,
    /// The sum, over the engrams that hold it, of how many cue nodes each
    /// holds times its effective strength.
    pub score: f32,
    /// The engrams that brought it, strongest first.
    pub engrams: Vec<HyperEdgeId>,
}

/// Completion from part of a pattern: the other members of the engrams the
/// `cue` nodes are in, ranked by how many cue nodes each engram holds times
/// its strength. Archived members and members the reader cannot see are
/// left out.
pub fn complete(
    read: &ReadTx,
    ns: &str,
    cue: &[NodeId],
    options: &CompleteOptions,
) -> Result<Vec<Completed>> {
    let cue: BTreeSet<NodeId> = cue.iter().copied().collect();
    let mut engrams: HashMap<HyperEdgeId, Engram> = HashMap::new();
    for &node in &cue {
        for engram in engrams_of(read, ns, node, options.now, &options.dynamics)? {
            if engram.effective >= options.min_strength {
                engrams.entry(engram.id).or_insert(engram);
            }
        }
    }
    let mut ordered: Vec<&Engram> = engrams.values().collect();
    ordered.sort_by(|a, b| b.effective.total_cmp(&a.effective).then(a.id.cmp(&b.id)));
    let mut found: HashMap<NodeId, Completed> = HashMap::new();
    let mut usable: HashMap<NodeId, bool> = HashMap::new();
    for engram in ordered {
        let held = engram.members.iter().filter(|m| cue.contains(m)).count();
        let weight = held as f32 * engram.effective;
        for &member in &engram.members {
            if cue.contains(&member) {
                continue;
            }
            let ok = match usable.get(&member) {
                Some(ok) => *ok,
                None => {
                    let ok = read
                        .node(ns, member)?
                        .is_some_and(|node| !node.has_label(ARCHIVED));
                    usable.insert(member, ok);
                    ok
                }
            };
            if !ok {
                continue;
            }
            let entry = found.entry(member).or_insert(Completed {
                node: member,
                score: 0.0,
                engrams: Vec::new(),
            });
            entry.score += weight;
            entry.engrams.push(engram.id);
        }
    }
    let mut out: Vec<Completed> = found.into_values().collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.node.cmp(&b.node)));
    out.truncate(options.limit);
    Ok(out)
}

/// What [`weak_engrams`] looks for.
#[derive(Clone, Debug)]
pub struct WeakOptions {
    pub now: Timestamp,
    pub dynamics: Dynamics,
    /// Engrams whose effective strength is below this are weak.
    pub threshold: f32,
    pub limit: usize,
}

impl Default for WeakOptions {
    fn default() -> Self {
        Self {
            now: Timestamp::now(),
            dynamics: Dynamics::default(),
            threshold: 0.05,
            limit: 100,
        }
    }
}

/// Why an engram is weak.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Weakness {
    /// Its effective strength fell below the threshold.
    Faded,
    /// Fewer than two of its members are live (not archived).
    FewMembers,
}

/// A weak engram.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WeakEngram {
    pub engram: Engram,
    pub weakness: Weakness,
}

/// Engrams that faded below the threshold or kept fewer than two live
/// members, weakest first. Nothing is deleted: pass their ids to
/// [`dissolve`].
pub fn weak_engrams(read: &ReadTx, ns: &str, options: &WeakOptions) -> Result<Vec<WeakEngram>> {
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
            let Some(engram) = Engram::from_hyperedge(edge, options.now, &options.dynamics) else {
                continue;
            };
            let mut live = 0;
            for &member in &engram.members {
                if read
                    .node(ns, member)?
                    .is_some_and(|node| !node.has_label(ARCHIVED))
                {
                    live += 1;
                }
            }
            let weakness = if live < 2 {
                Weakness::FewMembers
            } else if engram.effective < options.threshold {
                Weakness::Faded
            } else {
                continue;
            };
            out.push(WeakEngram { engram, weakness });
        }
    }
    out.sort_by(|a, b| {
        a.engram
            .effective
            .total_cmp(&b.engram.effective)
            .then(a.engram.id.cmp(&b.engram.id))
    });
    out.truncate(options.limit);
    Ok(out)
}

/// Deletes these engrams; ids that are not engrams are left alone. Returns
/// how many were deleted.
pub fn dissolve(tx: &mut WriteTx, ns: &str, ids: &[HyperEdgeId]) -> Result<usize> {
    let mut dissolved = 0;
    for &id in ids {
        if let Some(edge) = tx.hyperedge(ns, id)?
            && edge.label == ENGRAM
        {
            tx.delete_hyperedge(ns, id)?;
            dissolved += 1;
        }
    }
    Ok(dissolved)
}
