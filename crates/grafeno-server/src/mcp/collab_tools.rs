//! The collaboration tools (profile `collaboration`): agents, sessions and
//! presence. Answers are compact: ids, versions and states, no prose.

use grafeno_memory::collab::{self, AgentSpec};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{McpServer, ToolOutput, ToolResult, describe, parse_args};

/// The tools of the `collaboration` profile.
pub(super) const TOOLS: &[&str] = &[
    "agent_register",
    "agent_heartbeat",
    "agent_list",
    "agent_disconnect",
];

/// Those that write.
pub(super) const WRITING: &[&str] = &["agent_register", "agent_disconnect"];

impl McpServer {
    /// Who calls, as collaboration binds identities: the account the server
    /// authenticated (`account:ana`), the name the local process was
    /// started `--as` (`as:ana`), or the server's token (`token`); and the
    /// credential, when known.
    fn principal(&self) -> (String, Option<String>) {
        let caller = crate::auth::current();
        let via = match &caller {
            crate::auth::Caller::Account { via, .. } => Some(match via {
                crate::auth::Via::Key(name) => format!("key:{name}"),
                crate::auth::Via::Session(id) => format!("session:{id}"),
            }),
            _ => None,
        };
        let principal = match (&caller, &self.access.actor) {
            (crate::auth::Caller::Account { .. }, _) => caller.principal(),
            (_, Some(actor)) => format!("as:{}", actor.name),
            _ => caller.principal(),
        };
        (principal, via)
    }

    pub(super) fn collab_tool(&self, name: &str, arguments: Value) -> ToolResult {
        if !self.collab.settings.enabled {
            return Err("collaboration is off on this server".into());
        }
        match name {
            "agent_register" => self.agent_register(arguments),
            "agent_heartbeat" => self.agent_heartbeat(arguments),
            "agent_list" => self.agent_list(arguments),
            "agent_disconnect" => self.agent_disconnect(arguments),
            _ => Err(format!("unknown tool: {name}")),
        }
    }

    fn agent_register(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            agent_id: String,
            #[serde(default)]
            provider: Option<String>,
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            runtime: Option<String>,
            #[serde(default)]
            capabilities: Vec<String>,
            /// A session of this agent still open: taken up again, nothing
            /// written.
            #[serde(default)]
            session: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, via) = self.principal();
        if let Some(session) = &args.session {
            let read = self.db.begin_read().map_err(describe)?;
            if let Ok(open) = collab::check_session(&read, &ns, &principal, session)
                && open.agent_id == args.agent_id
            {
                let agent = collab::agent(&read, &ns, &args.agent_id)
                    .map_err(describe)?
                    .ok_or("the agent of that session is gone")?;
                drop(read);
                let ttl = self
                    .collab
                    .presence
                    .beat(&ns, session, &agent.agent_id, &principal, None, None)
                    .map_err(describe)?;
                return Ok(ToolOutput::Compact(json!({
                    "ok": true, "agent": agent.agent_id, "session": session,
                    "v": agent.version, "resumed": true, "ttl": ttl.as_secs(),
                })));
            }
        }
        let spec = AgentSpec {
            agent_id: args.agent_id,
            provider: args.provider,
            model: args.model,
            runtime: args.runtime,
            capabilities: args.capabilities,
        };
        let max = self.collab.settings.max_sessions_per_agent;
        let registered = self
            .write(|tx| collab::register(tx, &ns, &principal, via.as_deref(), &spec, max))
            .map_err(describe)?;
        if let Some(evicted) = &registered.evicted {
            self.collab.presence.leave(&ns, evicted);
        }
        let ttl = self
            .collab
            .presence
            .beat(
                &ns,
                &registered.session.id,
                &registered.agent.agent_id,
                &principal,
                None,
                None,
            )
            .map_err(describe)?;
        let mut out = json!({
            "ok": true,
            "agent": registered.agent.agent_id,
            "session": registered.session.id,
            "v": registered.agent.version,
            "ttl": ttl.as_secs(),
        });
        if registered.created {
            out["created"] = json!(true);
        }
        if let Some(evicted) = registered.evicted {
            out["evicted"] = json!(evicted);
        }
        Ok(ToolOutput::Compact(out))
    }

    fn agent_heartbeat(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            session: String,
            #[serde(default)]
            status: Option<String>,
            #[serde(default)]
            task: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        for (what, text) in [("status", &args.status), ("task", &args.task)] {
            if text.as_ref().is_some_and(|t| t.len() > 128) {
                return Err(format!("{what}: at most 128 bytes"));
            }
        }
        let presence = &self.collab.presence;
        // A session present now beats without a transaction; one that is
        // not (a restart, a long pause) is checked once against its record.
        if let Some(ttl) = presence.refresh(
            &ns,
            &args.session,
            &principal,
            args.status.as_deref(),
            args.task.as_deref(),
        ) {
            return Ok(ToolOutput::Compact(
                json!({ "ok": true, "ttl": ttl.as_secs() }),
            ));
        }
        let agent_id = {
            let read = self.db.begin_read().map_err(describe)?;
            collab::check_session(&read, &ns, &principal, &args.session)
                .map_err(describe)?
                .agent_id
        };
        let ttl = presence
            .beat(
                &ns,
                &args.session,
                &agent_id,
                &principal,
                args.status.as_deref(),
                args.task.as_deref(),
            )
            .map_err(describe)?;
        Ok(ToolOutput::Compact(
            json!({ "ok": true, "ttl": ttl.as_secs() }),
        ))
    }

    fn agent_list(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            /// Only this agent.
            #[serde(default)]
            agent: Option<String>,
            /// Every registered agent, present or not, with what it declared.
            #[serde(default)]
            all: bool,
            #[serde(default)]
            limit: Option<usize>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let limit = args.limit.unwrap_or(50).clamp(1, 1_000);
        let live = self
            .collab
            .presence
            .live(&ns, args.agent.as_deref(), usize::MAX);
        if !args.all {
            let present: Vec<Value> = live
                .iter()
                .take(limit)
                .map(|live| {
                    let mut item = json!({
                        "agent": live.agent_id, "session": live.session, "seen": live.seen_secs,
                    });
                    if let Some(status) = &live.status {
                        item["status"] = json!(status);
                    }
                    if let Some(task) = &live.task {
                        item["task"] = json!(task);
                    }
                    item
                })
                .collect();
            return Ok(ToolOutput::Compact(json!({
                "present": present, "more": live.len() > limit,
            })));
        }
        let read = self.db.begin_read().map_err(describe)?;
        let agents = match &args.agent {
            Some(id) => collab::agent(&read, &ns, id)
                .map_err(describe)?
                .into_iter()
                .collect(),
            None => collab::agents(&read, &ns, limit + 1).map_err(describe)?,
        };
        let more = agents.len() > limit;
        let items: Vec<Value> = agents
            .into_iter()
            .take(limit)
            .map(|agent| {
                let present = live.iter().filter(|l| l.agent_id == agent.agent_id).count();
                let mut item = json!({
                    "agent": agent.agent_id, "v": agent.version,
                    "open": agent.sessions.len(), "present": present,
                });
                for (key, value) in [
                    ("provider", &agent.provider),
                    ("model", &agent.model),
                    ("runtime", &agent.runtime),
                ] {
                    if let Some(value) = value {
                        item[key] = json!(value);
                    }
                }
                if !agent.capabilities.is_empty() {
                    item["caps"] = json!(agent.capabilities);
                }
                item
            })
            .collect();
        Ok(ToolOutput::Compact(
            json!({ "agents": items, "more": more }),
        ))
    }

    fn agent_disconnect(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            session: String,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let reason = args.reason.unwrap_or_else(|| "disconnected".into());
        if reason.len() > 128 {
            return Err("reason: at most 128 bytes".into());
        }
        let closed = self
            .write(|tx| collab::end_session(tx, &ns, &principal, &args.session, &reason))
            .map_err(describe)?;
        self.collab.presence.leave(&ns, &args.session);
        Ok(ToolOutput::Compact(json!({ "ok": true, "closed": closed })))
    }
}

/// The definitions of the collaboration tools: short descriptions,
/// compact schemas.
pub(super) fn definitions() -> Value {
    let namespace = json!({ "type": "string", "description": "Namespace; default: the server's." });
    let session = json!({ "type": "string", "description": "Session id from agent_register." });
    json!([
        {
            "name": "agent_register",
            "description": "Register this agent (or update what it declares) and open a session. \
                Call once per run; pass `session` to take up a session still open. Returns \
                {agent, session, v, ttl}: send agent_heartbeat within ttl seconds to stay present.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Stable id of this agent, such as backend-agent." },
                    "provider": { "type": "string" },
                    "model": { "type": "string" },
                    "runtime": { "type": "string" },
                    "capabilities": { "type": "array", "items": { "type": "string" }, "description": "Such as rust, testing." },
                    "session": session.clone(),
                    "namespace": namespace.clone()
                },
                "required": ["agent_id"]
            }
        },
        {
            "name": "agent_heartbeat",
            "description": "Stay present (writes nothing). Optionally say what you are doing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": session.clone(),
                    "status": { "type": "string", "description": "Such as working, idle." },
                    "task": { "type": "string", "description": "The task at hand; empty to clear." },
                    "namespace": namespace.clone()
                },
                "required": ["session"]
            }
        },
        {
            "name": "agent_list",
            "description": "Agents present now (default) or, with all, every registered agent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Only this agent." },
                    "all": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000 },
                    "namespace": namespace.clone()
                }
            }
        },
        {
            "name": "agent_disconnect",
            "description": "Close a session (the agent and its work stay).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": session,
                    "reason": { "type": "string" },
                    "namespace": namespace
                },
                "required": ["session"]
            }
        }
    ])
}
