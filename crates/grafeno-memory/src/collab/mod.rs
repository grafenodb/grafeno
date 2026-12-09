//! Collaborative memory: several agents, of any provider, working on one
//! namespace at once (see `docs/ADVANCED_MULTI_AGENT_COLLABORATIVE_MEMORY.md`).
//!
//! Optional: nothing here runs, writes or indexes anything until an agent
//! uses it. What is authoritative (who an agent is, which account it
//! belongs to, its sessions) lives in the engine's per-namespace `state`
//! table, which every write path but these functions leaves alone and GQ
//! cannot reach; the graph holds a projection of it (an `:Agent` node) that
//! GQ, recall and the palace can read like any node.
//!
//! - [`identity`]: agents and their sessions, bound to the authenticated
//!   principal that registers them.
//! - [`presence`]: who is connected now, in memory only: a heartbeat
//!   writes nothing.
//! - [`tasks`]: tasks reserved by leases with fencing tokens: one holder
//!   at a time, and nothing done with an old lease counts; dependencies,
//!   the claimable tasks by priority, block, unblock and hand-off.
//! - [`knowledge`]: versions of a memory written one at a time against
//!   the version read, and contradictions settled explicitly.
//! - [`resources`]: what a task's lease holds, exclusive or shared, taken
//!   all at once or not at all.
//! - [`goals`]: what a team works toward: agents given the same request
//!   join one goal, plan it as tasks and stop once it is completed.
//! - [`events`]: what happened since a cursor the agent keeps, filtered:
//!   the domain events the transitions above put on the change log.

pub mod events;
pub mod goals;
pub mod identity;
pub mod knowledge;
pub mod presence;
pub mod resources;
pub mod tasks;

pub use identity::{
    AGENT, Agent, AgentSpec, MARK, Registered, Session, agent, agents, check_session, end_session,
    note_absent, register, session,
};
pub use presence::{Lapsed, Live, Presence, PresenceOptions};
pub use resources::{Conflict, Hold, Mode, Need, Resource};
pub use tasks::{
    ClaimRequest, DEPENDS_ON, Dependency, Done, End, Holder, Lease, LeasePolicy, NewTask, Next,
    Offer, Outcome, Refusal, Status, TASK, Task,
};

/// The `state` kinds this module keeps, all prefixed so they never meet a
/// kind of another feature.
pub(crate) mod kinds {
    /// `agent_id` → [`super::identity::Agent`].
    pub const AGENT: &str = "collab.agent";
    /// `session id` → [`super::identity::Session`].
    pub const SESSION: &str = "collab.session";
    /// `task key` → [`super::tasks::Task`].
    pub const TASK: &str = "collab.task";
    /// `task key, 0x1f, sequence` → [`super::tasks::HistoryEntry`].
    pub const TASK_EVENT: &str = "collab.task.event";
    /// `expiry (microseconds, offset), 0x1f, task key` → task key: the
    /// leases by when they run out.
    pub const EXPIRY: &str = "collab.expiry";
    /// `""` → the namespace's last fencing token (u64, little-endian).
    pub const FENCE: &str = "collab.fence";
    /// `rank (priority, inverted), 0x1f, created (offset), 0x1f, task key`
    /// → task key: the tasks that can be claimed, best first.
    pub const READY: &str = "collab.ready";
    /// `room id, 0x1f, task key` → empty: the tasks of a room.
    pub const ROOM: &str = "collab.task.room";
    /// `dependency key, 0x1f, task key` → empty: who depends on a task.
    pub const DEPENDENT: &str = "collab.task.dependent";
    /// `resource key` → [`super::resources::Resource`].
    pub const RESOURCE: &str = "collab.resource";
    /// `contradicts fact id` → [`super::knowledge::Resolution`].
    pub const RESOLUTION: &str = "collab.resolution";
    /// `reader, 0x1f, name` → [`super::events::Cursor`].
    pub const CURSOR: &str = "collab.cursor";
    /// `goal key` → [`super::goals::Goal`].
    pub const GOAL: &str = "collab.goal";
}

/// Checks an identifier given by an agent (an agent id, a task key): 1 to
/// 128 characters, letters, digits and `.`, `_`, `-`, `:`, `/`, `@`.
pub fn check_key(what: &str, key: &str) -> grafeno::Result<()> {
    let fine = !key.is_empty()
        && key.len() <= 128
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/' | '@'));
    if fine {
        Ok(())
    } else {
        Err(grafeno::Error::Invalid(format!(
            "{what} {key:?}: 1 to 128 letters, digits, '.', '_', '-', ':', '/' or '@'"
        )))
    }
}
