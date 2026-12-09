//! Agents and their sessions.
//!
//! An agent is a stable identity chosen by the agent (`backend-agent`),
//! independent of its provider, model or runtime, and **bound to the
//! authenticated principal that registered it**: the account (or key's
//! account) the server authenticated, never a name the agent claims. Once
//! bound, only that principal can open sessions for it or change it.
//!
//! A session is one run of the agent (one process, one conversation): an
//! agent has many over time, and may have several open at once. Opening
//! and closing a session are durable; being alive in it is presence
//! ([`super::presence`]), which writes nothing.
//!
//! The authoritative records are in the `state` table (kinds
//! `collab.agent` and `collab.session`); the agent's `:Agent` node is a
//! projection for GQ, recall and the palace. A node edited or deleted by
//! hand changes no identity: the next registration puts it back.

use grafeno::{Error, NewNode, NodeId, ReadTx, Result, Timestamp, WriteTx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{check_key, kinds};

/// The label of the agents' projection nodes.
pub const AGENT: &str = "Agent";
/// The property that marks a node as one of this module's projections:
/// the engine's [`grafeno::PROTECTED`], so generic writes cannot change it.
pub const MARK: &str = grafeno::PROTECTED;

const MAX_CAPABILITIES: usize = 64;
const MAX_TEXT: usize = 128;

/// What an agent says of itself when it registers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// What it declares it can do (`rust`, `testing`); declared, not proven.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

/// A registered agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    pub agent_id: String,
    /// The authenticated principal it is bound to.
    pub account: String,
    /// Its projection node.
    pub node: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Goes up each time what it declares changes.
    pub version: u64,
    pub created_at: Timestamp,
    /// Its open sessions, oldest first.
    #[serde(default)]
    pub sessions: Vec<String>,
}

/// One session of an agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub agent_id: String,
    pub account: String,
    /// The credential it was opened with (`key:name`, `session:id`), when
    /// the server knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    pub started_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
}

impl Session {
    pub fn is_open(&self) -> bool {
        self.ended_at.is_none()
    }
}

/// What [`register`] did.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Registered {
    pub agent: Agent,
    pub session: Session,
    /// The agent did not exist before.
    pub created: bool,
    /// What it declares changed (its version went up).
    pub changed: bool,
    /// A session closed to make room (the oldest open one), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evicted: Option<String>,
}

/// Reading the `state` table in a read or a write transaction.
pub(crate) trait StateRead {
    fn get_state(&self, ns: &str, kind: &str, key: &str) -> Result<Option<Vec<u8>>>;
    fn state_list(&self, ns: &str, kind: &str, limit: usize) -> Result<Vec<(String, Vec<u8>)>>;
}

impl StateRead for ReadTx {
    fn get_state(&self, ns: &str, kind: &str, key: &str) -> Result<Option<Vec<u8>>> {
        self.state(ns, kind, key)
    }
    fn state_list(&self, ns: &str, kind: &str, limit: usize) -> Result<Vec<(String, Vec<u8>)>> {
        self.state_entries(ns, kind, "", limit)
    }
}

impl StateRead for WriteTx {
    fn get_state(&self, ns: &str, kind: &str, key: &str) -> Result<Option<Vec<u8>>> {
        self.state(ns, kind, key)
    }
    fn state_list(&self, ns: &str, kind: &str, limit: usize) -> Result<Vec<(String, Vec<u8>)>> {
        self.state_entries(ns, kind, "", limit)
    }
}

pub(crate) fn load<T: for<'de> Deserialize<'de>>(
    read: &impl StateRead,
    ns: &str,
    kind: &str,
    key: &str,
) -> Result<Option<T>> {
    read.get_state(ns, kind, key)?
        .map(|bytes| {
            serde_json::from_slice(&bytes).map_err(|error| Error::Serialization(error.to_string()))
        })
        .transpose()
}

pub(crate) fn store<T: Serialize>(
    tx: &mut WriteTx,
    ns: &str,
    kind: &str,
    key: &str,
    value: &T,
) -> Result<()> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| Error::Serialization(error.to_string()))?;
    tx.put_state(ns, kind, key, &bytes)
}

fn check_text(what: &str, text: &Option<String>) -> Result<()> {
    match text {
        Some(text) if text.len() > MAX_TEXT || text.chars().any(char::is_control) => {
            Err(Error::Invalid(format!(
                "{what}: at most {MAX_TEXT} bytes, no control characters"
            )))
        }
        _ => Ok(()),
    }
}

fn clean(spec: &AgentSpec) -> Result<AgentSpec> {
    check_key("agent_id", &spec.agent_id)?;
    check_text("provider", &spec.provider)?;
    check_text("model", &spec.model)?;
    check_text("runtime", &spec.runtime)?;
    if spec.capabilities.len() > MAX_CAPABILITIES {
        return Err(Error::Invalid(format!(
            "at most {MAX_CAPABILITIES} capabilities"
        )));
    }
    let mut capabilities = Vec::with_capacity(spec.capabilities.len());
    for capability in &spec.capabilities {
        let capability = capability.trim().to_lowercase();
        check_key("capability", &capability)?;
        capabilities.push(capability);
    }
    capabilities.sort();
    capabilities.dedup();
    let blank = |text: &Option<String>| {
        text.as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    Ok(AgentSpec {
        agent_id: spec.agent_id.clone(),
        provider: blank(&spec.provider),
        model: blank(&spec.model),
        runtime: blank(&spec.runtime),
        capabilities,
    })
}

fn projection(agent: &Agent) -> serde_json::Map<String, Value> {
    let mut props = serde_json::Map::new();
    props.insert("name".into(), json!(agent.agent_id));
    props.insert("agent_id".into(), json!(agent.agent_id));
    props.insert("account".into(), json!(agent.account));
    props.insert(MARK.into(), json!("agent"));
    props.insert("version".into(), json!(agent.version));
    for (key, value) in [
        ("provider", &agent.provider),
        ("model", &agent.model),
        ("runtime", &agent.runtime),
    ] {
        props.insert(key.into(), value.as_ref().map_or(Value::Null, |v| json!(v)));
    }
    props.insert("capabilities".into(), json!(agent.capabilities));
    props
}

/// Writes the agent's projection node, creating it again if it is gone.
fn project(tx: &mut WriteTx, ns: &str, agent: &mut Agent) -> Result<()> {
    let props = projection(agent);
    if tx.node(ns, agent.node)?.is_some() {
        tx.set_node_props(ns, agent.node, props)
    } else {
        let mut new = NewNode::new(AGENT);
        new.props = props;
        agent.node = tx.create_node(ns, new)?;
        Ok(())
    }
}

/// Registers `spec.agent_id` for `account` (created if new, its
/// declaration updated if it changed) and opens a session for it.
///
/// Refused when the agent is bound to another principal. At most
/// `max_sessions` sessions stay open per agent: the oldest one is closed
/// (`evicted`) to make room.
pub fn register(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    via: Option<&str>,
    spec: &AgentSpec,
    max_sessions: usize,
) -> Result<Registered> {
    let spec = clean(spec)?;
    let now = Timestamp::now();
    let existing: Option<Agent> = load(tx, ns, kinds::AGENT, &spec.agent_id)?;
    let (mut agent, created, changed) = match existing {
        Some(agent) if agent.account != account => {
            return Err(Error::Forbidden(format!(
                "agent {:?} belongs to another principal",
                spec.agent_id
            )));
        }
        Some(mut agent) => {
            let changed = agent.provider != spec.provider
                || agent.model != spec.model
                || agent.runtime != spec.runtime
                || agent.capabilities != spec.capabilities;
            if changed {
                agent.provider = spec.provider.clone();
                agent.model = spec.model.clone();
                agent.runtime = spec.runtime.clone();
                agent.capabilities = spec.capabilities.clone();
                agent.version += 1;
            }
            (agent, false, changed)
        }
        None => (
            Agent {
                agent_id: spec.agent_id.clone(),
                account: account.to_owned(),
                node: NodeId::new(),
                provider: spec.provider.clone(),
                model: spec.model.clone(),
                runtime: spec.runtime.clone(),
                capabilities: spec.capabilities.clone(),
                version: 1,
                created_at: now,
                sessions: Vec::new(),
            },
            true,
            true,
        ),
    };
    let node_gone = !created && tx.node(ns, agent.node)?.is_none();
    if created || changed || node_gone {
        tx.collaborative(|tx| project(tx, ns, &mut agent))?;
    }
    let session = Session {
        id: NodeId::new().to_string(),
        agent_id: agent.agent_id.clone(),
        account: account.to_owned(),
        via: via.map(str::to_owned),
        provider: agent.provider.clone(),
        model: agent.model.clone(),
        runtime: agent.runtime.clone(),
        started_at: now,
        ended_at: None,
        end_reason: None,
    };
    let mut evicted = None;
    // Sessions closed some other way are no longer listed.
    agent.sessions.retain(|id| {
        load::<Session>(tx, ns, kinds::SESSION, id)
            .ok()
            .flatten()
            .is_some_and(|session| session.is_open())
    });
    while agent.sessions.len() >= max_sessions.max(1) {
        let oldest = agent.sessions.remove(0);
        if let Some(mut old) = load::<Session>(tx, ns, kinds::SESSION, &oldest)? {
            old.ended_at = Some(now);
            old.end_reason = Some("evicted".into());
            store(tx, ns, kinds::SESSION, &oldest, &old)?;
        }
        evicted = Some(oldest);
    }
    agent.sessions.push(session.id.clone());
    store(tx, ns, kinds::SESSION, &session.id, &session)?;
    store(tx, ns, kinds::AGENT, &agent.agent_id, &agent)?;
    let kind = if created {
        "agent.registered"
    } else if changed {
        "agent.updated"
    } else {
        "agent.connected"
    };
    tx.annotate_node(
        ns,
        agent.node,
        grafeno::ChangeEvent::new(kind)
            .v(agent.version)
            .key(agent.agent_id.clone())
            .agent(Some(&agent.agent_id))
            .other(session.id.clone()),
    )?;
    Ok(Registered {
        agent,
        session,
        created,
        changed,
        evicted,
    })
}

/// The agent `agent_id`, if registered.
/// Marks on the change log that these sessions went quiet: an
/// `agent.absent` event on each one's agent (key: the agent, other: the
/// session), unless the session was closed since. Returns how many.
pub fn note_absent(tx: &mut WriteTx, ns: &str, lapsed: &[super::Lapsed]) -> Result<usize> {
    let mut noted = 0;
    for gone in lapsed {
        let open = load::<Session>(tx, ns, kinds::SESSION, &gone.session)?
            .is_some_and(|session| session.is_open());
        if !open {
            continue;
        }
        let Some(agent) = load::<Agent>(tx, ns, kinds::AGENT, &gone.agent_id)? else {
            continue;
        };
        if tx.node(ns, agent.node)?.is_none() {
            continue;
        }
        tx.annotate_node(
            ns,
            agent.node,
            grafeno::ChangeEvent::new("agent.absent")
                .v(agent.version)
                .key(agent.agent_id.clone())
                .agent(Some(&agent.agent_id))
                .other(gone.session.clone()),
        )?;
        noted += 1;
    }
    Ok(noted)
}

pub fn agent(read: &ReadTx, ns: &str, agent_id: &str) -> Result<Option<Agent>> {
    load(read, ns, kinds::AGENT, agent_id)
}

/// Up to `limit` agents, by id.
pub fn agents(read: &ReadTx, ns: &str, limit: usize) -> Result<Vec<Agent>> {
    read.state_list(ns, kinds::AGENT, limit)?
        .into_iter()
        .map(|(_, bytes)| {
            serde_json::from_slice(&bytes).map_err(|error| Error::Serialization(error.to_string()))
        })
        .collect()
}

/// The session `id`, open or closed, if it exists.
pub fn session(read: &ReadTx, ns: &str, id: &str) -> Result<Option<Session>> {
    load(read, ns, kinds::SESSION, id)
}

/// The open session `id` of `account`: refused when it does not exist, is
/// closed, or belongs to another principal.
pub(crate) fn open_session(
    read: &impl StateRead,
    ns: &str,
    account: &str,
    id: &str,
) -> Result<Session> {
    let session: Session = load(read, ns, kinds::SESSION, id)?
        .ok_or_else(|| Error::Invalid(format!("no session {id:?}: register first")))?;
    if session.account != account {
        return Err(Error::Forbidden(format!(
            "session {id:?} belongs to another principal"
        )));
    }
    if !session.is_open() {
        return Err(Error::Conflict(format!(
            "session {id:?} was closed ({}): register again",
            session.end_reason.as_deref().unwrap_or("ended")
        )));
    }
    Ok(session)
}

/// [`open_session`] in a read transaction.
pub fn check_session(read: &ReadTx, ns: &str, account: &str, id: &str) -> Result<Session> {
    open_session(read, ns, account, id)
}

/// Closes the session `id` of `account`. Closing a closed session changes
/// nothing (false); another principal's session is refused.
pub fn end_session(
    tx: &mut WriteTx,
    ns: &str,
    account: &str,
    id: &str,
    reason: &str,
) -> Result<bool> {
    let mut session: Session = load(tx, ns, kinds::SESSION, id)?
        .ok_or_else(|| Error::Invalid(format!("no session {id:?}")))?;
    if session.account != account {
        return Err(Error::Forbidden(format!(
            "session {id:?} belongs to another principal"
        )));
    }
    if !session.is_open() {
        return Ok(false);
    }
    session.ended_at = Some(Timestamp::now());
    session.end_reason = Some(reason.to_owned());
    store(tx, ns, kinds::SESSION, id, &session)?;
    if let Some(mut agent) = load::<Agent>(tx, ns, kinds::AGENT, &session.agent_id)? {
        agent.sessions.retain(|open| open != id);
        store(tx, ns, kinds::AGENT, &agent.agent_id, &agent)?;
        if tx.node(ns, agent.node)?.is_some() {
            tx.annotate_node(
                ns,
                agent.node,
                grafeno::ChangeEvent::new("agent.disconnected")
                    .v(agent.version)
                    .key(agent.agent_id.clone())
                    .agent(Some(&agent.agent_id))
                    .other(id),
            )?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use grafeno::Grafeno;

    use super::*;

    const NS: &str = "team";

    fn spec(id: &str) -> AgentSpec {
        AgentSpec {
            agent_id: id.into(),
            provider: Some("acme".into()),
            model: Some("m1".into()),
            runtime: Some("cli".into()),
            capabilities: vec!["Rust".into(), "testing".into(), "rust".into()],
        }
    }

    #[test]
    fn an_agent_is_bound_to_the_principal_that_registered_it() {
        let db = Grafeno::in_memory().unwrap();
        let first = db
            .write(|tx| register(tx, NS, "ana", Some("key:ana"), &spec("backend"), 4))
            .unwrap();
        assert!(first.created && first.changed);
        assert_eq!(first.agent.capabilities, ["rust", "testing"]);
        assert_eq!(first.agent.version, 1);
        let refused = db.write(|tx| register(tx, NS, "bob", None, &spec("backend"), 4));
        assert!(matches!(refused, Err(Error::Forbidden(_))), "{refused:?}");
        // The projection is a node GQ and recall can read.
        let read = db.begin_read().unwrap();
        let node = read.node(NS, first.agent.node).unwrap().unwrap();
        assert!(node.has_label(AGENT));
        assert_eq!(node.props["account"], "ana");
        assert_eq!(node.props[MARK], "agent");
    }

    #[test]
    fn one_agent_has_several_sessions_and_a_new_declaration_is_a_new_version() {
        let db = Grafeno::in_memory().unwrap();
        let one = db
            .write(|tx| register(tx, NS, "ana", None, &spec("backend"), 4))
            .unwrap();
        let two = db
            .write(|tx| register(tx, NS, "ana", None, &spec("backend"), 4))
            .unwrap();
        assert!(!two.created && !two.changed);
        assert_ne!(one.session.id, two.session.id);
        assert_eq!(two.agent.sessions.len(), 2);
        assert_eq!(two.agent.node, one.agent.node);
        let mut other = spec("backend");
        other.model = Some("m2".into());
        let three = db
            .write(|tx| register(tx, NS, "ana", None, &other, 4))
            .unwrap();
        assert!(three.changed);
        assert_eq!(three.agent.version, 2);
        assert_eq!(three.session.model.as_deref(), Some("m2"));
        // The older sessions stay open, with the model they were opened with.
        let read = db.begin_read().unwrap();
        let first = check_session(&read, NS, "ana", &one.session.id).unwrap();
        assert_eq!(first.model.as_deref(), Some("m1"));
    }

    #[test]
    fn sessions_are_checked_closed_and_evicted() {
        let db = Grafeno::in_memory().unwrap();
        let ids: Vec<String> = (0..3)
            .map(|_| {
                db.write(|tx| register(tx, NS, "ana", None, &spec("a"), 2))
                    .unwrap()
                    .session
                    .id
            })
            .collect();
        let read = db.begin_read().unwrap();
        assert!(matches!(
            check_session(&read, NS, "ana", &ids[0]),
            Err(Error::Conflict(_))
        ));
        assert_eq!(
            session(&read, NS, &ids[0])
                .unwrap()
                .unwrap()
                .end_reason
                .as_deref(),
            Some("evicted")
        );
        assert!(matches!(
            check_session(&read, NS, "bob", &ids[2]),
            Err(Error::Forbidden(_))
        ));
        drop(read);
        assert!(matches!(
            db.write(|tx| end_session(tx, NS, "bob", &ids[2], "done")),
            Err(Error::Forbidden(_))
        ));
        assert!(
            db.write(|tx| end_session(tx, NS, "ana", &ids[2], "done"))
                .unwrap()
        );
        assert!(
            !db.write(|tx| end_session(tx, NS, "ana", &ids[2], "done"))
                .unwrap()
        );
        let read = db.begin_read().unwrap();
        assert_eq!(
            agent(&read, NS, "a").unwrap().unwrap().sessions,
            [ids[1].clone()]
        );
        assert_eq!(agents(&read, NS, 10).unwrap().len(), 1);
    }

    #[test]
    fn a_projection_is_protected_and_comes_back_if_lost() {
        let db = Grafeno::in_memory().unwrap();
        let first = db
            .write(|tx| register(tx, NS, "ana", None, &spec("a"), 4))
            .unwrap();
        // Generic writes cannot change or delete it.
        let id = first.agent.node;
        assert!(matches!(
            db.write(|tx| tx.delete_node(NS, id)),
            Err(Error::Forbidden(_))
        ));
        let mut props = serde_json::Map::new();
        props.insert("account".into(), json!("mallory"));
        assert!(matches!(
            db.write(|tx| tx.set_node_props(NS, id, props.clone())),
            Err(Error::Forbidden(_))
        ));
        // Nor can they forge one.
        let mut forged = NewNode::new(AGENT);
        forged.props.insert(MARK.into(), json!("agent"));
        assert!(matches!(
            db.write(|tx| tx.create_node(NS, forged.clone())),
            Err(Error::Forbidden(_))
        ));
        // Lost all the same (a restore without it): the next registration
        // puts it back.
        db.write(|tx| tx.collaborative(|tx| tx.delete_node(NS, id)))
            .unwrap();
        let again = db
            .write(|tx| register(tx, NS, "ana", None, &spec("a"), 4))
            .unwrap();
        let read = db.begin_read().unwrap();
        assert!(read.node(NS, again.agent.node).unwrap().is_some());
        assert_eq!(again.agent.account, "ana");
    }

    #[test]
    fn bad_identifiers_are_refused() {
        let db = Grafeno::in_memory().unwrap();
        for id in ["", "has space", &"x".repeat(129)] {
            assert!(matches!(
                db.write(|tx| register(tx, NS, "ana", None, &spec(id), 4)),
                Err(Error::Invalid(_))
            ));
        }
    }
}
