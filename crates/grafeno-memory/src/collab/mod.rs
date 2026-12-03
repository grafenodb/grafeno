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

pub mod identity;
pub mod presence;

pub use identity::{
    AGENT, Agent, AgentSpec, MARK, Registered, Session, agent, agents, check_session, end_session,
    register, session,
};
pub use presence::{Live, Presence, PresenceOptions};

/// The `state` kinds this module keeps, all prefixed so they never meet a
/// kind of another feature.
pub(crate) mod kinds {
    /// `agent_id` → [`super::identity::Agent`].
    pub const AGENT: &str = "collab.agent";
    /// `session id` → [`super::identity::Session`].
    pub const SESSION: &str = "collab.session";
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
