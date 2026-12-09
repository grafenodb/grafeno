//! Knowledge that changes, version by version, among several agents.
//!
//! A memory's versions are a line of nodes joined by `supersedes` facts
//! (newer `supersedes` older), as [`crate::history`] reads them: nothing
//! new is stored to know a version. A memory's **version** is its place in
//! that line (the first is 1), and the line's **current** version is the
//! newest that nothing valid supersedes. Both are read from the graph at
//! the time of the call, inside the transaction that acts on them, so
//! writes made by other means (`relate ... supersedes`) count too.
//!
//! [`supersede`] writes a new version in one write transaction: it checks
//! that the memory replaced is the current one and, when asked, that it is
//! at the version the agent read; then it creates the new memory, the
//! `supersedes` fact (with the kind of change, the reason, the evidence and
//! who made it) and places the new memory where the old one was anchored.
//! Of two agents replacing the same version, the first wins and the second
//! is refused with the current version: never last-write-wins.
//!
//! Kinds of change, kept apart:
//! - **update** (the existing `update` tool): the same memory, added to;
//! - **supersession**: a new version, because things changed: the old one
//!   was true until then;
//! - **correction**: a new version, because the old one was wrong;
//! - **invalidation**, **retraction**, **deletion** (the existing `forget`
//!   modes): a fact stopped being true, was a mistake, or is gone.
//!
//! Contradictions are kept until someone resolves them: [`contradict`]
//! records a `contradicts` fact; [`resolve`] settles it explicitly (one of
//! them holds, both do, or neither), with a reason and evidence, archiving
//! what was wrong and ending the fact (invalidated, or retracted when there
//! was no contradiction after all). The resolution is kept in `state`
//! (`collab.resolution`); the fact stays in history. A memory with open
//! contradictions says so whenever it is read or replaced here.

use std::collections::HashSet;

use grafeno::{
    Direction, EdgeFilter, EdgeId, Error, NewEdge, NewNode, Node, NodeId, ReadTx, Result,
    Timestamp, WriteTx,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::identity::{load, store};
use super::kinds;
use crate::history::REASON;
use crate::knowledge::{CONTRADICTS, SUPERSEDES};
use crate::palace::{ANCHORED_AT, is_structure};
use crate::recall::ARCHIVED;

/// On a `supersedes` fact: `supersession` or `correction`.
pub const CHANGE: &str = "change";
/// On facts written here: the principal that wrote them.
pub const BY: &str = "by";
/// The longest line walked (versions of one memory).
pub const MAX_LINE: usize = 10_000;
const MAX_TEXT: usize = 65_536;
const MAX_REASON: usize = 512;
const MAX_EVIDENCE: usize = 32;

/// Why a memory gets a new version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// Things changed: the old version was true until now.
    #[default]
    Supersession,
    /// The old version was wrong.
    Correction,
}

impl Change {
    pub fn as_str(self) -> &'static str {
        match self {
            Change::Supersession => "supersession",
            Change::Correction => "correction",
        }
    }
}

/// What reads the graph: a snapshot, or a write transaction as written so
/// far.
pub(crate) trait Graph {
    fn node_of(&self, ns: &str, id: NodeId) -> Result<Option<Node>>;
    fn adjacent(
        &self,
        ns: &str,
        id: NodeId,
        direction: Direction,
        filter: &EdgeFilter,
    ) -> Result<Vec<(EdgeId, NodeId)>>;
}

impl Graph for ReadTx {
    fn node_of(&self, ns: &str, id: NodeId) -> Result<Option<Node>> {
        self.node(ns, id)
    }
    fn adjacent(
        &self,
        ns: &str,
        id: NodeId,
        direction: Direction,
        filter: &EdgeFilter,
    ) -> Result<Vec<(EdgeId, NodeId)>> {
        self.neighbor_ids(ns, id, direction, filter)
    }
}

impl Graph for WriteTx {
    fn node_of(&self, ns: &str, id: NodeId) -> Result<Option<Node>> {
        self.node(ns, id)
    }
    fn adjacent(
        &self,
        ns: &str,
        id: NodeId,
        direction: Direction,
        filter: &EdgeFilter,
    ) -> Result<Vec<(EdgeId, NodeId)>> {
        self.neighbor_ids(ns, id, direction, filter)
    }
}

/// Where a memory stands in its line of versions.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Versioned {
    pub id: NodeId,
    /// Its place in the line, the first being 1.
    pub version: u64,
    /// The newest version of the line.
    pub current: NodeId,
    pub current_version: u64,
    /// Versions that replaced the same memory as another (written outside
    /// [`supersede`], which never makes one): someone must settle them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<NodeId>,
    /// Open `contradicts` facts on the current version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<EdgeId>,
}

impl Versioned {
    pub fn is_current(&self) -> bool {
        self.id == self.current
    }
}

fn replaces(now: Timestamp) -> EdgeFilter {
    EdgeFilter::any().label(SUPERSEDES).valid_at(now)
}

/// The nodes at the other end of `ids`, newest first.
fn newest(graph: &impl Graph, ns: &str, ids: Vec<(EdgeId, NodeId)>) -> Result<Vec<Node>> {
    let mut nodes = Vec::new();
    for (_, id) in ids {
        if let Some(node) = graph.node_of(ns, id)? {
            nodes.push(node);
        }
    }
    nodes.sort_by_key(|node| std::cmp::Reverse((node.created_at, node.id)));
    nodes.dedup_by_key(|node| node.id);
    Ok(nodes)
}

/// The open contradictions on `id` at `now`.
fn open_conflicts(graph: &impl Graph, ns: &str, id: NodeId, now: Timestamp) -> Result<Vec<EdgeId>> {
    let mut out: Vec<EdgeId> = graph
        .adjacent(
            ns,
            id,
            Direction::Both,
            &EdgeFilter::any().label(CONTRADICTS).valid_at(now),
        )?
        .into_iter()
        .map(|(edge, _)| edge)
        .collect();
    out.sort();
    out.dedup();
    Ok(out)
}

/// Where `id` stands in its line of versions at `now`.
pub(crate) fn version_of(
    graph: &impl Graph,
    ns: &str,
    id: NodeId,
    now: Timestamp,
) -> Result<Versioned> {
    if graph.node_of(ns, id)?.is_none() {
        return Err(Error::NodeNotFound(id));
    }
    let filter = replaces(now);
    let too_long = || {
        Error::Invalid(format!(
            "the line of {id} is longer than {MAX_LINE} versions"
        ))
    };
    // Down to the first version.
    let mut version = 1;
    let mut at = id;
    let mut seen = HashSet::from([id]);
    while let Some(older) = newest(graph, ns, graph.adjacent(ns, at, Direction::Out, &filter)?)?
        .into_iter()
        .next()
    {
        if !seen.insert(older.id) {
            break;
        }
        version += 1;
        at = older.id;
        if seen.len() > MAX_LINE {
            return Err(too_long());
        }
    }
    // Up to the current one.
    let mut current = id;
    let mut current_version = version;
    let mut branches = Vec::new();
    let mut seen = HashSet::from([id]);
    loop {
        let newer = newest(
            graph,
            ns,
            graph.adjacent(ns, current, Direction::In, &filter)?,
        )?;
        branches.extend(newer.iter().skip(1).map(|node| node.id));
        match newer.into_iter().next() {
            Some(next) if seen.insert(next.id) => {
                current = next.id;
                current_version += 1;
                if seen.len() > MAX_LINE {
                    return Err(too_long());
                }
            }
            _ => break,
        }
    }
    branches.sort();
    branches.dedup();
    Ok(Versioned {
        id,
        version,
        current,
        current_version,
        branches,
        conflicts: open_conflicts(graph, ns, current, now)?,
    })
}

/// Where `id` stands in its line of versions at `now`.
pub fn version(read: &ReadTx, ns: &str, id: NodeId, now: Timestamp) -> Result<Versioned> {
    version_of(read, ns, id, now)
}

/// A new version's content.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replacement {
    pub text: String,
    /// The old version's name is not carried over (a named node is an
    /// entity that `remember` adds to); give one to name this version.
    #[serde(default)]
    pub name: Option<String>,
    /// Its label; the old version's labels when none.
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub props: serde_json::Map<String, Value>,
    #[serde(default)]
    pub embedding: Option<Vec<f32>>,
}

/// A new version written.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Superseded {
    pub old: NodeId,
    pub new: NodeId,
    /// The `supersedes` fact.
    pub fact: EdgeId,
    pub version: u64,
    /// Open contradictions on the version replaced: they stay open (on the
    /// old version) until someone resolves them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<EdgeId>,
}

/// Why a new version was not written. Nothing was.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stale {
    /// `superseded` (the memory is not the current version any more) or
    /// `version` (not the version expected).
    pub code: &'static str,
    pub current: NodeId,
    pub version: u64,
    /// The current version's text, so the agent can decide without
    /// another call.
    pub text: String,
}

fn check_reason(reason: Option<&str>) -> Result<()> {
    if reason.is_some_and(|reason| reason.len() > MAX_REASON) {
        return Err(Error::Invalid(format!(
            "reason: at most {MAX_REASON} bytes"
        )));
    }
    Ok(())
}

fn check_evidence(graph: &impl Graph, ns: &str, evidence: &[NodeId]) -> Result<()> {
    if evidence.len() > MAX_EVIDENCE {
        return Err(Error::Invalid(format!(
            "at most {MAX_EVIDENCE} pieces of evidence"
        )));
    }
    for id in evidence {
        if graph.node_of(ns, *id)?.is_none() {
            return Err(Error::NodeNotFound(*id));
        }
    }
    Ok(())
}

/// A memory, not a record kept by collaborative memory nor part of a
/// palace.
fn memory(graph: &impl Graph, ns: &str, id: NodeId) -> Result<Node> {
    let node = graph.node_of(ns, id)?.ok_or(Error::NodeNotFound(id))?;
    if node.props.contains_key(grafeno::PROTECTED) || is_structure(&node) {
        return Err(Error::Invalid(format!(
            "{id} is not a memory (a palace's structure or a record of collaborative memory)"
        )));
    }
    Ok(node)
}

/// Writes a new version of `old` (see the module): refused, with the
/// current version, unless `old` is the current one and, when `expected`
/// is given, at that version.
#[allow(clippy::too_many_arguments)]
pub fn supersede(
    tx: &mut WriteTx,
    ns: &str,
    by: &str,
    old: NodeId,
    expected: Option<u64>,
    change: Change,
    new: &Replacement,
    reason: Option<&str>,
    evidence: &[NodeId],
    now: Timestamp,
) -> Result<std::result::Result<Superseded, Stale>> {
    let text = new.text.trim();
    if text.is_empty() || text.len() > MAX_TEXT {
        return Err(Error::Invalid(format!(
            "a new version needs a text of 1 to {MAX_TEXT} bytes"
        )));
    }
    check_reason(reason)?;
    check_evidence(tx, ns, evidence)?;
    let old_node = memory(tx, ns, old)?;
    let at = version_of(tx, ns, old, now)?;
    let stale = |code: &'static str, tx: &WriteTx| -> Result<Stale> {
        Ok(Stale {
            code,
            current: at.current,
            version: at.current_version,
            text: tx.text(ns, at.current)?.unwrap_or_default(),
        })
    };
    if !at.is_current() {
        return Ok(Err(stale("superseded", tx)?));
    }
    if expected.is_some_and(|expected| expected != at.version) {
        return Ok(Err(stale("version", tx)?));
    }
    let mut labels: Vec<String> = match &new.label {
        Some(label) => vec![label.clone()],
        None => old_node
            .labels
            .iter()
            .filter(|label| label.as_str() != ARCHIVED)
            .cloned()
            .collect(),
    };
    if labels.is_empty() {
        labels.push("Memory".into());
    }
    let mut node = NewNode {
        labels,
        ..NewNode::default()
    };
    node.props = new.props.clone();
    node.props.remove(grafeno::PROTECTED);
    if let Some(name) = new.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        node.props.insert("name".into(), json!(name));
    }
    node.text = Some(text.to_owned());
    node.embedding = new.embedding.clone();
    let id = tx.create_node(ns, node)?;
    let mut fact = NewEdge::new(id, SUPERSEDES, old)
        .prop(CHANGE, change.as_str())
        .prop(BY, by)
        .prop("version", at.version + 1);
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        fact = fact.prop(REASON, reason);
    }
    fact.sources = evidence.to_vec();
    let fact = tx.create_edge(ns, fact)?;
    // The engrams the old version was in hold the new one in its place.
    crate::engram::reconsolidate(tx, ns, old, crate::engram::Change::Replaced { by: id }, now)?;
    // Where the old version was, the new one is.
    for (_, locus) in tx.neighbor_ids(
        ns,
        old,
        Direction::Out,
        &EdgeFilter::any().label(ANCHORED_AT),
    )? {
        crate::palace::anchor(tx, ns, id, locus, None)?;
    }
    tx.annotate_node(
        ns,
        id,
        grafeno::ChangeEvent::new(match change {
            Change::Supersession => "knowledge.superseded",
            Change::Correction => "knowledge.corrected",
        })
        .v(at.version + 1)
        .agent(Some(by))
        .other(old.to_string()),
    )?;
    Ok(Ok(Superseded {
        old,
        new: id,
        fact,
        version: at.version + 1,
        conflicts: open_conflicts(tx, ns, old, now)?,
    }))
}

#[allow(clippy::too_many_arguments)]
/// Records that `a` contradicts `b`, with a reason and evidence. Saying it
/// again while it is open (either way) is the same fact, `false`.
pub fn contradict(
    tx: &mut WriteTx,
    ns: &str,
    by: &str,
    a: NodeId,
    b: NodeId,
    reason: Option<&str>,
    evidence: &[NodeId],
    now: Timestamp,
) -> Result<(EdgeId, bool)> {
    if a == b {
        return Err(Error::Invalid("a memory cannot contradict itself".into()));
    }
    check_reason(reason)?;
    check_evidence(tx, ns, evidence)?;
    memory(tx, ns, a)?;
    memory(tx, ns, b)?;
    let open = tx.neighbor_ids(
        ns,
        a,
        Direction::Both,
        &EdgeFilter::any().label(CONTRADICTS).valid_at(now),
    )?;
    if let Some((edge, _)) = open.into_iter().find(|(_, other)| *other == b) {
        return Ok((edge, false));
    }
    let mut fact = NewEdge::new(a, CONTRADICTS, b).prop(BY, by);
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        fact = fact.prop(REASON, reason);
    }
    fact.sources = evidence.to_vec();
    let fact = tx.create_edge(ns, fact)?;
    tx.annotate_edge(
        ns,
        fact,
        grafeno::ChangeEvent::new("knowledge.contradicted").agent(Some(by)),
    )?;
    Ok((fact, true))
}

/// How a contradiction is settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The first (`from` of the fact) holds; the other was wrong.
    First,
    /// The second (`to`) holds; the other was wrong.
    Second,
    /// Both hold: there was no contradiction.
    Both,
    /// Neither holds.
    Neither,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::First => "first",
            Outcome::Second => "second",
            Outcome::Both => "both",
            Outcome::Neither => "neither",
        }
    }
}

/// A contradiction settled, as recorded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resolution {
    pub fact: EdgeId,
    pub first: NodeId,
    pub second: NodeId,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<NodeId>,
    pub by: String,
    pub at: Timestamp,
    /// The memories archived as wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archived: Vec<NodeId>,
}

/// The resolution of the contradiction `fact`, if it was resolved here.
pub fn resolution(read: &ReadTx, ns: &str, fact: EdgeId) -> Result<Option<Resolution>> {
    load(read, ns, kinds::RESOLUTION, &fact.to_string())
}

/// Settles the contradiction `fact` (see [`Outcome`]): what was wrong is
/// archived (recall skips it), the fact ends (retracted for [`Outcome::Both`],
/// invalidated otherwise) and the resolution is recorded with who made it.
/// Settling it again the same way is `again` (`false`); another way is a
/// conflict.
#[allow(clippy::too_many_arguments)]
pub fn resolve(
    tx: &mut WriteTx,
    ns: &str,
    by: &str,
    fact: EdgeId,
    outcome: Outcome,
    reason: Option<&str>,
    evidence: &[NodeId],
    now: Timestamp,
) -> Result<(Resolution, bool)> {
    check_reason(reason)?;
    check_evidence(tx, ns, evidence)?;
    if let Some(done) = load::<Resolution>(tx, ns, kinds::RESOLUTION, &fact.to_string())? {
        if done.outcome == outcome {
            return Ok((done, false));
        }
        return Err(Error::Conflict(format!(
            "the contradiction {fact} was resolved as {:?} by {}",
            done.outcome, done.by
        )));
    }
    let edge = tx.edge(ns, fact)?.ok_or(Error::EdgeNotFound(fact))?;
    if edge.label != CONTRADICTS {
        return Err(Error::Invalid(format!("{fact} is not a contradiction")));
    }
    if edge.is_retracted() || !edge.holds_at(now) {
        return Err(Error::Invalid(format!(
            "the contradiction {fact} no longer holds: nothing to resolve"
        )));
    }
    let wrong = match outcome {
        Outcome::First => vec![edge.to],
        Outcome::Second => vec![edge.from],
        Outcome::Both => vec![],
        Outcome::Neither => vec![edge.from, edge.to],
    };
    let mut archived = Vec::new();
    for id in wrong {
        if let Some(node) = tx.node(ns, id)?
            && !node.has_label(ARCHIVED)
        {
            tx.add_label(ns, id, ARCHIVED)?;
            archived.push(id);
        }
    }
    // An engram does not keep what was settled as wrong: a newer version
    // takes its place, or it leaves.
    for &id in &archived {
        let current = crate::engram::current_of(tx, ns, id, now)?;
        let change = if current == id {
            crate::engram::Change::Obsolete
        } else {
            crate::engram::Change::Replaced { by: current }
        };
        crate::engram::reconsolidate(tx, ns, id, change, now)?;
    }
    if outcome == Outcome::Both {
        tx.retract_edge(ns, fact)?;
    } else {
        tx.invalidate_edge(ns, fact, now)?;
    }
    let resolution = Resolution {
        fact,
        first: edge.from,
        second: edge.to,
        outcome,
        reason: reason
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned),
        evidence: evidence.to_vec(),
        by: by.to_owned(),
        at: now,
        archived,
    };
    store(tx, ns, kinds::RESOLUTION, &fact.to_string(), &resolution)?;
    tx.annotate_edge(
        ns,
        fact,
        grafeno::ChangeEvent::new("knowledge.resolved")
            .agent(Some(by))
            .key(outcome.as_str()),
    )?;
    Ok((resolution, true))
}

/// A version of a line, for an agent: id, version, change, reason, who.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Step {
    pub id: NodeId,
    pub version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    pub at: Timestamp,
}

/// The versions of the line `id` belongs to, oldest first, each with the
/// change that made it.
pub fn line(read: &ReadTx, ns: &str, id: NodeId, now: Timestamp) -> Result<Vec<Step>> {
    let at = version_of(read, ns, id, now)?;
    let filter = replaces(now);
    let mut steps = Vec::new();
    let mut node = at.current;
    let mut version = at.current_version;
    loop {
        let record = read.node(ns, node)?.ok_or(Error::NodeNotFound(node))?;
        let older = read.neighbor_ids(ns, node, Direction::Out, &filter)?;
        let next = newest(read, ns, older.clone())?.into_iter().next();
        let fact = match &next {
            Some(next) => match older.iter().find(|(_, other)| *other == next.id) {
                Some((edge, _)) => read.edge(ns, *edge)?,
                None => None,
            },
            None => None,
        };
        let prop = |key: &str| {
            fact.as_ref()
                .and_then(|fact| fact.props.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        steps.push(Step {
            id: node,
            version,
            change: prop(CHANGE),
            reason: prop(REASON),
            by: prop(BY).or(record.recorded_by.clone()),
            at: record.created_at,
        });
        match next {
            Some(next) if version > 1 => {
                node = next.id;
                version -= 1;
            }
            _ => break,
        }
    }
    steps.reverse();
    Ok(steps)
}

#[cfg(test)]
#[path = "knowledge_tests.rs"]
mod tests;
