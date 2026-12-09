//! Goals: what a team of agents works toward together, so that agents
//! given the same request join one piece of work instead of each doing it
//! alone, and stop once it is done.
//!
//! The first agent to ask for a goal opens it and plans it (as tasks tied
//! to it); the others join it and take its tasks. Asking happens in one
//! write transaction, so of agents asking at once one opens and the rest
//! join. A goal is completed once every task tied to it is done; agents
//! that ask afterwards, or that read the events (`goal.completed`), learn
//! there is nothing left to do.

use grafeno::{Error, NewNode, NodeId, ReadTx, Result, Timestamp, WriteTx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::identity::{StateRead, load, store};
use super::tasks::{self, Status as TaskStatus};
use super::{check_key, kinds};

/// The label of a goal's node.
pub const GOAL: &str = "Goal";
/// Tasks tied to one goal, at most.
pub const MAX_TASKS: usize = 500;
/// Members of a goal, at most (agents joining after that are not listed).
pub const MAX_MEMBERS: usize = 64;
/// Goals read when looking for an open one or for a title.
const SCAN: usize = 1_000;
const MAX_TITLE: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Being worked on.
    Open,
    /// Every task tied to it is done, and an agent said so.
    Completed,
    /// Given up.
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Completed => "completed",
            Status::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Goal {
    pub key: String,
    pub node: NodeId,
    pub title: String,
    pub status: Status,
    /// The agent that opened it: the one expected to plan it.
    pub planner: String,
    /// The agents that joined it, in order.
    pub members: Vec<String>,
    /// The tasks tied to it, in the order they were tied.
    pub tasks: Vec<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by: Option<String>,
    /// What was done (or why it was given up), said when it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub version: u64,
}

/// How an agent stands toward the goal it asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// It opened the goal: plan it as tasks (`task_create` with `goal`).
    Planner,
    /// It joined a goal already open: take its tasks.
    Member,
    /// The goal is over (completed or cancelled): nothing to do.
    Done,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Joined {
    pub goal: Goal,
    pub role: Role,
    /// Whether this call opened it.
    pub opened: bool,
}

/// Where a goal's tasks stand.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Progress {
    pub total: usize,
    pub pending: usize,
    /// Held by an agent now (reserved or in progress).
    pub held: usize,
    pub blocked: usize,
    pub completed: usize,
    pub cancelled: usize,
    /// The tasks not done yet, each with its status and holder.
    pub open: Vec<Value>,
}

/// A title compared with another: case, accents, spaces and punctuation left out.
fn normal(title: &str) -> String {
    folded(title)
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The title's letters without their accents (`é` is `e`).
fn folded(title: &str) -> impl Iterator<Item = char> + '_ {
    title.nfkd().filter(|c| !is_combining_mark(*c))
}

/// A key made from a title: its first words, lowercase, joined by `-`.
fn slug(title: &str) -> String {
    let mut out = String::new();
    let title: String = folded(title).collect();
    for word in title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if out.len() + word.len() + 1 > 48 {
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(&word.to_ascii_lowercase());
    }
    if out.is_empty() { "goal".into() } else { out }
}

fn projection(goal: &Goal) -> serde_json::Map<String, Value> {
    let mut props = serde_json::Map::new();
    props.insert(grafeno::PROTECTED.into(), json!("goal"));
    props.insert("name".into(), json!(goal.title));
    props.insert("goal".into(), json!(goal.key));
    props.insert("status".into(), json!(goal.status.as_str()));
    props.insert("planner".into(), json!(goal.planner));
    props.insert("members".into(), json!(goal.members));
    props.insert("tasks".into(), json!(goal.tasks.len()));
    props.insert("version".into(), json!(goal.version));
    props
}

/// Writes `goal` (its record and its node) and says `event` on the change
/// log, by `agent`.
fn save(tx: &mut WriteTx, ns: &str, goal: &mut Goal, event: &str, agent: &str) -> Result<()> {
    goal.updated_at = Timestamp::now();
    let props = projection(goal);
    tx.collaborative(|tx| {
        if tx.node(ns, goal.node)?.is_some() {
            tx.set_node_props(ns, goal.node, props)
        } else {
            let mut new = NewNode::new(GOAL).text(goal.title.clone());
            new.props = props;
            goal.node = tx.create_node(ns, new)?;
            Ok(())
        }
    })?;
    tx.annotate_node(
        ns,
        goal.node,
        grafeno::ChangeEvent::new(format!("goal.{event}"))
            .v(goal.version)
            .key(goal.key.clone())
            .agent(Some(agent)),
    )?;
    store(tx, ns, kinds::GOAL, &goal.key, goal)
}

/// The goal `key`, if it exists.
pub fn get(read: &ReadTx, ns: &str, key: &str) -> Result<Option<Goal>> {
    get_in(read, ns, key)
}

/// Up to `limit` goals, open ones first, then the most recently changed.
pub fn list(read: &ReadTx, ns: &str, limit: usize) -> Result<Vec<Goal>> {
    list_in(read, ns, limit)
}

fn get_in(read: &impl StateRead, ns: &str, key: &str) -> Result<Option<Goal>> {
    load(read, ns, kinds::GOAL, key)
}

fn list_in(read: &impl StateRead, ns: &str, limit: usize) -> Result<Vec<Goal>> {
    let mut goals: Vec<Goal> = read
        .state_list(ns, kinds::GOAL, SCAN)?
        .into_iter()
        .filter_map(|(_, bytes)| serde_json::from_slice(&bytes).ok())
        .collect();
    goals.sort_by(|a, b| {
        (a.status != Status::Open)
            .cmp(&(b.status != Status::Open))
            .then(b.updated_at.cmp(&a.updated_at))
    });
    goals.truncate(limit);
    Ok(goals)
}

/// Opens the goal or joins it, for `agent`.
///
/// - With `key`: that goal, opened if there is none.
/// - Without: the goal with the same title (case, spaces and punctuation
///   aside), else the one open goal of the namespace (the work agents were
///   started on, worded otherwise), else a new one keyed from the title.
///
/// An agent asking for a goal that is over gets [`Role::Done`].
pub fn join(
    tx: &mut WriteTx,
    ns: &str,
    agent: &str,
    key: Option<&str>,
    title: &str,
) -> Result<Joined> {
    let title = title.trim();
    if title.is_empty() || title.len() > MAX_TITLE || title.chars().any(char::is_control) {
        return Err(Error::Invalid(format!(
            "title: 1 to {MAX_TITLE} bytes, no control characters"
        )));
    }
    let found = match key {
        Some(key) => {
            check_key("goal", key)?;
            get_in(tx, ns, key)?
        }
        None => {
            let goals = list_in(tx, ns, SCAN)?;
            let wanted = normal(title);
            let same = goals.iter().find(|goal| normal(&goal.title) == wanted);
            let open: Vec<&Goal> = goals.iter().filter(|g| g.status == Status::Open).collect();
            same.or(if open.len() == 1 {
                open.first().copied()
            } else {
                None
            })
            .cloned()
        }
    };
    if let Some(mut goal) = found {
        if goal.status != Status::Open {
            return Ok(Joined {
                goal,
                role: Role::Done,
                opened: false,
            });
        }
        if goal.planner == agent {
            return Ok(Joined {
                goal,
                role: Role::Planner,
                opened: false,
            });
        }
        if !goal.members.iter().any(|m| m == agent) && goal.members.len() < MAX_MEMBERS {
            goal.members.push(agent.to_owned());
            goal.version += 1;
            save(tx, ns, &mut goal, "joined", agent)?;
        }
        return Ok(Joined {
            goal,
            role: Role::Member,
            opened: false,
        });
    }
    let key = match key {
        Some(key) => key.to_owned(),
        None => {
            let base = slug(title);
            let mut key = base.clone();
            let mut n = 2;
            while get_in(tx, ns, &key)?.is_some() {
                key = format!("{base}-{n}");
                n += 1;
            }
            key
        }
    };
    let now = Timestamp::now();
    let mut goal = Goal {
        key,
        node: NodeId::new(),
        title: title.to_owned(),
        status: Status::Open,
        planner: agent.to_owned(),
        members: vec![agent.to_owned()],
        tasks: Vec::new(),
        created_at: now,
        updated_at: now,
        ended_at: None,
        ended_by: None,
        summary: None,
        version: 1,
    };
    save(tx, ns, &mut goal, "opened", agent)?;
    Ok(Joined {
        goal,
        role: Role::Planner,
        opened: true,
    })
}

/// Ties the task `task` (just made) to the open goal `key`.
pub fn tie(tx: &mut WriteTx, ns: &str, key: &str, task: &str, agent: &str) -> Result<()> {
    let mut goal =
        get_in(tx, ns, key)?.ok_or_else(|| Error::Invalid(format!("no goal {key:?}")))?;
    if goal.status != Status::Open {
        return Err(Error::Invalid(format!(
            "goal {key:?} is {}: it takes no more tasks",
            goal.status.as_str()
        )));
    }
    if goal.tasks.iter().any(|t| t == task) {
        return Ok(());
    }
    if goal.tasks.len() >= MAX_TASKS {
        return Err(Error::Invalid(format!(
            "goal {key:?} has {MAX_TASKS} tasks, the most allowed"
        )));
    }
    goal.tasks.push(task.to_owned());
    goal.version += 1;
    save(tx, ns, &mut goal, "planned", agent)
}

/// Where the tasks of `goal` stand at `now`.
pub fn progress(read: &ReadTx, ns: &str, goal: &Goal, now: Timestamp) -> Result<Progress> {
    let mut out = Progress {
        total: goal.tasks.len(),
        ..Progress::default()
    };
    for key in &goal.tasks {
        let Some(task) = tasks::get(read, ns, key)? else {
            continue;
        };
        let status = task.status_at(now);
        match status {
            TaskStatus::Completed => out.completed += 1,
            TaskStatus::Cancelled => out.cancelled += 1,
            TaskStatus::Blocked => out.blocked += 1,
            s if s.is_leased() => out.held += 1,
            _ => out.pending += 1,
        }
        if !status.is_final() {
            let mut item = json!({ "id": task.key, "status": status });
            if let Some(lease) = task.live_lease(now) {
                item["owner"] = json!(lease.agent);
                item["expires_at"] = json!(lease.expires_at.iso());
            }
            out.open.push(item);
        }
    }
    Ok(out)
}

/// Why a goal could not be completed.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// It has no task yet: plan it first.
    Unplanned,
    /// These tasks are not done.
    OpenTasks(Vec<String>),
    /// It is already over.
    Over(Status),
}

/// Ends the goal `key`, by `agent`: `complete` (every task tied to it must
/// be done) or `cancel`. `Ok(Err(..))` says why it was refused.
pub fn end(
    tx: &mut WriteTx,
    ns: &str,
    agent: &str,
    key: &str,
    complete: bool,
    summary: Option<String>,
) -> Result<std::result::Result<Goal, Refusal>> {
    let mut goal =
        get_in(tx, ns, key)?.ok_or_else(|| Error::Invalid(format!("no goal {key:?}")))?;
    if goal.status != Status::Open {
        return Ok(Err(Refusal::Over(goal.status)));
    }
    if let Some(text) = &summary
        && (text.len() > MAX_TITLE * 4 || text.chars().any(|c| c.is_control() && c != '\n'))
    {
        return Err(Error::Invalid(format!(
            "summary: at most {} bytes, no control characters",
            MAX_TITLE * 4
        )));
    }
    let now = Timestamp::now();
    if complete {
        if goal.tasks.is_empty() {
            return Ok(Err(Refusal::Unplanned));
        }
        let mut open = Vec::new();
        for task in &goal.tasks {
            let done = load::<tasks::Task>(tx, ns, kinds::TASK, task)?
                .is_some_and(|t| t.status_at(now).is_final());
            if !done {
                open.push(task.to_string());
            }
        }
        if !open.is_empty() {
            return Ok(Err(Refusal::OpenTasks(open)));
        }
    }
    goal.status = if complete {
        Status::Completed
    } else {
        Status::Cancelled
    };
    goal.ended_at = Some(now);
    goal.ended_by = Some(agent.to_owned());
    goal.summary = summary.filter(|s| !s.trim().is_empty());
    goal.version += 1;
    let event = if complete { "completed" } else { "cancelled" };
    save(tx, ns, &mut goal, event, agent)?;
    Ok(Ok(goal))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_match_and_key_without_their_accents() {
        assert_eq!(
            slug("Créame una aplicación, ¡ya!"),
            "creame-una-aplicacion-ya"
        );
        assert_eq!(
            normal("Créame una aplicación."),
            normal("creame una aplicacion")
        );
        assert_eq!(slug("¿?"), "goal");
    }
}
