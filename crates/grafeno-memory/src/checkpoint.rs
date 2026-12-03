//! Checkpoints: where a task stands, saved by an agent so that it, or
//! another one, can take the task up again in a later session.
//!
//! A checkpoint is a node labeled [`CHECKPOINT`] with what the task is,
//! a summary, what is done and what comes next, the decisions taken and
//! the files touched. It follows the task's previous checkpoint
//! ([`FOLLOWS`]), points at the node the task is about ([`ABOUT`]) and
//! notes the change log's position, so [`resume`] can say what was written
//! since. For work shared by agents it can also say which task of
//! collaborative memory it is (`work`), under which lease and session,
//! in which room of the palace, at which commit, how the tests stood and
//! what blocks it: enough for another agent to go on from it alone.
//!
//! Checkpoints are found through two indexes in the namespace's `state`
//! (by task, and by the node or room they are about), newest first, so a
//! lookup reads one task's checkpoints, not all of them. A namespace's
//! checkpoints saved before the indexes existed are indexed by the first
//! checkpoint saved after; until then lookups read them all, as before.

use grafeno::{
    Direction, EdgeFilter, NewEdge, NewNode, Node, NodeId, ReadTx, Result, Timestamp, WriteTx,
};
use serde::Serialize;
use serde_json::{Value, json};

/// The label of checkpoints.
pub const CHECKPOINT: &str = "Checkpoint";
/// A checkpoint → the previous checkpoint of the same task.
pub const FOLLOWS: &str = "follows";
/// A checkpoint → the node its task is about (a project, a document).
pub const ABOUT: &str = "about";

/// What to save.
#[derive(Clone, Debug, Default)]
pub struct NewCheckpoint {
    /// What the work is; checkpoints of one task share it.
    pub task: String,
    /// Where it stands, in a few sentences.
    pub summary: String,
    pub done: Vec<String>,
    pub next: Vec<String>,
    pub decisions: Vec<String>,
    pub files: Vec<String>,
    /// The node the task is about.
    pub about: Option<NodeId>,
    /// Who saved it.
    pub agent: Option<String>,
    /// The namespace's change log position when it was saved.
    pub change: u64,
    /// The task of collaborative memory it is the checkpoint of (its key).
    pub work: Option<String>,
    /// The lease and session it was saved under.
    pub lease: Option<String>,
    pub session: Option<String>,
    /// The room of the palace the work is in.
    pub room: Option<NodeId>,
    /// The commit the work stands at.
    pub commit: Option<String>,
    /// How the tests stood ("cargo test: 154 passed").
    pub tests: Vec<String>,
    /// What stops the work.
    pub blockers: Vec<String>,
}

/// A saved checkpoint.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Checkpoint {
    pub id: NodeId,
    pub task: String,
    pub summary: String,
    pub done: Vec<String>,
    pub next: Vec<String>,
    pub decisions: Vec<String>,
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<NodeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub at: Timestamp,
    pub change: u64,
    /// The checkpoint before it in the same task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<NodeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<NodeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tests: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<String>,
}

/// Tasks match by their words, whatever the case and spacing.
pub fn task_key(task: &str) -> String {
    task.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn strings(node: &Node, key: &str) -> Vec<String> {
    node.prop(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn of_node(node: &Node, about: Option<NodeId>, previous: Option<NodeId>) -> Checkpoint {
    let text = |key: &str| {
        node.prop(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let optional = |key: &str| node.prop(key).and_then(Value::as_str).map(str::to_owned);
    Checkpoint {
        work: optional("work"),
        lease: optional("lease"),
        session: optional("session"),
        room: optional("room").and_then(|room| parse_node(&room)),
        commit: optional("commit"),
        tests: strings(node, "tests"),
        blockers: strings(node, "blockers"),
        id: node.id,
        task: text("task"),
        summary: text("summary"),
        done: strings(node, "done"),
        next: strings(node, "next"),
        decisions: strings(node, "decisions"),
        files: strings(node, "files"),
        about,
        agent: node
            .prop("agent")
            .and_then(Value::as_str)
            .map(str::to_owned),
        at: node.created_at,
        change: node.prop("change").and_then(Value::as_u64).unwrap_or(0),
        previous,
    }
}

/// The text a checkpoint is found by, and read as.
fn render(new: &NewCheckpoint) -> String {
    let mut out = format!("Checkpoint of {}: {}", new.task, new.summary);
    for (title, items) in [
        ("Done", &new.done),
        ("Next", &new.next),
        ("Decisions", &new.decisions),
        ("Files", &new.files),
        ("Tests", &new.tests),
        ("Blockers", &new.blockers),
    ] {
        if !items.is_empty() {
            out.push_str(&format!("\n{title}: {}", items.join("; ")));
        }
    }
    if let Some(commit) = &new.commit {
        out.push_str(&format!("\nCommit: {commit}"));
    }
    out
}

/// `state` kinds of the indexes: `task prefix, newest first, id` and
/// `about prefix, newest first, id` → empty; and whether the namespace's
/// checkpoints are all indexed (`""` → `1`).
pub(crate) const BY_TASK: &str = "checkpoint.task";
pub(crate) const BY_ABOUT: &str = "checkpoint.about";
const INDEXED: &str = "checkpoint.indexed";

/// A task's entries: its key with its length first, so that no key's
/// entries are a prefix of another's.
fn task_prefix(key: &str) -> String {
    format!("{}:{key}\u{1f}", key.len())
}

fn about_prefix(id: NodeId) -> String {
    format!("{id}\u{1f}")
}

/// Newest first, then the greatest id first (as [`resume`] has always
/// chosen between checkpoints saved at the same instant).
fn entry(prefix: &str, at: Timestamp, id: NodeId) -> String {
    let newest_first = (i64::MAX as i128 - at.as_micros() as i128) as u64;
    let greatest_first = u128::MAX - id.as_u128();
    format!("{prefix}{newest_first:020}\u{1f}{greatest_first:032x}")
}

fn entry_id(entry: &str) -> Option<NodeId> {
    let inverted = u128::from_str_radix(entry.rsplit('\u{1f}').next()?, 16).ok()?;
    Some(NodeId::from_u128(u128::MAX - inverted))
}

/// Puts a checkpoint node in the indexes.
fn index(tx: &mut WriteTx, ns: &str, node: &Node, about: Option<NodeId>) -> Result<()> {
    if let Some(key) = node.prop("task_key").and_then(Value::as_str) {
        let task = entry(&task_prefix(key), node.created_at, node.id);
        tx.put_state(ns, BY_TASK, &task, &[])?;
    }
    let room = node
        .prop("room")
        .and_then(Value::as_str)
        .and_then(parse_node);
    for target in about
        .into_iter()
        .chain(room.filter(|room| Some(*room) != about))
    {
        let key = entry(&about_prefix(target), node.created_at, node.id);
        tx.put_state(ns, BY_ABOUT, &key, &[])?;
    }
    Ok(())
}

/// Indexes the checkpoints saved before the indexes existed, once.
fn ensure_indexed(tx: &mut WriteTx, ns: &str) -> Result<()> {
    if tx.state(ns, INDEXED, "")?.is_some() {
        return Ok(());
    }
    let mut after = None;
    loop {
        let page = tx.nodes_page(ns, Some(CHECKPOINT), after, 1_000)?;
        let Some(last) = page.last() else { break };
        after = Some(last.id);
        for node in page {
            let about = tx
                .neighbor_ids(ns, node.id, Direction::Out, &EdgeFilter::any().label(ABOUT))?
                .first()
                .map(|(_, other)| *other);
            index(tx, ns, &node, about)?;
        }
    }
    tx.put_state(ns, INDEXED, "", b"1")
}

/// The latest checkpoint of `task` in `tx` (any agent's), by time then id.
fn latest_in_tx(tx: &WriteTx, ns: &str, key: &str) -> Result<Option<Node>> {
    for (entry, _) in tx.state_entries(ns, BY_TASK, &task_prefix(key), 16)? {
        // An entry of a checkpoint deleted or changed since is passed over.
        if let Some(id) = entry_id(&entry)
            && let Some(node) = tx.node(ns, id)?
            && node.has_label(CHECKPOINT)
            && node.prop("task_key").and_then(Value::as_str) == Some(key)
        {
            return Ok(Some(node));
        }
    }
    Ok(None)
}

/// Saves a checkpoint, after the task's latest one.
pub fn save_checkpoint(tx: &mut WriteTx, ns: &str, new: NewCheckpoint) -> Result<NodeId> {
    let key = task_key(&new.task);
    if key.is_empty() {
        return Err(grafeno::Error::Invalid("a checkpoint needs a task".into()));
    }
    ensure_indexed(tx, ns)?;
    let previous = latest_in_tx(tx, ns, &key)?.map(|node| node.id);
    let mut node = NewNode::new(CHECKPOINT)
        .prop("task", new.task.clone())
        .prop("task_key", key)
        .prop("summary", new.summary.clone())
        .prop("done", json!(new.done))
        .prop("next", json!(new.next))
        .prop("decisions", json!(new.decisions))
        .prop("files", json!(new.files))
        .prop("change", new.change)
        .text(render(&new));
    for (key, value) in [
        ("agent", &new.agent),
        ("work", &new.work),
        ("lease", &new.lease),
        ("session", &new.session),
        ("commit", &new.commit),
    ] {
        if let Some(value) = value {
            node = node.prop(key, value.clone());
        }
    }
    if let Some(room) = new.room {
        node = node.prop("room", room.to_string());
    }
    if !new.tests.is_empty() {
        node = node.prop("tests", json!(new.tests));
    }
    if !new.blockers.is_empty() {
        node = node.prop("blockers", json!(new.blockers));
    }
    let id = tx.create_node(ns, node)?;
    if let Some(saved) = tx.node(ns, id)? {
        index(tx, ns, &saved, new.about)?;
    }
    if let Some(previous) = previous {
        tx.create_edge(ns, NewEdge::new(id, FOLLOWS, previous))?;
    }
    if let Some(about) = new.about {
        tx.create_edge(ns, NewEdge::new(id, ABOUT, about))?;
    }
    Ok(id)
}

/// The node a checkpoint points at with `label`, if any.
fn target(read: &ReadTx, ns: &str, id: NodeId, label: &str) -> Result<Option<NodeId>> {
    Ok(read
        .neighbor_ids(ns, id, Direction::Out, &EdgeFilter::any().label(label))?
        .first()
        .map(|(_, other)| *other))
}

/// What to resume.
#[derive(Clone, Debug, Default)]
pub struct ResumeQuery {
    /// The task, matched by its words; any task when absent.
    pub task: Option<String>,
    /// Only checkpoints about this node.
    pub about: Option<NodeId>,
    /// Only checkpoints saved by this agent.
    pub agent: Option<String>,
}

/// The checkpoint `id`, if it is one.
pub fn checkpoint(read: &ReadTx, ns: &str, id: NodeId) -> Result<Option<Checkpoint>> {
    let Some(node) = read.node(ns, id)?.filter(|node| node.has_label(CHECKPOINT)) else {
        return Ok(None);
    };
    let about = target(read, ns, id, ABOUT)?;
    let previous = target(read, ns, id, FOLLOWS)?;
    Ok(Some(of_node(&node, about, previous)))
}

/// Whether a checkpoint passes the query's filters.
fn fits(node: &Node, checkpoint: &Checkpoint, key: Option<&str>, query: &ResumeQuery) -> bool {
    key.is_none_or(|key| node.prop("task_key").and_then(Value::as_str) == Some(key))
        && query
            .agent
            .as_deref()
            .is_none_or(|agent| checkpoint.agent.as_deref() == Some(agent))
        && query
            .about
            .is_none_or(|about| checkpoint.about == Some(about) || checkpoint.room == Some(about))
}

/// Up to `limit` checkpoints that match, newest first, through an index
/// (`None` when the namespace's checkpoints are not indexed yet, or the
/// query names neither a task nor what they are about).
fn indexed(
    read: &ReadTx,
    ns: &str,
    query: &ResumeQuery,
    limit: usize,
) -> Result<Option<Vec<Checkpoint>>> {
    let key = query.task.as_deref().map(task_key);
    let (kind, prefix) = match (&key, query.about) {
        (Some(key), _) => (BY_TASK, task_prefix(key)),
        (None, Some(about)) => (BY_ABOUT, about_prefix(about)),
        (None, None) => return Ok(None),
    };
    if read.state(ns, INDEXED, "")?.is_none() {
        return Ok(None);
    }
    let mut found = Vec::new();
    let mut start = prefix.clone();
    'pages: loop {
        let page = read.state_range(ns, kind, &start, 256)?;
        let Some((last, _)) = page.last() else { break };
        start = format!("{last}\u{0}");
        for (entry, _) in &page {
            if !entry.starts_with(&prefix) {
                break 'pages;
            }
            let Some(id) = entry_id(entry) else { continue };
            let Some(node) = read.node(ns, id)?.filter(|node| node.has_label(CHECKPOINT)) else {
                continue;
            };
            let about = target(read, ns, id, ABOUT)?;
            let previous = target(read, ns, id, FOLLOWS)?;
            let checkpoint = of_node(&node, about, previous);
            if fits(&node, &checkpoint, key.as_deref(), query) {
                found.push(checkpoint);
                if found.len() >= limit {
                    break 'pages;
                }
            }
        }
        if page.len() < 256 {
            break;
        }
    }
    Ok(Some(found))
}

/// Every checkpoint that matches, newest first.
pub fn checkpoints(read: &ReadTx, ns: &str, query: &ResumeQuery) -> Result<Vec<Checkpoint>> {
    if let Some(mut found) = indexed(read, ns, query, usize::MAX)? {
        found.sort_by_key(|checkpoint| std::cmp::Reverse((checkpoint.at, checkpoint.id)));
        return Ok(found);
    }
    let key = query.task.as_deref().map(task_key);
    let mut found = Vec::new();
    let mut after = None;
    loop {
        let page = read.nodes_page(ns, Some(CHECKPOINT), after, 1_000)?;
        let Some(last) = page.last() else { break };
        after = Some(last.id);
        for node in page {
            if key
                .as_deref()
                .is_some_and(|key| node.prop("task_key").and_then(Value::as_str) != Some(key))
            {
                continue;
            }
            if query
                .agent
                .as_deref()
                .is_some_and(|agent| node.prop("agent").and_then(Value::as_str) != Some(agent))
            {
                continue;
            }
            let about = target(read, ns, node.id, ABOUT)?;
            let previous = target(read, ns, node.id, FOLLOWS)?;
            let checkpoint = of_node(&node, about, previous);
            if fits(&node, &checkpoint, key.as_deref(), query) {
                found.push(checkpoint);
            }
        }
    }
    found.sort_by_key(|checkpoint| std::cmp::Reverse((checkpoint.at, checkpoint.id)));
    Ok(found)
}

/// The latest checkpoint that matches.
pub fn resume(read: &ReadTx, ns: &str, query: &ResumeQuery) -> Result<Option<Checkpoint>> {
    if let Some(found) = indexed(read, ns, query, 1)? {
        return Ok(found.into_iter().next());
    }
    Ok(checkpoints(read, ns, query)?.into_iter().next())
}

/// The latest checkpoint of each task, newest first.
pub fn tasks(read: &ReadTx, ns: &str, query: &ResumeQuery) -> Result<Vec<Checkpoint>> {
    let mut seen = std::collections::HashSet::new();
    Ok(checkpoints(read, ns, query)?
        .into_iter()
        .filter(|checkpoint| seen.insert(task_key(&checkpoint.task)))
        .collect())
}

/// A node id written as text, if it is one.
pub(crate) fn parse_node(text: &str) -> Option<NodeId> {
    text.parse::<uuid::Uuid>().ok().map(NodeId::from)
}
