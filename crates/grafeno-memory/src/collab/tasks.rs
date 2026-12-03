//! Tasks and their leases.
//!
//! A task is reserved by one agent at a time through a **lease**: granted
//! for a while (bounded by the server's [`LeasePolicy`]), renewed by its
//! holder, and ended by release, completion, failure, cancellation or
//! expiry. Each lease carries a **fencing token**: a number taken from a
//! counter of the namespace that only goes up (it is durable and
//! replicated, so it keeps going up across restarts, owners and leader
//! changes). Every protected operation names the lease and its token, and
//! is refused when they are not the current ones: an agent whose lease
//! expired, or was ended, cannot change the task after someone else took
//! it, even if it does not know yet.
//!
//! Each transition is one function run inside one write transaction: it
//! reads the task, checks the principal, the session, the lease, the token,
//! the expected version and the expiry, and writes. The engine has one
//! writer at a time (on a cluster, the leader), so a check and its write
//! cannot be split by another transition: of many concurrent claims,
//! exactly one wins. The functions are safe to run again (the group-commit
//! writer may), because they check before they write.
//!
//! Expiry is evaluated against the server's clock (`now`, given by the
//! caller) on every claim and every operation: a lease past its time is
//! worth nothing, whether or not [`expire_due`] has recorded it yet.
//!
//! Tasks form a graph: a task may **depend on** others, required (it can
//! be claimed only once they are completed) or optional (an ordering hint).
//! A dependency that would close a cycle is refused. Tasks that can be
//! claimed now (pending, not held, every required dependency completed)
//! are kept in an index ordered by priority, then age, so
//! [`claim_next`] finds one without scanning the tasks. A claim also takes
//! the [resources](super::resources) the task declares, all or none.
//!
//! A holder may also block its task (with a reason; it waits for someone
//! to [`unblock`] it) or [`hand_off`] it to another agent, which keeps it
//! for that agent for a while.
//!
//! Records: the task in `state` (`collab.task`), its history
//! (`collab.task.event`), the leases by expiry (`collab.expiry`), the
//! claimable tasks (`collab.ready`), who depends on a task
//! (`collab.task.dependent`) and the namespace's fencing counter
//! (`collab.fence`); a `:Task` node, marked [`grafeno::PROTECTED`], is its
//! projection for GQ, recall and the palace, with a `depends_on` edge per
//! dependency.

use std::collections::{HashMap, HashSet};

use grafeno::{Error, NewEdge, NewNode, NodeId, ReadTx, Result, Timestamp, WriteTx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::identity::{Agent, Session, StateRead, load, open_session, store};
use super::resources::{self, Conflict, Need};
use super::{check_key, kinds};

/// The label of tasks' projection nodes.
pub const TASK: &str = "Task";

const SEP: char = '\u{1f}';
const MAX_TITLE: usize = 512;
const MAX_DESCRIPTION: usize = 8_192;
const MAX_REASON: usize = 256;
const MAX_REQUIRES: usize = 32;
/// Dependencies of one task.
pub const MAX_DEPENDENCIES: usize = 64;
/// Tasks visited, at most, to look for a cycle.
const MAX_WALK: usize = 10_000;
/// Ready tasks examined, at most, by one [`claim_next`].
pub const MAX_SCAN: usize = 1_024;
/// The label of dependency edges between task projections.
pub const DEPENDS_ON: &str = "depends_on";

/// How long leases may be, set by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeasePolicy {
    /// A claim that names no duration gets this, in seconds.
    pub default_secs: u64,
    pub min_secs: u64,
    /// A longer request gets this instead.
    pub max_secs: u64,
}

impl Default for LeasePolicy {
    fn default() -> Self {
        Self {
            default_secs: 900,
            min_secs: 5,
            max_secs: 24 * 3600,
        }
    }
}

impl LeasePolicy {
    /// The duration granted for `asked` seconds.
    pub fn grant(&self, asked: Option<u64>) -> u64 {
        asked.unwrap_or(self.default_secs).clamp(
            self.min_secs.max(1),
            self.max_secs.max(self.min_secs.max(1)),
        )
    }
}

/// Where a task stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Reserved,
    InProgress,
    Blocked,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Reserved => "reserved",
            Status::InProgress => "in_progress",
            Status::Blocked => "blocked",
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }

    /// Held by a lease.
    pub fn is_leased(self) -> bool {
        matches!(self, Status::Reserved | Status::InProgress)
    }

    /// Ended for good.
    pub fn is_final(self) -> bool {
        matches!(self, Status::Completed | Status::Cancelled)
    }
}

/// A lease on a task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub agent: String,
    pub session: String,
    pub account: String,
    pub fence: u64,
    pub granted_at: Timestamp,
    pub expires_at: Timestamp,
}

/// What happened to a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Created,
    Claimed,
    Started,
    Released,
    Completed,
    Failed,
    Cancelled,
    Expired,
    Blocked,
    Unblocked,
    HandedOff,
    /// A dependency was added.
    Depends,
    /// A required dependency was completed.
    DependencyMet,
    /// Resources reserved under the lease.
    Reserved,
    /// Resources given back under the lease.
    Freed,
    /// Its holder saved where the work stands.
    Checkpointed,
}

impl Event {
    pub fn as_str(self) -> &'static str {
        match self {
            Event::Created => "created",
            Event::Claimed => "claimed",
            Event::Started => "started",
            Event::Released => "released",
            Event::Completed => "completed",
            Event::Failed => "failed",
            Event::Cancelled => "cancelled",
            Event::Expired => "expired",
            Event::Blocked => "blocked",
            Event::Unblocked => "unblocked",
            Event::HandedOff => "handed_off",
            Event::Depends => "depends",
            Event::DependencyMet => "dependency_met",
            Event::Reserved => "reserved",
            Event::Freed => "freed",
            Event::Checkpointed => "checkpointed",
        }
    }
}

/// How the last lease ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub agent: String,
    /// The principal that held it.
    #[serde(default)]
    pub account: String,
    pub fence: u64,
    pub how: Event,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: Timestamp,
}

/// A task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub key: String,
    /// Its projection node.
    pub node: NodeId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// As recorded; see [`Task::status_at`] for what it is now.
    pub status: Status,
    /// Higher first.
    #[serde(default)]
    pub priority: i64,
    /// Capabilities an agent must have declared to claim it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// Goes up with every transition (not with a renewal).
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Ended>,
    /// The latest checkpoint named by a transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    /// Why it is where it is (a release's, failure's or cancellation's reason).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_by: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// Events recorded in its history.
    #[serde(default)]
    pub events: u64,
    /// The tasks it depends on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<Dependency>,
    /// Required dependencies not completed yet: it can be claimed at 0.
    #[serde(default)]
    pub waiting: u32,
    /// Resources a claim takes with the lease.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<Need>,
    /// Resources held under the current lease.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<Need>,
    /// Handed off: kept for one agent until a time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer: Option<Offer>,
    /// The room of the memory palace the work belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<NodeId>,
}

/// A task another depends on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "DependencyForm")]
pub struct Dependency {
    pub task: String,
    /// Optional: an ordering hint, not a condition to claim.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DependencyForm {
    Key(String),
    Full {
        task: String,
        #[serde(default)]
        optional: bool,
    },
}

impl From<DependencyForm> for Dependency {
    fn from(form: DependencyForm) -> Self {
        match form {
            DependencyForm::Key(task) => Dependency {
                task,
                optional: false,
            },
            DependencyForm::Full { task, optional } => Dependency { task, optional },
        }
    }
}

/// A task kept for one agent (handed off to it) until `until`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub agent: String,
    pub until: Timestamp,
}

impl Task {
    /// The lease, if it is still worth something at `now`.
    pub fn live_lease(&self, now: Timestamp) -> Option<&Lease> {
        self.lease.as_ref().filter(|lease| lease.expires_at > now)
    }

    /// Whether it can be claimed (by an agent with what it requires).
    pub fn is_ready(&self) -> bool {
        self.status == Status::Pending && self.lease.is_none() && self.waiting == 0
    }

    /// The agent it is kept for at `now`, if any.
    pub fn offered_to(&self, now: Timestamp) -> Option<&Offer> {
        self.offer.as_ref().filter(|offer| offer.until > now)
    }

    /// The status at `now`: a leased task whose lease expired is pending.
    pub fn status_at(&self, now: Timestamp) -> Status {
        if self.status.is_leased() && self.live_lease(now).is_none() {
            Status::Pending
        } else {
            self.status
        }
    }
}

/// What to create.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTask {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub requires: Vec<String>,
    /// Tasks it depends on (they must exist).
    #[serde(default)]
    pub depends_on: Vec<Dependency>,
    /// Resources a claim takes with the lease.
    #[serde(default)]
    pub resources: Vec<Need>,
    /// The room of the memory palace the work belongs to (it must be one).
    #[serde(default)]
    pub room: Option<NodeId>,
}

/// One entry of a task's history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub seq: u64,
    pub event: Event,
    pub at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    /// What else the event names: the dependency, the agent handed off to,
    /// the resources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
    /// The version the task reached.
    pub version: u64,
}

/// Why a transition was not made. Nothing was written.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Refusal {
    /// `unavailable` (another agent holds it or it is kept for one, or its
    /// status does not allow it), `version` (not the expected version),
    /// `capabilities` (the agent lacks some), `waiting` (required
    /// dependencies not completed), `resources` (another task holds one),
    /// `stale` (an older lease or token), `expired` (the lease ran out),
    /// `not_holder` (someone else's lease).
    pub code: &'static str,
    pub status: Status,
    pub version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fence: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// The required dependencies not completed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting_on: Vec<String>,
    /// Who holds the resources asked for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<Conflict>,
}

/// A transition made, or found already made (`again`: the same request
/// again, nothing written).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Done {
    pub task: Task,
    pub again: bool,
}

/// A transition's outcome: done, or refused for a reason the caller can act
/// on. Errors (`Err` of the outer result) are for bad input, missing tasks,
/// sessions or rights.
pub type Outcome = std::result::Result<Done, Refusal>;

fn refusal(task: &Task, code: &'static str, now: Timestamp) -> Refusal {
    let lease = task.live_lease(now);
    Refusal {
        code,
        status: task.status_at(now),
        version: task.version,
        owner: lease.map(|lease| lease.agent.clone()),
        expires_at: lease.map(|lease| lease.expires_at),
        fence: None,
        missing: Vec::new(),
        waiting_on: Vec::new(),
        conflicts: Vec::new(),
    }
}

fn check_text(what: &str, text: &str, max: usize) -> Result<()> {
    if text.len() > max {
        return Err(Error::Invalid(format!("{what}: at most {max} bytes")));
    }
    Ok(())
}

fn event_key(task: &str, seq: u64) -> String {
    format!("{task}{SEP}{seq:020}")
}

fn expiry_key(at: Timestamp, task: &str) -> String {
    // Microseconds since the epoch, offset to sort as unsigned.
    let micros = (at.as_micros() as i128 - i64::MIN as i128) as u128;
    format!("{micros:020}{SEP}{task}")
}

/// The next fencing token of the namespace.
fn next_fence(tx: &mut WriteTx, ns: &str) -> Result<u64> {
    let current = tx
        .state(ns, kinds::FENCE, "")?
        .and_then(|bytes| <[u8; 8]>::try_from(bytes.as_slice()).ok())
        .map_or(0, u64::from_le_bytes);
    let next = current + 1;
    tx.put_state(ns, kinds::FENCE, "", &next.to_le_bytes())?;
    Ok(next)
}

/// The last fencing token handed out in the namespace (0: none yet).
pub fn last_fence(read: &ReadTx, ns: &str) -> Result<u64> {
    Ok(read
        .state(ns, kinds::FENCE, "")?
        .and_then(|bytes| <[u8; 8]>::try_from(bytes.as_slice()).ok())
        .map_or(0, u64::from_le_bytes))
}

fn projection(task: &Task) -> serde_json::Map<String, Value> {
    let mut props = serde_json::Map::new();
    props.insert(grafeno::PROTECTED.into(), json!("task"));
    props.insert("name".into(), json!(task.title));
    props.insert("task".into(), json!(task.key));
    props.insert("status".into(), json!(task.status.as_str()));
    props.insert("priority".into(), json!(task.priority));
    props.insert("requires".into(), json!(task.requires));
    props.insert("version".into(), json!(task.version));
    props.insert("waiting".into(), json!(task.waiting));
    props.insert("ready".into(), json!(task.is_ready()));
    let lease = task.lease.as_ref();
    props.insert(
        "owner".into(),
        lease.map_or(Value::Null, |lease| json!(lease.agent)),
    );
    props.insert(
        "fence".into(),
        lease.map_or(Value::Null, |lease| json!(lease.fence)),
    );
    props.insert(
        "resources".into(),
        json!(task.held.iter().map(|need| &need.key).collect::<Vec<_>>()),
    );
    if let Some(room) = task.room {
        props.insert("room".into(), json!(room));
    }
    props.insert(
        "offered_to".into(),
        task.offer
            .as_ref()
            .map_or(Value::Null, |offer| json!(offer.agent)),
    );
    props
}

/// The key of a claimable task in the ready index: higher priority first,
/// then older first.
fn ready_key(task: &Task) -> String {
    let rank = (i64::MAX as i128 - task.priority as i128) as u128;
    let created = (task.created_at.as_micros() as i128 - i64::MIN as i128) as u128;
    format!("{rank:020}{SEP}{created:020}{SEP}{}", task.key)
}

/// What an event of the history records besides the task.
#[derive(Clone, Copy, Debug, Default)]
struct Step<'a> {
    agent: Option<&'a str>,
    fence: Option<u64>,
    checkpoint: Option<&'a str>,
    other: Option<&'a str>,
}

impl<'a> Step<'a> {
    fn by(agent: &'a str, fence: u64) -> Self {
        Step {
            agent: Some(agent),
            fence: Some(fence),
            ..Step::default()
        }
    }
}

/// Writes the task, its projection, its place in the ready index and an
/// event of its history.
fn save(
    tx: &mut WriteTx,
    ns: &str,
    task: &mut Task,
    event: Event,
    now: Timestamp,
    step: Step,
) -> Result<()> {
    task.updated_at = now;
    task.events += 1;
    let entry = HistoryEntry {
        seq: task.events,
        event,
        at: now,
        agent: step.agent.map(str::to_owned),
        fence: step.fence,
        reason: task.reason.clone(),
        checkpoint: step.checkpoint.map(str::to_owned),
        other: step.other.map(str::to_owned),
        version: task.version,
    };
    store(
        tx,
        ns,
        kinds::TASK_EVENT,
        &event_key(&task.key, entry.seq),
        &entry,
    )?;
    let props = projection(task);
    tx.collaborative(|tx| {
        if tx.node(ns, task.node)?.is_some() {
            tx.set_node_props(ns, task.node, props)
        } else {
            let mut new = NewNode::new(TASK).text(task.title.clone());
            new.props = props;
            task.node = tx.create_node(ns, new)?;
            Ok(())
        }
    })?;
    // What happened, on the task's entry of the change log (Phase 5).
    let mut said = grafeno::ChangeEvent::new(format!("task.{}", event.as_str()))
        .v(task.version)
        .key(task.key.clone())
        .agent(step.agent);
    if let Some(other) = step.other {
        said = said.other(other);
    }
    tx.annotate_node(ns, task.node, said)?;
    let ready = ready_key(task);
    if task.is_ready() {
        tx.put_state(ns, kinds::READY, &ready, task.key.as_bytes())?;
    } else {
        tx.delete_state(ns, kinds::READY, &ready)?;
    }
    store(tx, ns, kinds::TASK, &task.key, task)
}

fn set_expiry(
    tx: &mut WriteTx,
    ns: &str,
    task: &str,
    old: Option<Timestamp>,
    new: Option<Timestamp>,
) -> Result<()> {
    if old == new {
        return Ok(());
    }
    if let Some(old) = old {
        tx.delete_state(ns, kinds::EXPIRY, &expiry_key(old, task))?;
    }
    if let Some(new) = new {
        tx.put_state(ns, kinds::EXPIRY, &expiry_key(new, task), task.as_bytes())?;
    }
    Ok(())
}

fn load_task(read: &impl StateRead, ns: &str, key: &str) -> Result<Task> {
    load(read, ns, kinds::TASK, key)?.ok_or_else(|| Error::Invalid(format!("no task {key:?}")))
}

/// Creates a task, pending. Its dependencies must exist; its resources are
/// taken when it is claimed.
pub fn create(tx: &mut WriteTx, ns: &str, account: &str, new: &NewTask) -> Result<Task> {
    check_key("task", &new.key)?;
    check_text("title", &new.title, MAX_TITLE)?;
    if new.title.trim().is_empty() {
        return Err(Error::Invalid("a task needs a title".into()));
    }
    if let Some(description) = &new.description {
        check_text("description", description, MAX_DESCRIPTION)?;
    }
    if new.requires.len() > MAX_REQUIRES {
        return Err(Error::Invalid(format!(
            "at most {MAX_REQUIRES} requirements"
        )));
    }
    let mut requires = Vec::new();
    for capability in &new.requires {
        let capability = capability.trim().to_lowercase();
        check_key("capability", &capability)?;
        requires.push(capability);
    }
    requires.sort();
    requires.dedup();
    if new.depends_on.len() > MAX_DEPENDENCIES {
        return Err(Error::Invalid(format!(
            "at most {MAX_DEPENDENCIES} dependencies"
        )));
    }
    let resources = resources::normalize(&new.resources)?;
    if let Some(room) = new.room
        && !tx
            .node(ns, room)?
            .is_some_and(|node| node.has_label(crate::palace::ROOM))
    {
        return Err(Error::Invalid(format!("{room} is not a room of a palace")));
    }
    if load::<Task>(tx, ns, kinds::TASK, &new.key)?.is_some() {
        return Err(Error::Conflict(format!("task {:?} exists", new.key)));
    }
    // The dependencies, checked before anything is written. A new task
    // cannot close a cycle: nothing depends on it yet.
    let mut depends_on: Vec<Dependency> = Vec::new();
    let mut targets = Vec::new();
    let mut waiting = 0;
    for dependency in &new.depends_on {
        check_key("task", &dependency.task)?;
        if dependency.task == new.key {
            return Err(Error::Invalid("a task cannot depend on itself".into()));
        }
        if depends_on.iter().any(|known| known.task == dependency.task) {
            continue;
        }
        let target = load_task(tx, ns, &dependency.task)?;
        if !dependency.optional && target.status != Status::Completed {
            waiting += 1;
        }
        targets.push(target.node);
        depends_on.push(dependency.clone());
    }
    let now = Timestamp::now();
    let mut task = Task {
        key: new.key.clone(),
        node: NodeId::new(),
        title: new.title.trim().to_owned(),
        description: new.description.clone().filter(|d| !d.trim().is_empty()),
        status: Status::Pending,
        priority: new.priority,
        requires,
        version: 1,
        lease: None,
        last: None,
        checkpoint: None,
        reason: None,
        created_by: account.to_owned(),
        created_at: now,
        updated_at: now,
        events: 0,
        depends_on,
        waiting,
        resources,
        held: Vec::new(),
        offer: None,
        room: new.room,
    };
    save(tx, ns, &mut task, Event::Created, now, Step::default())?;
    if let Some(room) = task.room {
        tx.put_state(ns, kinds::ROOM, &room_key(room, &task.key), &[])?;
    }
    for (dependency, target) in task.depends_on.clone().iter().zip(targets) {
        link(tx, ns, &task, dependency, target)?;
    }
    Ok(task)
}

/// Records that `task` depends on `dependency` (whose node is `target`):
/// the reverse index and the projection's edge.
fn link(
    tx: &mut WriteTx,
    ns: &str,
    task: &Task,
    dependency: &Dependency,
    target: NodeId,
) -> Result<()> {
    tx.put_state(
        ns,
        kinds::DEPENDENT,
        &format!("{}{SEP}{}", dependency.task, task.key),
        &[],
    )?;
    let from = task.node;
    tx.collaborative(|tx| {
        if tx.node(ns, target)?.is_none() {
            return Ok(());
        }
        let edge = NewEdge::new(from, DEPENDS_ON, target)
            .prop(grafeno::PROTECTED, "depends_on")
            .prop("optional", dependency.optional);
        tx.create_edge(ns, edge).map(|_| ())
    })
}

/// The task `key`, if it exists.
pub fn get(read: &ReadTx, ns: &str, key: &str) -> Result<Option<Task>> {
    load(read, ns, kinds::TASK, key)
}

/// Up to `limit` tasks after the key `after`, in key order, with the
/// statuses in `statuses` at `now` (all when empty).
pub fn list(
    read: &ReadTx,
    ns: &str,
    statuses: &[Status],
    after: Option<&str>,
    limit: usize,
    now: Timestamp,
) -> Result<Vec<Task>> {
    let mut out = Vec::new();
    let mut from = after.map(|key| format!("{key}\u{0}"));
    // Pages of the task table, so that a filter that keeps few tasks reads
    // a bounded amount at a time.
    loop {
        let start = from.as_deref().unwrap_or("");
        let page = read.state_range(ns, kinds::TASK, start, 256)?;
        let Some((last, _)) = page.last() else { break };
        from = Some(format!("{last}\u{0}"));
        for (_, bytes) in &page {
            let task: Task = serde_json::from_slice(bytes)
                .map_err(|error| Error::Serialization(error.to_string()))?;
            if statuses.is_empty() || statuses.contains(&task.status_at(now)) {
                out.push(task);
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
        if page.len() < 256 {
            break;
        }
    }
    Ok(out)
}

/// Up to `limit` claimable tasks, from the ready index: higher priority
/// first, then older first. Tasks whose lease ran out appear once the
/// expiry is recorded ([`expire_due`], which [`claim_next`] runs first).
pub fn ready(read: &ReadTx, ns: &str, limit: usize) -> Result<Vec<Task>> {
    let mut out = Vec::new();
    for (entry, key) in read.state_range(ns, kinds::READY, "", limit)? {
        let key = String::from_utf8_lossy(&key);
        if let Some(task) = load::<Task>(read, ns, kinds::TASK, &key)?
            && task.is_ready()
            && ready_key(&task) == entry
        {
            out.push(task);
        }
    }
    Ok(out)
}

/// The history of the task `key`, oldest first, after the entry `after`.
pub fn history(
    read: &ReadTx,
    ns: &str,
    key: &str,
    after: u64,
    limit: usize,
) -> Result<Vec<HistoryEntry>> {
    let prefix = format!("{key}{SEP}");
    let start = event_key(key, after + 1);
    read.state_range(ns, kinds::TASK_EVENT, &start, limit)?
        .into_iter()
        .take_while(|(entry, _)| entry.starts_with(&prefix))
        .map(|(_, bytes)| {
            serde_json::from_slice(&bytes).map_err(|error| Error::Serialization(error.to_string()))
        })
        .collect()
}

/// Takes the task's lease away: its expiry entry and its resources go.
fn close_lease(tx: &mut WriteTx, ns: &str, task: &mut Task) -> Result<Option<Lease>> {
    let Some(lease) = task.lease.take() else {
        return Ok(None);
    };
    set_expiry(tx, ns, &task.key, Some(lease.expires_at), None)?;
    let held = std::mem::take(&mut task.held);
    resources::drop_holds(tx, ns, &task.key, &held)?;
    Ok(Some(lease))
}

fn ended(lease: &Lease, how: Event, reason: Option<&str>, at: Timestamp) -> Ended {
    Ended {
        agent: lease.agent.clone(),
        account: lease.account.clone(),
        fence: lease.fence,
        how,
        reason: reason.map(str::to_owned),
        at,
    }
}

/// Ends an expired lease in the record (when nothing else has yet).
fn settle_expired(tx: &mut WriteTx, ns: &str, task: &mut Task, now: Timestamp) -> Result<()> {
    if task
        .lease
        .as_ref()
        .is_none_or(|lease| lease.expires_at > now)
    {
        return Ok(());
    }
    let lease = close_lease(tx, ns, task)?.expect("checked");
    if task.status.is_leased() {
        task.status = Status::Pending;
    }
    task.reason = Some("expired".into());
    task.last = Some(ended(&lease, Event::Expired, None, lease.expires_at));
    task.version += 1;
    save(
        tx,
        ns,
        task,
        Event::Expired,
        now,
        Step::by(&lease.agent, lease.fence),
    )
}

/// What a claim asks for.
#[derive(Clone, Debug, Default)]
pub struct ClaimRequest<'a> {
    pub session: &'a str,
    /// Seconds; the policy's default when `None`.
    pub lease_secs: Option<u64>,
    /// Refused when the task is at another version.
    pub expected_version: Option<u64>,
}

fn capabilities(read: &impl StateRead, ns: &str, session: &Session) -> Result<Vec<String>> {
    let agent: Option<Agent> = load(read, ns, kinds::AGENT, &session.agent_id)?;
    Ok(agent.map(|agent| agent.capabilities).unwrap_or_default())
}

fn missing(task: &Task, has: &[String]) -> Vec<String> {
    task.requires
        .iter()
        .filter(|needed| !has.contains(needed))
        .cloned()
        .collect()
}

/// The required dependencies of `task` not completed.
fn waiting_on(read: &impl StateRead, ns: &str, task: &Task) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for dependency in task.depends_on.iter().filter(|d| !d.optional) {
        let done = load::<Task>(read, ns, kinds::TASK, &dependency.task)?
            .is_some_and(|target| target.status == Status::Completed);
        if !done {
            out.push(dependency.task.clone());
        }
    }
    Ok(out)
}

/// Grants `task` to the agent of `session`, after every check.
#[allow(clippy::too_many_arguments)]
fn grant(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    session: &Session,
    has: &[String],
    mut task: Task,
    request: &ClaimRequest,
    policy: &LeasePolicy,
    now: Timestamp,
) -> Result<Outcome> {
    if let Some(lease) = task.live_lease(now)
        && lease.session == session.id
    {
        return Ok(Ok(Done { task, again: true }));
    }
    if let Some(expected) = request.expected_version
        && expected != task.version
    {
        return Ok(Err(refusal(&task, "version", now)));
    }
    if task.status_at(now) != Status::Pending {
        return Ok(Err(refusal(&task, "unavailable", now)));
    }
    if let Some(offer) = task.offered_to(now)
        && offer.agent != session.agent_id
    {
        let mut refused = refusal(&task, "unavailable", now);
        refused.owner = Some(offer.agent.clone());
        refused.expires_at = Some(offer.until);
        return Ok(Err(refused));
    }
    let lacking = missing(&task, has);
    if !lacking.is_empty() {
        let mut refused = refusal(&task, "capabilities", now);
        refused.missing = lacking;
        return Ok(Err(refused));
    }
    if task.waiting > 0 {
        let mut refused = refusal(&task, "waiting", now);
        refused.waiting_on = waiting_on(tx, ns, &task)?;
        return Ok(Err(refused));
    }
    let conflicts = resources::conflicts(tx, ns, &task.key, &task.resources, now)?;
    if !conflicts.is_empty() {
        let mut refused = refusal(&task, "resources", now);
        refused.conflicts = conflicts;
        return Ok(Err(refused));
    }
    settle_expired(tx, ns, &mut task, now)?;
    let fence = next_fence(tx, ns)?;
    let secs = policy.grant(request.lease_secs);
    let lease = Lease {
        id: NodeId::new().to_string(),
        agent: session.agent_id.clone(),
        session: session.id.clone(),
        account: account.to_owned(),
        fence,
        granted_at: now,
        expires_at: after_secs(now, secs),
    };
    set_expiry(tx, ns, &task.key, None, Some(lease.expires_at))?;
    resources::hold(
        tx,
        ns,
        &task.key,
        fence,
        &session.agent_id,
        &task.resources,
        now,
    )?;
    task.held = task.resources.clone();
    task.lease = Some(lease);
    task.offer = None;
    task.status = Status::Reserved;
    task.reason = None;
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        Event::Claimed,
        now,
        Step::by(&session.agent_id, fence),
    )?;
    Ok(Ok(Done { task, again: false }))
}

fn after_secs(now: Timestamp, secs: u64) -> Timestamp {
    Timestamp::from_micros(
        now.as_micros()
            .saturating_add((secs as i64).saturating_mul(1_000_000)),
    )
}

/// Reserves the task `key` for the agent of `request.session` (a session
/// of `account`, open). Granted when the task is pending (or its lease
/// expired), not kept for another agent, the version is the expected one,
/// the agent has the capabilities it requires, its required dependencies
/// are completed and nobody holds its resources in the way; the lease
/// takes the resources. Claiming a task one's own session holds again
/// returns the same lease (`again`).
pub fn claim(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    key: &str,
    request: &ClaimRequest,
    policy: &LeasePolicy,
    now: Timestamp,
) -> Result<Outcome> {
    let session = open_session(tx, ns, account, request.session)?;
    let task = load_task(tx, ns, key)?;
    let has = if task.requires.is_empty() {
        Vec::new()
    } else {
        capabilities(tx, ns, &session)?
    };
    grant(tx, ns, account, &session, &has, task, request, policy, now)
}

/// What [`claim_next`] did.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Next {
    /// The task claimed, if one could be.
    pub done: Option<Done>,
    /// Ready tasks looked at.
    pub examined: usize,
}

/// Claims the first ready task the agent of `request.session` can take:
/// highest priority first, then oldest, skipping those it lacks
/// capabilities for, kept for another agent, or whose resources are held.
/// It looks at `scan` ready tasks at most (bounded by [`MAX_SCAN`]); it
/// records expired leases first (a few), so their tasks are found.
pub fn claim_next(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    request: &ClaimRequest,
    scan: usize,
    policy: &LeasePolicy,
    now: Timestamp,
) -> Result<Next> {
    let session = open_session(tx, ns, account, request.session)?;
    let has = capabilities(tx, ns, &session)?;
    expire_due(tx, ns, now, 64)?;
    let scan = scan.clamp(1, MAX_SCAN);
    let mut examined = 0;
    let mut from = String::new();
    while examined < scan {
        let want = (scan - examined).min(256);
        let page = tx.state_range(ns, kinds::READY, &from, want)?;
        let Some((last, _)) = page.last() else { break };
        from = format!("{last}\u{0}");
        let full = page.len() == want;
        for (entry, key) in page {
            examined += 1;
            let key = String::from_utf8_lossy(&key).into_owned();
            let task = match load::<Task>(tx, ns, kinds::TASK, &key)? {
                Some(task) if task.is_ready() && ready_key(&task) == entry => task,
                // Left behind: the task moved on.
                _ => {
                    tx.delete_state(ns, kinds::READY, &entry)?;
                    continue;
                }
            };
            if task
                .offered_to(now)
                .is_some_and(|offer| offer.agent != session.agent_id)
                || !missing(&task, &has).is_empty()
                || !resources::conflicts(tx, ns, &task.key, &task.resources, now)?.is_empty()
            {
                continue;
            }
            let request = ClaimRequest {
                expected_version: None,
                ..request.clone()
            };
            if let Ok(done) = grant(tx, ns, account, &session, &has, task, &request, policy, now)? {
                return Ok(Next {
                    done: Some(done),
                    examined,
                });
            }
        }
        if !full {
            break;
        }
    }
    Ok(Next {
        done: None,
        examined,
    })
}

/// Who presents a lease.
#[derive(Clone, Copy, Debug)]
pub struct Holder<'a> {
    pub account: &'a str,
    pub lease: &'a str,
    pub fence: u64,
}

/// Checks that `holder` holds the task's live lease. `Ok(None)`: it does.
/// `Ok(Some(refusal))`: it does not (stale, expired, someone else's).
fn check_holder(task: &Task, holder: &Holder, now: Timestamp) -> Option<Refusal> {
    let Some(lease) = &task.lease else {
        let mut refused = refusal(task, "stale", now);
        refused.fence = task.last.as_ref().map(|last| last.fence);
        return Some(refused);
    };
    if lease.fence != holder.fence || lease.id != holder.lease {
        let mut refused = refusal(
            task,
            if holder.fence < lease.fence {
                "stale"
            } else {
                "not_holder"
            },
            now,
        );
        refused.fence = Some(lease.fence);
        return Some(refused);
    }
    if lease.account != holder.account {
        return Some(refusal(task, "not_holder", now));
    }
    if lease.expires_at <= now {
        return Some(refusal(task, "expired", now));
    }
    None
}

/// Checks that `holder` holds the task's live lease, for an operation that
/// changes something about the task elsewhere (a checkpoint, a resource).
pub fn check_lease(
    read: &ReadTx,
    ns: &str,
    key: &str,
    holder: &Holder,
    now: Timestamp,
) -> Result<std::result::Result<Task, Refusal>> {
    let task = load_task(read, ns, key)?;
    Ok(match check_holder(&task, holder, now) {
        None => Ok(task),
        Some(refused) => Err(refused),
    })
}

/// Extends the holder's lease by `lease_secs` from `now` (bounded by the
/// policy); with `start`, also marks the task in progress. A renewal is not
/// a transition: no new version, no history entry, no change to the
/// projection (unless `start` changes the status).
#[allow(clippy::too_many_arguments)]
pub fn renew(
    tx: &mut WriteTx,
    ns: &str,
    key: &str,
    holder: &Holder,
    lease_secs: Option<u64>,
    start: bool,
    policy: &LeasePolicy,
    now: Timestamp,
) -> Result<Outcome> {
    let mut task = load_task(tx, ns, key)?;
    if let Some(refused) = check_holder(&task, holder, now) {
        return Ok(Err(refused));
    }
    let secs = policy.grant(lease_secs);
    let lease = task.lease.as_mut().expect("checked");
    let old = lease.expires_at;
    lease.expires_at = after_secs(now, secs);
    let new = lease.expires_at;
    let (agent, fence) = (lease.agent.clone(), lease.fence);
    set_expiry(tx, ns, key, Some(old), Some(new))?;
    if start && task.status == Status::Reserved {
        task.status = Status::InProgress;
        task.version += 1;
        save(
            tx,
            ns,
            &mut task,
            Event::Started,
            now,
            Step::by(&agent, fence),
        )?;
    } else {
        store(tx, ns, kinds::TASK, key, &task)?;
    }
    Ok(Ok(Done { task, again: false }))
}

/// How a lease ends by its holder's hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Given back: the task is pending again, for anyone.
    Release,
    /// Done.
    Complete,
    /// Could not be done: failed, until someone [`unblock`]s it.
    Fail,
    /// Cannot go on for now (the reason says why): blocked, until someone
    /// [`unblock`]s it.
    Block,
}

impl End {
    fn event(self) -> Event {
        match self {
            End::Release => Event::Released,
            End::Complete => Event::Completed,
            End::Fail => Event::Failed,
            End::Block => Event::Blocked,
        }
    }

    fn status(self) -> Status {
        match self {
            End::Release => Status::Pending,
            End::Complete => Status::Completed,
            End::Fail => Status::Failed,
            End::Block => Status::Blocked,
        }
    }
}

/// Ends the holder's lease: released, completed, failed or blocked, with a
/// reason and the checkpoint to take the work up from; its resources are
/// given back. Completing a task counts it done for the tasks that depend
/// on it. The same request again (the lease already ended this way) is
/// `again`, nothing written; an older lease or token is refused (`stale`)
/// and changes nothing.
#[allow(clippy::too_many_arguments)]
pub fn end(
    tx: &mut WriteTx,
    ns: &str,
    key: &str,
    holder: &Holder,
    how: End,
    reason: Option<&str>,
    checkpoint: Option<&str>,
    now: Timestamp,
) -> Result<Outcome> {
    check_reason(reason, checkpoint)?;
    let mut task = load_task(tx, ns, key)?;
    if let Some(done) = again(&task, holder, how.event()) {
        return Ok(Ok(Done { task, again: done }));
    }
    if let Some(refused) = check_holder(&task, holder, now) {
        return Ok(Err(refused));
    }
    let lease = close_lease(tx, ns, &mut task)?.expect("checked");
    task.status = how.status();
    task.reason = reason.map(str::to_owned);
    if let Some(checkpoint) = checkpoint {
        task.checkpoint = Some(checkpoint.to_owned());
    }
    task.last = Some(ended(&lease, how.event(), reason, now));
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        how.event(),
        now,
        Step {
            checkpoint,
            ..Step::by(&lease.agent, lease.fence)
        },
    )?;
    if how == End::Complete {
        met(tx, ns, &task.key, now)?;
    }
    Ok(Ok(Done { task, again: false }))
}

fn check_reason(reason: Option<&str>, checkpoint: Option<&str>) -> Result<()> {
    if let Some(reason) = reason {
        check_text("reason", reason, MAX_REASON)?;
    }
    if let Some(checkpoint) = checkpoint {
        check_text("checkpoint", checkpoint, MAX_REASON)?;
    }
    Ok(())
}

/// Whether the lease already ended this way (the same request again).
fn again(task: &Task, holder: &Holder, how: Event) -> Option<bool> {
    let last = task.last.as_ref()?;
    (task.lease.is_none() && last.fence == holder.fence && last.how == how).then_some(true)
}

/// `completed` was completed: the tasks that require it wait for one less.
fn met(tx: &mut WriteTx, ns: &str, completed: &str, now: Timestamp) -> Result<()> {
    let prefix = format!("{completed}{SEP}");
    let mut from = prefix.clone();
    loop {
        let page = tx.state_range(ns, kinds::DEPENDENT, &from, 256)?;
        let mine: Vec<String> = page
            .iter()
            .take_while(|(entry, _)| entry.starts_with(&prefix))
            .map(|(entry, _)| entry[prefix.len()..].to_owned())
            .collect();
        let more = mine.len() == 256;
        if let Some(last) = mine.last() {
            from = format!("{prefix}{last}\u{0}");
        }
        for key in mine {
            let Some(mut task) = load::<Task>(tx, ns, kinds::TASK, &key)? else {
                continue;
            };
            let required = task
                .depends_on
                .iter()
                .any(|d| d.task == completed && !d.optional);
            if !required || task.waiting == 0 {
                continue;
            }
            task.waiting -= 1;
            task.version += 1;
            save(
                tx,
                ns,
                &mut task,
                Event::DependencyMet,
                now,
                Step {
                    other: Some(completed),
                    ..Step::default()
                },
            )?;
        }
        if !more {
            return Ok(());
        }
    }
}

/// Makes the task `key` depend on `on` (required unless `optional`).
/// Allowed to the task's creator and to `admin`, while nobody holds it and
/// it is not ended for good. Refused (`Conflict`) when `on` already depends
/// on `key`, directly or not: no cycle can be made. Saying it again is
/// `again`; changing `optional` updates it.
#[allow(clippy::too_many_arguments)]
pub fn depend(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    admin: bool,
    key: &str,
    on: &str,
    optional: bool,
    now: Timestamp,
) -> Result<Outcome> {
    check_key("task", on)?;
    if key == on {
        return Err(Error::Invalid("a task cannot depend on itself".into()));
    }
    let mut task = load_task(tx, ns, key)?;
    if task.created_by != account && !admin {
        return Err(Error::Forbidden(format!(
            "only the task's creator or an administrator may change what {key:?} depends on"
        )));
    }
    let target = load_task(tx, ns, on)?;
    let counts = |optional: bool| !optional && target.status != Status::Completed;
    let known = task.depends_on.iter().position(|d| d.task == on);
    if let Some(at) = known
        && task.depends_on[at].optional == optional
    {
        return Ok(Ok(Done { task, again: true }));
    }
    if task.status_at(now).is_leased() || task.status.is_final() {
        return Ok(Err(refusal(&task, "unavailable", now)));
    }
    let dependency = Dependency {
        task: on.to_owned(),
        optional,
    };
    match known {
        Some(at) => {
            match (counts(task.depends_on[at].optional), counts(optional)) {
                (false, true) => task.waiting += 1,
                (true, false) => task.waiting = task.waiting.saturating_sub(1),
                _ => {}
            }
            task.depends_on[at].optional = optional;
        }
        None => {
            if task.depends_on.len() >= MAX_DEPENDENCIES {
                return Err(Error::Invalid(format!(
                    "at most {MAX_DEPENDENCIES} dependencies"
                )));
            }
            if let Some(path) = path_between(tx, ns, on, key)? {
                return Err(Error::Conflict(format!(
                    "{key:?} cannot depend on {on:?}: that would close the cycle {key} → {}",
                    path.join(" → ")
                )));
            }
            if counts(optional) {
                task.waiting += 1;
            }
            task.depends_on.push(dependency.clone());
        }
    }
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        Event::Depends,
        now,
        Step {
            other: Some(on),
            ..Step::default()
        },
    )?;
    if known.is_none() {
        link(tx, ns, &task, &dependency, target.node)?;
    }
    Ok(Ok(Done { task, again: false }))
}

/// A chain of dependencies from `from` to `to` (both included), if there
/// is one. Looks at [`MAX_WALK`] tasks at most.
fn path_between(
    read: &impl StateRead,
    ns: &str,
    from: &str,
    to: &str,
) -> Result<Option<Vec<String>>> {
    // Depth first, remembering how each task was reached.
    let mut parent: HashMap<String, String> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::from([from.to_owned()]);
    let mut stack: Vec<String> = vec![from.to_owned()];
    while let Some(last) = stack.pop() {
        if last == to {
            let mut path = vec![last];
            while let Some(up) = parent.get(path.last().expect("never empty")) {
                path.push(up.clone());
            }
            path.reverse();
            return Ok(Some(path));
        }
        let Some(task) = load::<Task>(read, ns, kinds::TASK, &last)? else {
            continue;
        };
        for dependency in task.depends_on {
            if seen.insert(dependency.task.clone()) {
                if seen.len() > MAX_WALK {
                    return Err(Error::Invalid(format!(
                        "the dependencies of {from:?} reach more than {MAX_WALK} tasks: too many to check for a cycle"
                    )));
                }
                parent.insert(dependency.task.clone(), last.clone());
                stack.push(dependency.task);
            }
        }
    }
    Ok(None)
}

/// Hands the holder's task off to the agent `to`: the lease ends (its
/// resources are given back) and the task is kept for `to` for
/// `offer_secs`, then for anyone. `to` must be registered and have what
/// the task requires. The work is taken up from `checkpoint`.
#[allow(clippy::too_many_arguments)]
pub fn hand_off(
    tx: &mut WriteTx,
    ns: &str,
    key: &str,
    holder: &Holder,
    to: &str,
    reason: Option<&str>,
    checkpoint: Option<&str>,
    offer_secs: u64,
    now: Timestamp,
) -> Result<Outcome> {
    check_reason(reason, checkpoint)?;
    check_key("agent", to)?;
    let mut task = load_task(tx, ns, key)?;
    if let Some(done) = again(&task, holder, Event::HandedOff) {
        return Ok(Ok(Done { task, again: done }));
    }
    if let Some(refused) = check_holder(&task, holder, now) {
        return Ok(Err(refused));
    }
    let Some(agent) = load::<Agent>(tx, ns, kinds::AGENT, to)? else {
        return Err(Error::Invalid(format!("no agent {to:?}")));
    };
    let lacking = missing(&task, &agent.capabilities);
    if !lacking.is_empty() {
        let mut refused = refusal(&task, "capabilities", now);
        refused.missing = lacking;
        return Ok(Err(refused));
    }
    let lease = close_lease(tx, ns, &mut task)?.expect("checked");
    task.status = Status::Pending;
    task.reason = reason.map(str::to_owned);
    if let Some(checkpoint) = checkpoint {
        task.checkpoint = Some(checkpoint.to_owned());
    }
    task.offer = Some(Offer {
        agent: to.to_owned(),
        until: after_secs(now, offer_secs.max(1)),
    });
    task.last = Some(ended(&lease, Event::HandedOff, reason, now));
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        Event::HandedOff,
        now,
        Step {
            checkpoint,
            other: Some(to),
            ..Step::by(&lease.agent, lease.fence)
        },
    )?;
    Ok(Ok(Done { task, again: false }))
}

/// Sets a blocked or failed task pending again. Allowed to its creator, to
/// `admin` and to the principal whose lease blocked or failed it.
pub fn unblock(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    admin: bool,
    key: &str,
    reason: Option<&str>,
    now: Timestamp,
) -> Result<Outcome> {
    check_reason(reason, None)?;
    let mut task = load_task(tx, ns, key)?;
    let last_holder = task
        .last
        .as_ref()
        .is_some_and(|last| last.account == account);
    if task.created_by != account && !admin && !last_holder {
        return Err(Error::Forbidden(format!(
            "only the task's creator, its last holder or an administrator may unblock {key:?}"
        )));
    }
    match task.status_at(now) {
        Status::Blocked | Status::Failed => {}
        Status::Pending
            if task
                .last
                .as_ref()
                .is_some_and(|last| last.how == Event::Blocked || last.how == Event::Failed) =>
        {
            return Ok(Ok(Done { task, again: true }));
        }
        _ => return Ok(Err(refusal(&task, "unavailable", now))),
    }
    task.status = Status::Pending;
    task.reason = reason.map(str::to_owned);
    task.version += 1;
    save(tx, ns, &mut task, Event::Unblocked, now, Step::default())?;
    Ok(Ok(Done { task, again: false }))
}

/// Reserves `needs` for the holder's lease, besides what the task holds
/// already (a shared hold becomes exclusive if asked): all of them, or
/// none and a `resources` refusal naming who is in the way.
pub fn reserve(
    tx: &mut WriteTx,
    ns: &str,
    key: &str,
    holder: &Holder,
    needs: &[Need],
    now: Timestamp,
) -> Result<Outcome> {
    let needs = resources::normalize(needs)?;
    let mut task = load_task(tx, ns, key)?;
    if let Some(refused) = check_holder(&task, holder, now) {
        return Ok(Err(refused));
    }
    let new: Vec<Need> = needs
        .into_iter()
        .filter(|need| {
            !task.held.iter().any(|held| {
                held.key == need.key
                    && (held.mode == need.mode || held.mode == resources::Mode::Exclusive)
            })
        })
        .collect();
    if new.is_empty() {
        return Ok(Ok(Done { task, again: true }));
    }
    let mut all = task.held.clone();
    all.extend(new.iter().cloned());
    let all = resources::normalize(&all)?;
    let conflicts = resources::conflicts(tx, ns, &task.key, &new, now)?;
    if !conflicts.is_empty() {
        let mut refused = refusal(&task, "resources", now);
        refused.conflicts = conflicts;
        return Ok(Err(refused));
    }
    let lease = task.lease.clone().expect("checked");
    resources::hold(tx, ns, &task.key, lease.fence, &lease.agent, &new, now)?;
    task.held = all;
    task.version += 1;
    let names = new
        .iter()
        .map(|need| need.key.as_str())
        .collect::<Vec<_>>()
        .join(",");
    save(
        tx,
        ns,
        &mut task,
        Event::Reserved,
        now,
        Step {
            other: Some(&names),
            ..Step::by(&lease.agent, lease.fence)
        },
    )?;
    Ok(Ok(Done { task, again: false }))
}

/// Gives back the resources `keys` held under the holder's lease (all of
/// them when `keys` is empty).
pub fn free(
    tx: &mut WriteTx,
    ns: &str,
    key: &str,
    holder: &Holder,
    keys: &[String],
    now: Timestamp,
) -> Result<Outcome> {
    let mut task = load_task(tx, ns, key)?;
    if let Some(refused) = check_holder(&task, holder, now) {
        return Ok(Err(refused));
    }
    let (gone, kept): (Vec<Need>, Vec<Need>) = std::mem::take(&mut task.held)
        .into_iter()
        .partition(|need| keys.is_empty() || keys.contains(&need.key));
    task.held = kept;
    if gone.is_empty() {
        return Ok(Ok(Done { task, again: true }));
    }
    resources::drop_holds(tx, ns, &task.key, &gone)?;
    let lease = task.lease.clone().expect("checked");
    task.version += 1;
    let names = gone
        .iter()
        .map(|need| need.key.as_str())
        .collect::<Vec<_>>()
        .join(",");
    save(
        tx,
        ns,
        &mut task,
        Event::Freed,
        now,
        Step {
            other: Some(&names),
            ..Step::by(&lease.agent, lease.fence)
        },
    )?;
    Ok(Ok(Done { task, again: false }))
}

/// Cancels the task `key`: allowed to its creator and to `admin`, whoever
/// holds it (the lease ends, its token is worth nothing after). A
/// cancelled task stays cancelled; cancelling it again is `again`. Tasks
/// that require it keep waiting: someone must decide what they do instead.
pub fn cancel(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    admin: bool,
    key: &str,
    reason: Option<&str>,
    now: Timestamp,
) -> Result<Outcome> {
    check_reason(reason, None)?;
    let mut task = load_task(tx, ns, key)?;
    if task.created_by != account && !admin {
        return Err(Error::Forbidden(format!(
            "only the task's creator or an administrator may cancel {key:?}"
        )));
    }
    if task.status == Status::Cancelled {
        return Ok(Ok(Done { task, again: true }));
    }
    let lease = close_lease(tx, ns, &mut task)?;
    if let Some(lease) = &lease {
        task.last = Some(ended(lease, Event::Cancelled, reason, now));
    }
    task.status = Status::Cancelled;
    task.offer = None;
    task.reason = reason.map(str::to_owned);
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        Event::Cancelled,
        now,
        Step {
            fence: lease.map(|lease| lease.fence),
            ..Step::default()
        },
    )?;
    Ok(Ok(Done { task, again: false }))
}

/// Records the leases that ran out by `now` (at most `limit`): their tasks
/// become pending, with an `expired` history entry, and their resources
/// are given back. Leases are worth nothing past their time whether or not
/// this runs; it brings the records, the projections and the history up
/// to date.
pub fn expire_due(tx: &mut WriteTx, ns: &str, now: Timestamp, limit: usize) -> Result<Vec<String>> {
    let due: Vec<(String, String)> = tx
        .state_entries(ns, kinds::EXPIRY, "", limit)?
        .into_iter()
        .map(|(entry, task)| (entry, String::from_utf8_lossy(&task).into_owned()))
        .take_while(|(entry, _)| entry[..20] <= expiry_key(now, "")[..20])
        .collect();
    let mut expired = Vec::new();
    for (entry, key) in due {
        match load::<Task>(tx, ns, kinds::TASK, &key)? {
            Some(mut task)
                if task
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.expires_at <= now) =>
            {
                settle_expired(tx, ns, &mut task, now)?;
                expired.push(key);
            }
            // An entry left behind: the lease moved on.
            _ => {
                tx.delete_state(ns, kinds::EXPIRY, &entry)?;
            }
        }
    }
    Ok(expired)
}

fn room_key(room: NodeId, task: &str) -> String {
    format!("{room}{SEP}{task}")
}

/// Up to `limit` tasks of the room `room` with the statuses in `statuses`
/// at `now` (all when empty), in key order.
pub fn in_room(
    read: &ReadTx,
    ns: &str,
    room: NodeId,
    statuses: &[Status],
    limit: usize,
    now: Timestamp,
) -> Result<Vec<Task>> {
    let mut out = Vec::new();
    let prefix = format!("{room}{SEP}");
    let mut start = prefix.clone();
    'pages: loop {
        let page = read.state_range(ns, kinds::ROOM, &start, 256)?;
        let Some((last, _)) = page.last() else { break };
        start = format!("{last}\u{0}");
        for (entry, _) in &page {
            let Some(key) = entry.strip_prefix(&prefix) else {
                break 'pages;
            };
            if let Some(task) = load::<Task>(read, ns, kinds::TASK, key)?
                && (statuses.is_empty() || statuses.contains(&task.status_at(now)))
            {
                out.push(task);
                if out.len() >= limit {
                    break 'pages;
                }
            }
        }
        if page.len() < 256 {
            break;
        }
    }
    Ok(out)
}

/// Saves where the work on `key` stands, by the holder of its lease: a
/// checkpoint of the task (its `task` is the task's key) with the lease,
/// session and agent filled in, which the task then points at. Refused,
/// with nothing written, to anyone but the live lease's holder.
pub fn checkpoint(
    tx: &mut WriteTx,
    ns: &str,
    key: &str,
    holder: &Holder,
    mut new: crate::checkpoint::NewCheckpoint,
    now: Timestamp,
) -> Result<std::result::Result<(Done, NodeId), Refusal>> {
    let mut task = load_task(tx, ns, key)?;
    if let Some(refused) = check_holder(&task, holder, now) {
        return Ok(Err(refused));
    }
    let lease = task.lease.clone().expect("checked");
    new.task = task.key.clone();
    new.work = Some(task.key.clone());
    new.lease = Some(lease.id.clone());
    new.session = Some(lease.session.clone());
    new.agent = Some(lease.agent.clone());
    if new.room.is_none() {
        new.room = task.room;
    }
    let id = crate::checkpoint::save_checkpoint(tx, ns, new)?;
    let id_text = id.to_string();
    task.checkpoint = Some(id_text.clone());
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        Event::Checkpointed,
        now,
        Step {
            agent: Some(&lease.agent),
            fence: Some(lease.fence),
            checkpoint: Some(&id_text),
            other: None,
        },
    )?;
    Ok(Ok((Done { task, again: false }, id)))
}

/// What an agent needs to go on with a task: the task, its latest
/// checkpoint (the one it points at, else the latest saved for it), and
/// the end of its history.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Resumed {
    pub task: Task,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<crate::checkpoint::Checkpoint>,
    pub history: Vec<HistoryEntry>,
}

/// The task `key` as another agent takes it up: see [`Resumed`]; the
/// last `history` events of its history.
pub fn resume(read: &ReadTx, ns: &str, key: &str, history_len: usize) -> Result<Resumed> {
    let task = load_task(read, ns, key)?;
    let pointed = task
        .checkpoint
        .as_deref()
        .and_then(crate::checkpoint::parse_node)
        .map(|id| crate::checkpoint::checkpoint(read, ns, id))
        .transpose()?
        .flatten();
    let checkpoint = match pointed {
        Some(found) => Some(found),
        None => crate::checkpoint::resume(
            read,
            ns,
            &crate::checkpoint::ResumeQuery {
                task: Some(task.key.clone()),
                ..Default::default()
            },
        )?,
    };
    let history = self::history(
        read,
        ns,
        key,
        task.events.saturating_sub(history_len as u64),
        history_len,
    )?;
    Ok(Resumed {
        task,
        checkpoint,
        history,
    })
}

/// When the next lease of the namespace runs out, if any is held.
/// Up to `limit` tasks whose live lease `agent` holds at `now`, read from
/// the expiry index (the leases granted), at most [`HELD_SCAN`] entries of
/// it; the flag says the scan stopped there.
pub fn held_by(
    read: &ReadTx,
    ns: &str,
    agent: &str,
    limit: usize,
    now: Timestamp,
) -> Result<(Vec<Task>, bool)> {
    let entries = read.state_entries(ns, kinds::EXPIRY, "", HELD_SCAN + 1)?;
    let cut = entries.len() > HELD_SCAN;
    let mut out = Vec::new();
    for (_, key) in entries.into_iter().take(HELD_SCAN) {
        let key = String::from_utf8_lossy(&key);
        if let Some(task) = load::<Task>(read, ns, kinds::TASK, &key)?
            && task
                .live_lease(now)
                .is_some_and(|lease| lease.agent == agent)
            && !out.iter().any(|held: &Task| held.key == task.key)
        {
            out.push(task);
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok((out, cut))
}

/// At most this many leases read by [`held_by`].
pub const HELD_SCAN: usize = 10_000;

pub fn next_expiry(read: &ReadTx, ns: &str) -> Result<Option<Timestamp>> {
    Ok(read
        .state_entries(ns, kinds::EXPIRY, "", 1)?
        .first()
        .and_then(|(entry, _)| entry.split(SEP).next()?.parse::<u128>().ok())
        .map(|micros| Timestamp::from_micros((micros as i128 + i64::MIN as i128) as i64)))
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
