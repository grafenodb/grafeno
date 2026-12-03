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
//! Records: the task in `state` (`collab.task`), its history
//! (`collab.task.event`), the leases by expiry (`collab.expiry`) and the
//! namespace's fencing counter (`collab.fence`); a `:Task` node, marked
//! [`grafeno::PROTECTED`], is its projection for GQ, recall and the palace.

use grafeno::{Error, NewNode, NodeId, ReadTx, Result, Timestamp, WriteTx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::identity::{Agent, StateRead, load, open_session, store};
use super::{check_key, kinds};

/// The label of tasks' projection nodes.
pub const TASK: &str = "Task";

const SEP: char = '\u{1f}';
const MAX_TITLE: usize = 512;
const MAX_DESCRIPTION: usize = 8_192;
const MAX_REASON: usize = 256;
const MAX_REQUIRES: usize = 32;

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
        }
    }
}

/// How the last lease ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub agent: String,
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
}

impl Task {
    /// The lease, if it is still worth something at `now`.
    pub fn live_lease(&self, now: Timestamp) -> Option<&Lease> {
        self.lease.as_ref().filter(|lease| lease.expires_at > now)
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
    /// The version the task reached.
    pub version: u64,
}

/// Why a transition was not made. Nothing was written.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Refusal {
    /// `unavailable` (another agent holds it, or its status does not allow
    /// it), `version` (not the expected version), `capabilities` (the
    /// agent lacks some), `stale` (an older lease or token), `expired` (the
    /// lease ran out), `not_holder` (someone else's lease).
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
    let lease = task.lease.as_ref();
    props.insert(
        "owner".into(),
        lease.map_or(Value::Null, |lease| json!(lease.agent)),
    );
    props.insert(
        "fence".into(),
        lease.map_or(Value::Null, |lease| json!(lease.fence)),
    );
    props
}

/// Writes the task, its projection and an event of its history.
fn save(
    tx: &mut WriteTx,
    ns: &str,
    task: &mut Task,
    event: Event,
    now: Timestamp,
    agent: Option<&str>,
    fence: Option<u64>,
    checkpoint: Option<&str>,
) -> Result<()> {
    task.updated_at = now;
    task.events += 1;
    let entry = HistoryEntry {
        seq: task.events,
        event,
        at: now,
        agent: agent.map(str::to_owned),
        fence,
        reason: task.reason.clone(),
        checkpoint: checkpoint.map(str::to_owned),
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

/// Creates a task, pending.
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
    if load::<Task>(tx, ns, kinds::TASK, &new.key)?.is_some() {
        return Err(Error::Conflict(format!("task {:?} exists", new.key)));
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
    };
    save(tx, ns, &mut task, Event::Created, now, None, None, None)?;
    Ok(task)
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

/// Ends an expired lease in the record (when nothing else has yet).
fn settle_expired(tx: &mut WriteTx, ns: &str, task: &mut Task, now: Timestamp) -> Result<()> {
    let Some(lease) = task.lease.clone() else {
        return Ok(());
    };
    if lease.expires_at > now {
        return Ok(());
    }
    set_expiry(tx, ns, &task.key, Some(lease.expires_at), None)?;
    task.lease = None;
    if task.status.is_leased() {
        task.status = Status::Pending;
    }
    task.reason = Some("expired".into());
    task.last = Some(Ended {
        agent: lease.agent.clone(),
        fence: lease.fence,
        how: Event::Expired,
        reason: None,
        at: lease.expires_at,
    });
    task.version += 1;
    save(
        tx,
        ns,
        task,
        Event::Expired,
        now,
        Some(&lease.agent),
        Some(lease.fence),
        None,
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

/// Reserves the task `key` for the agent of `request.session` (a session
/// of `account`, open). Granted when the task is pending (or its lease
/// expired), the version is the expected one and the agent has the
/// capabilities it requires. Claiming a task one's own session holds again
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
    let mut task = load_task(tx, ns, key)?;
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
    if !task.requires.is_empty() {
        let agent: Option<Agent> = load(tx, ns, kinds::AGENT, &session.agent_id)?;
        let has = agent.map(|agent| agent.capabilities).unwrap_or_default();
        let missing: Vec<String> = task
            .requires
            .iter()
            .filter(|needed| !has.contains(needed))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let mut refused = refusal(&task, "capabilities", now);
            refused.missing = missing;
            return Ok(Err(refused));
        }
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
        expires_at: Timestamp::from_micros(now.as_micros().saturating_add(secs as i64 * 1_000_000)),
    };
    set_expiry(tx, ns, key, None, Some(lease.expires_at))?;
    task.lease = Some(lease);
    task.status = Status::Reserved;
    task.reason = None;
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        Event::Claimed,
        now,
        Some(&session.agent_id),
        Some(fence),
        None,
    )?;
    Ok(Ok(Done { task, again: false }))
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
    lease.expires_at =
        Timestamp::from_micros(now.as_micros().saturating_add(secs as i64 * 1_000_000));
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
            Some(&agent),
            Some(fence),
            None,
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
    /// Could not be done: failed, until someone sets it pending again.
    Fail,
}

impl End {
    fn event(self) -> Event {
        match self {
            End::Release => Event::Released,
            End::Complete => Event::Completed,
            End::Fail => Event::Failed,
        }
    }

    fn status(self) -> Status {
        match self {
            End::Release => Status::Pending,
            End::Complete => Status::Completed,
            End::Fail => Status::Failed,
        }
    }
}

/// Ends the holder's lease: released, completed or failed, with a reason
/// and the checkpoint to take the work up from. The same request again
/// (the lease already ended this way) is `again`, nothing written; an
/// older lease or token is refused (`stale`) and changes nothing.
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
    if let Some(reason) = reason {
        check_text("reason", reason, MAX_REASON)?;
    }
    if let Some(checkpoint) = checkpoint {
        check_text("checkpoint", checkpoint, MAX_REASON)?;
    }
    let mut task = load_task(tx, ns, key)?;
    if task.lease.is_none()
        && let Some(last) = &task.last
        && last.fence == holder.fence
        && last.how == how.event()
    {
        return Ok(Ok(Done { task, again: true }));
    }
    if let Some(refused) = check_holder(&task, holder, now) {
        return Ok(Err(refused));
    }
    let lease = task.lease.take().expect("checked");
    set_expiry(tx, ns, key, Some(lease.expires_at), None)?;
    task.status = how.status();
    task.reason = reason.map(str::to_owned);
    if let Some(checkpoint) = checkpoint {
        task.checkpoint = Some(checkpoint.to_owned());
    }
    task.last = Some(Ended {
        agent: lease.agent.clone(),
        fence: lease.fence,
        how: how.event(),
        reason: reason.map(str::to_owned),
        at: now,
    });
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        how.event(),
        now,
        Some(&lease.agent),
        Some(lease.fence),
        checkpoint,
    )?;
    Ok(Ok(Done { task, again: false }))
}

/// Cancels the task `key`: allowed to its creator and to `admin`, whoever
/// holds it (the lease ends, its token is worth nothing after). A
/// cancelled task stays cancelled; cancelling it again is `again`.
pub fn cancel(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    admin: bool,
    key: &str,
    reason: Option<&str>,
    now: Timestamp,
) -> Result<Outcome> {
    if let Some(reason) = reason {
        check_text("reason", reason, MAX_REASON)?;
    }
    let mut task = load_task(tx, ns, key)?;
    if task.created_by != account && !admin {
        return Err(Error::Forbidden(format!(
            "only the task's creator or an administrator may cancel {key:?}"
        )));
    }
    if task.status == Status::Cancelled {
        return Ok(Ok(Done { task, again: true }));
    }
    let ended = task.lease.take();
    if let Some(lease) = &ended {
        set_expiry(tx, ns, key, Some(lease.expires_at), None)?;
        task.last = Some(Ended {
            agent: lease.agent.clone(),
            fence: lease.fence,
            how: Event::Cancelled,
            reason: reason.map(str::to_owned),
            at: now,
        });
    }
    task.status = Status::Cancelled;
    task.reason = reason.map(str::to_owned);
    task.version += 1;
    save(
        tx,
        ns,
        &mut task,
        Event::Cancelled,
        now,
        None,
        ended.map(|lease| lease.fence),
        None,
    )?;
    Ok(Ok(Done { task, again: false }))
}

/// Records the leases that ran out by `now` (at most `limit`): their tasks
/// become pending, with an `expired` history entry. Leases are worth
/// nothing past their time whether or not this runs; it brings the
/// records, the projections and the history up to date.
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

/// When the next lease of the namespace runs out, if any is held.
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
