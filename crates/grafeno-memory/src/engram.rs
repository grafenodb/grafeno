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
//! [`learn`] counts the memories an agent used together and forms, joins
//! or activates engrams from them; recall follows them with
//! [`crate::EngramRecall`]. No model runs here: counting, decay and index
//! reads only.

use std::collections::{BTreeSet, HashMap, HashSet};

use grafeno::{
    Error, HyperEdge, HyperEdgeFilter, HyperEdgeId, NewHyperEdge, NodeId, Props, ReadTx, Result,
    Timestamp, WriteTx,
};
use serde::Serialize;
use serde_json::Value;

use crate::recall::{ARCHIVED, Recalled, Signal};

mod experience;
mod plasticity;
pub use experience::{
    EXPERIENCE_MEMBERS, EXPERIENCE_STRENGTH, FORMER_REASON, TASK_ROLE, TASK_USES, TASKS,
    consolidate_experience, forget_task, task_uses, use_in_task,
};
mod reconsolidate;
pub use plasticity::{MEMBER_LAST, member_last};
pub use reconsolidate::{
    Change, Reconsolidated, Stale, after_fact, reconsolidate, reconsolidate_stale, stale_engrams,
};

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
    /// The memories used in a task that finished and was checked.
    Experience,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Coactivation => "coactivation",
            Origin::Stated => "stated",
            Origin::Consolidation => "consolidation",
            Origin::Experience => "experience",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "coactivation" => Some(Origin::Coactivation),
            "stated" => Some(Origin::Stated),
            "consolidation" => Some(Origin::Consolidation),
            "experience" => Some(Origin::Experience),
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
            half_life_secs: 90.0 * DAY_SECS,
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
    for &member in &members {
        match tx.node(ns, member)? {
            None => return Err(Error::NodeNotFound(member)),
            Some(node) if crate::palace::is_structure(&node) => {
                return Err(Error::Invalid(
                    "a palace's rooms and loci arrange memories and are not members of an engram"
                        .into(),
                ));
            }
            Some(_) => {}
        }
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
    let last: std::collections::BTreeMap<NodeId, Timestamp> =
        members.iter().map(|&member| (member, at)).collect();
    edge = edge.prop(MEMBER_LAST, plasticity::encode(&last));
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

/// The memory that stands for `id` at `at`: the one that replaces it (a
/// `supersedes` fact that holds then, followed while the replacing memory
/// is itself replaced), or `id` itself. Archived and palace nodes do not
/// replace anything here.
pub fn current_of(tx: &WriteTx, ns: &str, id: NodeId, at: Timestamp) -> Result<NodeId> {
    let replaces = grafeno::EdgeFilter::any()
        .label(crate::knowledge::SUPERSEDES)
        .valid_at(at);
    let mut now = id;
    let mut seen: HashSet<NodeId> = HashSet::from([id]);
    for _ in 0..8 {
        let mut next: Option<NodeId> = None;
        for (_, newer) in tx.neighbor_ids(ns, now, grafeno::Direction::In, &replaces)? {
            if seen.contains(&newer) || next.is_some_and(|found| found <= newer) {
                continue;
            }
            if tx.node(ns, newer)?.is_some_and(|node| {
                !node.has_label(ARCHIVED) && !crate::palace::is_structure(&node)
            }) {
                next = Some(newer);
            }
        }
        let Some(newer) = next else {
            break;
        };
        seen.insert(newer);
        now = newer;
    }
    Ok(now)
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

/// The state kind that holds co-activation counts, one entry per pair.
pub const PAIRS: &str = "engram-pairs";

/// How engrams are learned from memories used together.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LearnOptions {
    /// Sets of more memories than this are not counted: they say little
    /// about which of them belong together.
    pub window: usize,
    /// Times a pair must be used together, each within a half-life of the
    /// last, to form an engram.
    pub form_after: u32,
    pub dynamics: Dynamics,
    /// Engrams a memory holds at most: learning one more deletes its
    /// weakest (0 for no bound).
    pub max_per_memory: usize,
}

impl Default for LearnOptions {
    fn default() -> Self {
        Self {
            window: 8,
            form_after: 4,
            dynamics: Dynamics::default(),
            max_per_memory: 12,
        }
    }
}

/// What [`learn`] did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Learned {
    /// Pairs counted.
    pub pairs: usize,
    /// Engrams that held two or more of the memories, activated.
    pub activated: Vec<HyperEdgeId>,
    /// Engrams formed.
    pub formed: Vec<HyperEdgeId>,
    /// Engrams a memory joined.
    pub joined: Vec<HyperEdgeId>,
    /// The set was larger than the window (or smaller than two) and was
    /// not counted.
    pub skipped: bool,
    /// Memories recall brought back only through an engram, not marked
    /// useful since: they did not strengthen that engram, nor count as used
    /// with its members ([`mark_brought`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_back: Vec<NodeId>,
    /// Members that left an engram, unused with it for a half-life.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pruned: Vec<(HyperEdgeId, NodeId)>,
    /// Engrams deleted because a memory held more than `max_per_memory`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub displaced: Vec<HyperEdgeId>,
}

/// A pair's count and when it was last used together.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pair {
    count: u32,
    last: Timestamp,
}

fn pair_key(a: NodeId, b: NodeId) -> String {
    let (low, high) = if a < b { (a, b) } else { (b, a) };
    format!("{low}:{high}")
}

fn decode_pair(bytes: &[u8]) -> Option<Pair> {
    let count = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    let last = i64::from_le_bytes(bytes.get(4..12)?.try_into().ok()?);
    Some(Pair {
        count,
        last: Timestamp::from_micros(last),
    })
}

fn encode_pair(pair: Pair) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&pair.count.to_le_bytes());
    out[4..].copy_from_slice(&pair.last.as_micros().to_le_bytes());
    out
}

/// A pair's count as of `now`: a pair not used together for a half-life
/// starts over.
fn pair_count(
    tx: &WriteTx,
    ns: &str,
    a: NodeId,
    b: NodeId,
    now: Timestamp,
    half_life_secs: f64,
) -> Result<u32> {
    Ok(tx
        .state(ns, PAIRS, &pair_key(a, b))?
        .as_deref()
        .and_then(decode_pair)
        .filter(|pair| fresh(pair.last, now, half_life_secs))
        .map_or(0, |pair| pair.count))
}

fn fresh(last: Timestamp, now: Timestamp, half_life_secs: f64) -> bool {
    (now.as_micros() - last.as_micros()) as f64 / 1e6 <= half_life_secs
}

/// Learns from memories an agent used together (touched together, or said
/// helped in one task), in the caller's transaction:
///
/// 1. every engram holding two or more of them is activated;
/// 2. each pair of them counts one more use (a pair unused for a
///    half-life starts over);
/// 3. a pair used `form_after` times that no engram holds yet joins an
///    engram one of its two memories is in, when the other memory was used
///    that often with every member of it; otherwise it forms an engram of
///    its own, with the strength its uses would have given it.
///
/// Memories that do not exist, or are archived, are left out. What recall
/// merely returned is not a use: phase 0 of the roadmap showed it forms the
/// wrong engrams.
pub fn learn(
    tx: &mut WriteTx,
    ns: &str,
    used: &[NodeId],
    at: Timestamp,
    options: &LearnOptions,
) -> Result<Learned> {
    let mut set: BTreeSet<NodeId> = BTreeSet::new();
    for &id in used {
        // A memory a newer one replaced counts as the newer one: an engram
        // is not to grow back around what is no longer current.
        let id = current_of(tx, ns, id, at)?;
        if tx
            .node(ns, id)?
            .is_some_and(|node| !node.has_label(ARCHIVED) && !crate::palace::is_structure(&node))
        {
            set.insert(id);
        }
    }
    let mut learned = Learned::default();
    if set.len() < 2 || set.len() > options.window {
        learned.skipped = true;
        return Ok(learned);
    }
    let set: Vec<NodeId> = set.into_iter().collect();
    let half_life = options.dynamics.half_life_secs;

    // 0. Memories recall brought back only through an engram, and not
    // marked useful since, count for nothing toward that engram: otherwise
    // a wrong engram would strengthen itself each time it is followed.
    let mut unconfirmed: HashMap<NodeId, HashSet<HyperEdgeId>> = HashMap::new();
    let mut blocked: HashSet<(NodeId, NodeId)> = HashSet::new();
    for &member in &set {
        for engram_id in brought_through(tx, ns, member, at)? {
            let Some(edge) = tx.hyperedge(ns, engram_id)? else {
                continue;
            };
            for other in members_of(&edge) {
                if other != member && set.contains(&other) {
                    blocked.insert((member.min(other), member.max(other)));
                }
            }
            unconfirmed.entry(member).or_default().insert(engram_id);
        }
    }
    learned.held_back = unconfirmed.keys().copied().collect();
    learned.held_back.sort();

    // 1. Engrams that hold two or more of the memories.
    let mut seen: BTreeSet<HyperEdgeId> = BTreeSet::new();
    for &id in &set {
        for engram_id in tx.hyperedge_ids_of(ns, id, Some(ENGRAM))? {
            if !seen.insert(engram_id) {
                continue;
            }
            let Some(edge) = tx.hyperedge(ns, engram_id)? else {
                continue;
            };
            if edge.expired_at.is_some() {
                continue;
            }
            let counting: Vec<NodeId> = members_of(&edge)
                .into_iter()
                .filter(|m| {
                    set.contains(m)
                        && !unconfirmed
                            .get(m)
                            .is_some_and(|engrams| engrams.contains(&engram_id))
                })
                .collect();
            if counting.len() >= 2 {
                activate(tx, ns, engram_id, at, &options.dynamics)?;
                learned.activated.push(engram_id);
                for gone in plasticity::use_members(tx, ns, engram_id, &counting, at, half_life)? {
                    learned.pruned.push((engram_id, gone));
                }
            }
        }
    }

    // 2. Count the pairs.
    let mut counts: Vec<((NodeId, NodeId), u32)> = Vec::new();
    for (i, &a) in set.iter().enumerate() {
        for &b in &set[i + 1..] {
            if blocked.contains(&(a.min(b), a.max(b))) {
                continue;
            }
            let count = pair_count(tx, ns, a, b, at, half_life)?.saturating_add(1);
            tx.put_state(
                ns,
                PAIRS,
                &pair_key(a, b),
                &encode_pair(Pair { count, last: at }),
            )?;
            counts.push(((a, b), count));
            learned.pairs += 1;
        }
    }

    // 3. Pairs that reached the threshold.
    let max = grafeno::DEFAULT_MAX_PARTICIPANTS;
    for ((a, b), count) in counts {
        if count < options.form_after {
            continue;
        }
        let engrams_of_a = current_engrams(tx, ns, a)?;
        if engrams_of_a.iter().any(|(_, members)| members.contains(&b)) {
            continue;
        }
        let engrams_of_b = current_engrams(tx, ns, b)?;
        let mut joined = None;
        for (newcomer, engrams) in [(b, &engrams_of_a), (a, &engrams_of_b)] {
            for (id, members) in engrams {
                if members.len() >= max {
                    continue;
                }
                let mut fits = true;
                for &member in members {
                    if pair_count(tx, ns, member, newcomer, at, half_life)? < options.form_after {
                        fits = false;
                        break;
                    }
                }
                if fits {
                    joined = Some((*id, members.clone(), newcomer));
                    break;
                }
            }
            if joined.is_some() {
                break;
            }
        }
        match joined {
            Some((id, members, newcomer)) => {
                let mut participants: Vec<grafeno::Participant> = members
                    .iter()
                    .chain(std::iter::once(&newcomer))
                    .map(|&node| grafeno::Participant::with_role(node, MEMBER))
                    .collect();
                participants.sort_by_key(|p| p.node);
                tx.set_hyperedge_participants(ns, id, participants)?;
                activate(tx, ns, id, at, &options.dynamics)?;
                plasticity::use_members(tx, ns, id, &[a, b], at, half_life)?;
                learned.joined.push(id);
                learned.displaced.extend(plasticity::bound(
                    tx,
                    ns,
                    newcomer,
                    id,
                    options.max_per_memory,
                    at,
                    &options.dynamics,
                )?);
            }
            None => {
                let strength = 1.0 - (1.0 - options.dynamics.rate).powi(count as i32);
                let written = create_engram(
                    tx,
                    ns,
                    NewEngram {
                        members: vec![a, b],
                        strength: strength.clamp(0.0, 1.0),
                        origin: Origin::Coactivation,
                        reason: None,
                    },
                    at,
                    &options.dynamics,
                )?;
                if written.created {
                    let mut props = Props::new();
                    props.insert("activations".into(), Value::from(count));
                    tx.set_hyperedge_props(ns, written.engram.id, props)?;
                    learned.formed.push(written.engram.id);
                    for node in [a, b] {
                        learned.displaced.extend(plasticity::bound(
                            tx,
                            ns,
                            node,
                            written.engram.id,
                            options.max_per_memory,
                            at,
                            &options.dynamics,
                        )?);
                    }
                }
            }
        }
    }
    Ok(learned)
}

/// The engrams `node` is a member of now, with their members.
fn current_engrams(
    tx: &WriteTx,
    ns: &str,
    node: NodeId,
) -> Result<Vec<(HyperEdgeId, BTreeSet<NodeId>)>> {
    let mut out = Vec::new();
    for id in tx.hyperedge_ids_of(ns, node, Some(ENGRAM))? {
        if let Some(edge) = tx.hyperedge(ns, id)?
            && edge.expired_at.is_none()
        {
            let members = members_of(&edge);
            if members.contains(&node) {
                out.push((id, members));
            }
        }
    }
    Ok(out)
}

/// Deletes up to `limit` pair counts not used together for a half-life,
/// from the key `start` on; returns how many were deleted and where to go
/// on (`None` once every pair was looked at).
pub fn prune_pairs(
    tx: &mut WriteTx,
    ns: &str,
    now: Timestamp,
    half_life_secs: f64,
    start: &str,
    limit: usize,
) -> Result<(usize, Option<String>)> {
    let page = tx.state_range(ns, PAIRS, start, limit.max(1) + 1)?;
    let next = (page.len() > limit.max(1)).then(|| page[limit.max(1)].0.clone());
    let mut deleted = 0;
    for (key, value) in page.into_iter().take(limit.max(1)) {
        let stale = decode_pair(&value).is_none_or(|pair| !fresh(pair.last, now, half_life_secs));
        if stale && tx.delete_state(ns, PAIRS, &key)? {
            deleted += 1;
        }
    }
    Ok((deleted, next))
}

/// Two engrams that hold mostly the same members.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Overlap {
    pub a: Engram,
    pub b: Engram,
    /// Members in common over the members of the smaller one (0 to 1).
    pub overlap: f32,
}

/// Pairs of engrams whose members overlap by `min_overlap` or more (of the
/// smaller one), most overlapping first: candidates to dissolve one of, or
/// to state as one. Nothing is changed.
pub fn overlapping_engrams(
    read: &ReadTx,
    ns: &str,
    now: Timestamp,
    dynamics: &Dynamics,
    min_overlap: f32,
    limit: usize,
) -> Result<Vec<Overlap>> {
    let mut out = Vec::new();
    let mut after = None;
    let filter = HyperEdgeFilter::any();
    let mut known: HashMap<HyperEdgeId, Engram> = HashMap::new();
    loop {
        let page = read.hyperedges_with_label(ns, ENGRAM, &filter, after, 500)?;
        let Some(last) = page.last() else {
            break;
        };
        after = Some(last.id);
        for edge in &page {
            let Some(engram) = Engram::from_hyperedge(edge, now, dynamics) else {
                continue;
            };
            let mut others: BTreeSet<HyperEdgeId> = BTreeSet::new();
            for &member in &engram.members {
                for id in read.hyperedge_ids_of(ns, member, Some(ENGRAM))? {
                    if id > engram.id {
                        others.insert(id);
                    }
                }
            }
            for id in others {
                let other = match known.get(&id) {
                    Some(other) => other.clone(),
                    None => match self::engram(read, ns, id, now, dynamics)? {
                        Some(other) => {
                            known.insert(id, other.clone());
                            other
                        }
                        None => continue,
                    },
                };
                let common = engram
                    .members
                    .iter()
                    .filter(|m| other.members.contains(m))
                    .count();
                let smaller = engram.members.len().min(other.members.len()).max(1);
                let overlap = common as f32 / smaller as f32;
                if overlap >= min_overlap {
                    out.push(Overlap {
                        a: engram.clone(),
                        b: other,
                        overlap,
                    });
                }
            }
        }
    }
    out.sort_by(|x, y| {
        y.overlap
            .total_cmp(&x.overlap)
            .then(x.a.id.cmp(&y.a.id))
            .then(x.b.id.cmp(&y.b.id))
    });
    out.truncate(limit);
    Ok(out)
}

/// Takes `node` out of its engrams before it is deleted: an engram left
/// with fewer than two members is deleted. Engrams are derived from use and
/// never keep a memory from being forgotten. Returns how many engrams
/// changed.
pub fn release(tx: &mut WriteTx, ns: &str, node: NodeId) -> Result<usize> {
    let mut changed = 0;
    for id in tx.hyperedge_ids_of(ns, node, Some(ENGRAM))? {
        let Some(edge) = tx.hyperedge(ns, id)? else {
            continue;
        };
        let rest: Vec<grafeno::Participant> = edge
            .participants
            .iter()
            .filter(|p| p.node != node)
            .cloned()
            .collect();
        let distinct: BTreeSet<NodeId> = rest
            .iter()
            .filter(|p| p.role.as_deref() == Some(MEMBER))
            .map(|p| p.node)
            .collect();
        if distinct.len() < 2 {
            tx.delete_hyperedge(ns, id)?;
        } else {
            tx.set_hyperedge_participants(ns, id, rest)?;
        }
        changed += 1;
    }
    Ok(changed)
}

/// State kind of the marks recall leaves when it brings a memory back only
/// through an engram: key `"{memory}:{engram}"`, value the time (micros,
/// little-endian).
pub const BROUGHT: &str = "engram-brought";

/// How long a mark holds a memory back: the task that follows the recall.
pub const BROUGHT_FOR_SECS: i64 = 86_400;

/// Results that came back only through an engram (every signal is an
/// engram's), with that engram: what [`mark_brought`] records.
pub fn brought(results: &[Recalled]) -> Vec<(NodeId, HyperEdgeId)> {
    results
        .iter()
        .filter_map(|r| {
            let mut engram = None;
            for signal in &r.signals {
                match signal {
                    Signal::Engram { engram: id, .. } => engram = engram.or(Some(*id)),
                    _ => return None,
                }
            }
            engram.map(|id| (r.node.id, id))
        })
        .collect()
}

/// Records that recall brought these memories back through these engrams.
/// Until the mark is a day old, or the memory is marked useful
/// ([`confirm`]), [`learn`] does not let the memory strengthen that engram
/// or count as used with its members: an engram is reinforced by use, and
/// a member it alone brought back is not evidence of use.
pub fn mark_brought(
    tx: &mut WriteTx,
    ns: &str,
    brought: &[(NodeId, HyperEdgeId)],
    at: Timestamp,
) -> Result<()> {
    for (node, engram) in brought {
        tx.put_state(
            ns,
            BROUGHT,
            &format!("{node}:{engram}"),
            &at.as_micros().to_le_bytes(),
        )?;
    }
    Ok(())
}

/// A memory was marked useful: what recall brought back through engrams
/// counts as used again. Returns how many marks it cleared.
pub fn confirm(tx: &mut WriteTx, ns: &str, node: NodeId) -> Result<usize> {
    let marks = tx.state_entries(ns, BROUGHT, &format!("{node}:"), usize::MAX)?;
    let mut cleared = 0;
    for (key, _) in marks {
        if tx.delete_state(ns, BROUGHT, &key)? {
            cleared += 1;
        }
    }
    Ok(cleared)
}

/// The engrams that alone brought `node` back less than a day before `at`;
/// older marks are deleted.
fn brought_through(
    tx: &mut WriteTx,
    ns: &str,
    node: NodeId,
    at: Timestamp,
) -> Result<Vec<HyperEdgeId>> {
    let marks = tx.state_entries(ns, BROUGHT, &format!("{node}:"), usize::MAX)?;
    let mut out = Vec::new();
    for (key, value) in marks {
        let when = value
            .get(..8)
            .and_then(|b| b.try_into().ok())
            .map(i64::from_le_bytes);
        let engram = key
            .split_once(':')
            .and_then(|(_, id)| id.parse::<uuid::Uuid>().ok())
            .map(HyperEdgeId::from);
        match (when, engram) {
            (Some(when), Some(engram))
                if (at.as_micros() - when) <= BROUGHT_FOR_SECS * 1_000_000 =>
            {
                out.push(engram);
            }
            _ => {
                tx.delete_state(ns, BROUGHT, &key)?;
            }
        }
    }
    Ok(out)
}
