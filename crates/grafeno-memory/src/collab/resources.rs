//! Resources reserved by tasks.
//!
//! A resource is anything agents must not change at once: a file, a
//! module, a schema, a branch, named by a key the agents agree on. A task's
//! lease holder reserves resources for the lease, **exclusive** (nobody
//! else holds it) or **shared** (others may share it, nobody holds it
//! exclusive). A reservation lives as long as the lease it was made under:
//! when the lease ends, expires or is taken over, the reservation is worth
//! nothing, whether or not its record has been cleaned yet.
//!
//! Reservations never wait. A request takes every resource it names or
//! none (all in one write transaction, checked before anything is
//! written), and a refusal says which holder is in the way: nobody holds
//! something while waiting for something else, so there is no deadlock to
//! detect.
//!
//! Records: one per resource in `state` (`collab.resource`), with its
//! holds; resources are not projected into the graph (a reservation is
//! short-lived and frequent: the task's projection lists what it holds).

use grafeno::{Error, ReadTx, Result, Timestamp, WriteTx};
use serde::{Deserialize, Serialize};

use super::identity::{StateRead, load, store};
use super::tasks::Task;
use super::{check_key, kinds};

/// At most this many resources per request and per task.
pub const MAX_RESOURCES: usize = 32;
/// At most this many tasks share one resource.
pub const MAX_HOLDS: usize = 256;

/// How a resource is held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Nobody else holds it.
    #[default]
    Exclusive,
    /// Others may share it; nobody holds it exclusive.
    Shared,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Exclusive => "exclusive",
            Mode::Shared => "shared",
        }
    }

    fn compatible(self, other: Mode) -> bool {
        self == Mode::Shared && other == Mode::Shared
    }
}

/// A resource asked for: a key alone is exclusive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "NeedForm")]
pub struct Need {
    pub key: String,
    pub mode: Mode,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NeedForm {
    Key(String),
    Full {
        key: String,
        #[serde(default)]
        mode: Mode,
    },
}

impl From<NeedForm> for Need {
    fn from(form: NeedForm) -> Self {
        match form {
            NeedForm::Key(key) => Need {
                key,
                mode: Mode::Exclusive,
            },
            NeedForm::Full { key, mode } => Need { key, mode },
        }
    }
}

/// Checks and orders what is asked: valid keys, at most
/// [`MAX_RESOURCES`], one entry per key (exclusive wins), in key order.
pub fn normalize(needs: &[Need]) -> Result<Vec<Need>> {
    if needs.len() > MAX_RESOURCES {
        return Err(Error::Invalid(format!(
            "at most {MAX_RESOURCES} resources at once"
        )));
    }
    let mut out: Vec<Need> = Vec::with_capacity(needs.len());
    for need in needs {
        check_key("resource", &need.key)?;
        match out.iter_mut().find(|known| known.key == need.key) {
            Some(known) if need.mode == Mode::Exclusive => known.mode = Mode::Exclusive,
            Some(_) => {}
            None => out.push(need.clone()),
        }
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

/// A task's hold on a resource, under one lease.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hold {
    pub task: String,
    /// The lease's fencing token: the hold is worth nothing once the task
    /// is held under another token, or by nobody.
    pub fence: u64,
    pub agent: String,
    pub mode: Mode,
    pub at: Timestamp,
}

/// A resource and who holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resource {
    pub key: String,
    pub holds: Vec<Hold>,
}

/// Who is in the way of a request.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Conflict {
    pub resource: String,
    /// How it is held.
    pub mode: Mode,
    pub task: String,
    pub agent: String,
}

/// Whether `hold` is still worth something at `now`: its task is held, by
/// a live lease with the hold's token.
fn live(read: &impl StateRead, ns: &str, hold: &Hold, now: Timestamp) -> Result<bool> {
    let task: Option<Task> = load(read, ns, kinds::TASK, &hold.task)?;
    Ok(task
        .as_ref()
        .and_then(|task| task.live_lease(now))
        .is_some_and(|lease| lease.fence == hold.fence))
}

fn live_holds(
    read: &impl StateRead,
    ns: &str,
    resource: &Resource,
    now: Timestamp,
) -> Result<Vec<Hold>> {
    let mut out = Vec::with_capacity(resource.holds.len());
    for hold in &resource.holds {
        if live(read, ns, hold, now)? {
            out.push(hold.clone());
        }
    }
    Ok(out)
}

/// What stands in the way of `task` taking `needs` at `now` (its own holds
/// never do).
pub(crate) fn conflicts(
    read: &impl StateRead,
    ns: &str,
    task: &str,
    needs: &[Need],
    now: Timestamp,
) -> Result<Vec<Conflict>> {
    let mut out = Vec::new();
    for need in needs {
        let Some(resource) = load::<Resource>(read, ns, kinds::RESOURCE, &need.key)? else {
            continue;
        };
        let mut sharing = 0;
        for hold in live_holds(read, ns, &resource, now)? {
            if hold.task == task {
                continue;
            }
            sharing += 1;
            if !need.mode.compatible(hold.mode) {
                out.push(Conflict {
                    resource: need.key.clone(),
                    mode: hold.mode,
                    task: hold.task,
                    agent: hold.agent,
                });
            }
        }
        if sharing >= MAX_HOLDS {
            return Err(Error::Busy(format!(
                "resource {:?} is shared by {MAX_HOLDS} tasks already",
                need.key
            )));
        }
    }
    Ok(out)
}

/// Records `task`'s holds on `needs` under the lease `fence` (checked with
/// [`conflicts`] first, in the same transaction). Holds that are worth
/// nothing any more are dropped on the way.
pub(crate) fn hold(
    tx: &mut WriteTx,
    ns: &str,
    task: &str,
    fence: u64,
    agent: &str,
    needs: &[Need],
    now: Timestamp,
) -> Result<()> {
    for need in needs {
        let mut resource =
            load::<Resource>(tx, ns, kinds::RESOURCE, &need.key)?.unwrap_or(Resource {
                key: need.key.clone(),
                holds: Vec::new(),
            });
        let mut holds = live_holds(tx, ns, &resource, now)?;
        holds.retain(|hold| hold.task != task);
        holds.push(Hold {
            task: task.to_owned(),
            fence,
            agent: agent.to_owned(),
            mode: need.mode,
            at: now,
        });
        resource.holds = holds;
        store(tx, ns, kinds::RESOURCE, &need.key, &resource)?;
    }
    Ok(())
}

/// Drops `task`'s holds on the resources `keys`.
pub(crate) fn drop_holds(tx: &mut WriteTx, ns: &str, task: &str, keys: &[Need]) -> Result<()> {
    for need in keys {
        let Some(mut resource) = load::<Resource>(tx, ns, kinds::RESOURCE, &need.key)? else {
            continue;
        };
        let before = resource.holds.len();
        resource.holds.retain(|hold| hold.task != task);
        if resource.holds.is_empty() {
            tx.delete_state(ns, kinds::RESOURCE, &need.key)?;
        } else if resource.holds.len() != before {
            store(tx, ns, kinds::RESOURCE, &need.key, &resource)?;
        }
    }
    Ok(())
}

/// The resource `key` with the holds still worth something at `now`
/// (`None`: nobody holds it).
pub fn get(read: &ReadTx, ns: &str, key: &str, now: Timestamp) -> Result<Option<Resource>> {
    let Some(mut resource) = load::<Resource>(read, ns, kinds::RESOURCE, key)? else {
        return Ok(None);
    };
    resource.holds = live_holds(read, ns, &resource, now)?;
    Ok((!resource.holds.is_empty()).then_some(resource))
}
