//! The collaboration tools (profile `collaboration`): agents, sessions,
//! presence, tasks and the resources they hold, knowledge kept by version,
//! and what happened since a cursor (`events_sync`). Answers are compact:
//! ids, versions and states, no prose.

use grafeno::Timestamp;
use grafeno_memory::collab::{self, AgentSpec, events, goals, knowledge, tasks};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{McpServer, ToolOutput, ToolResult, describe, parse_args};

/// The tools of the `collaboration` profile.
pub(super) const TOOLS: &[&str] = &[
    "agent_register",
    "agent_start",
    "agent_heartbeat",
    "agent_list",
    "agent_disconnect",
    "task_create",
    "task_get",
    "task_list",
    "task_claim",
    "task_renew",
    "task_end",
    "task_cancel",
    "task_depend",
    "task_unblock",
    "task_checkpoint",
    "task_resume",
    "resource_reserve",
    "resource_release",
    "knowledge_get",
    "knowledge_supersede",
    "knowledge_contradict",
    "knowledge_resolve",
    "events_sync",
    "goal_join",
    "goal_get",
    "goal_end",
];

/// Those that write.
pub(super) const WRITING: &[&str] = &[
    "goal_join",
    "goal_end",
    "agent_register",
    "agent_start",
    "agent_disconnect",
    "task_create",
    "task_claim",
    "task_renew",
    "task_end",
    "task_cancel",
    "task_depend",
    "task_unblock",
    "task_checkpoint",
    "resource_reserve",
    "resource_release",
    "knowledge_supersede",
    "knowledge_contradict",
    "knowledge_resolve",
];

/// A task in a few fields: what an agent needs to decide, not the record.
fn task_brief(task: &tasks::Task, now: Timestamp) -> Value {
    let mut out = json!({
        "id": task.key, "title": task.title,
        "status": task.status_at(now).as_str(), "v": task.version,
    });
    if task.priority != 0 {
        out["priority"] = json!(task.priority);
    }
    if let Some(lease) = task.live_lease(now) {
        out["owner"] = json!(lease.agent);
        out["expires_at"] = json!(lease.expires_at.iso());
    }
    if task.waiting > 0 {
        out["waiting"] = json!(task.waiting);
    }
    if let Some(offer) = task.offered_to(now) {
        out["kept_for"] = json!(offer.agent);
    }
    out
}

fn needs(needs: &[collab::Need]) -> Value {
    Value::Array(
        needs
            .iter()
            .map(|need| match need.mode {
                collab::Mode::Exclusive => json!(need.key),
                mode => json!({ "key": need.key, "mode": mode.as_str() }),
            })
            .collect(),
    )
}

/// A refused transition: the reason and what the caller needs to act on it.
fn refused(key: &str, refusal: &tasks::Refusal) -> Value {
    let mut out = json!({
        "ok": false, "id": key, "error": refusal.code,
        "status": refusal.status.as_str(), "v": refusal.version,
    });
    if let Some(owner) = &refusal.owner {
        out["owner"] = json!(owner);
    }
    if let Some(at) = refusal.expires_at {
        out["expires_at"] = json!(at.iso());
    }
    if let Some(fence) = refusal.fence {
        out["fence"] = json!(fence);
    }
    if !refusal.missing.is_empty() {
        out["missing"] = json!(refusal.missing);
    }
    if !refusal.waiting_on.is_empty() {
        out["waiting_on"] = json!(refusal.waiting_on);
    }
    if !refusal.conflicts.is_empty() {
        out["conflicts"] = Value::Array(
            refusal
                .conflicts
                .iter()
                .map(|c| {
                    json!({
                        "resource": c.resource, "mode": c.mode.as_str(),
                        "task": c.task, "agent": c.agent,
                    })
                })
                .collect(),
        );
    }
    out
}

/// A transition made: the task's id, status and version.
fn done(done: &tasks::Done) -> Value {
    let mut out = json!({
        "ok": true, "id": done.task.key,
        "status": done.task.status.as_str(), "v": done.task.version,
    });
    if done.again {
        out["again"] = json!(true);
    }
    out
}

/// A lease granted.
fn granted(done: &tasks::Done) -> Value {
    let lease = done.task.lease.as_ref().expect("granted");
    let mut out = json!({
        "ok": true, "id": done.task.key, "lease": lease.id, "fence": lease.fence,
        "expires_at": lease.expires_at.iso(), "v": done.task.version,
    });
    if !done.task.held.is_empty() {
        out["resources"] = needs(&done.task.held);
    }
    if let Some(checkpoint) = &done.task.checkpoint {
        out["checkpoint"] = json!(checkpoint);
    }
    if done.again {
        out["again"] = json!(true);
    }
    out
}

impl McpServer {
    /// Who calls, as collaboration binds identities: the account the server
    /// authenticated (`account:ana`), the name the local process was
    /// started `--as` (`as:ana`), or the server's token (`token`); and the
    /// credential, when known.
    pub(super) fn principal(&self) -> (String, Option<String>) {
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

    /// The name the caller acts under in events: the agent registered
    /// for its principal when there is exactly one, else the principal, so
    /// knowledge events name an agent the way task events do.
    pub(super) fn acting_as(&self, ns: &str, principal: &str) -> String {
        let bound: Vec<String> = self
            .db
            .begin_read()
            .ok()
            .and_then(|read| collab::agents(&read, ns, 1_000).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|agent| agent.account == principal)
            .map(|agent| agent.agent_id)
            .collect();
        match bound.as_slice() {
            [only] => only.clone(),
            _ => principal.to_owned(),
        }
    }

    /// An administrator: a superuser account, or the server's token used
    /// as itself (a local process started `--as` someone is that someone).
    fn is_admin(&self) -> bool {
        let caller = crate::auth::current();
        match caller {
            crate::auth::Caller::Account { .. } => caller.is_owner(),
            _ => caller.is_owner() && self.access.actor.is_none(),
        }
    }

    pub(super) fn collab_tool(&self, name: &str, arguments: Value) -> ToolResult {
        if !self.collab.settings.enabled {
            return Err("collaboration is off on this server".into());
        }
        match name {
            "agent_register" => self.agent_register(arguments),
            "agent_start" => self.agent_start(arguments),
            "agent_heartbeat" => self.agent_heartbeat(arguments),
            "agent_list" => self.agent_list(arguments),
            "agent_disconnect" => self.agent_disconnect(arguments),
            "task_create" => self.task_create(arguments),
            "task_get" => self.task_get(arguments),
            "task_list" => self.task_list(arguments),
            "task_claim" => self.task_claim(arguments),
            "task_renew" => self.task_renew(arguments),
            "task_end" => self.task_end(arguments),
            "task_cancel" => self.task_cancel(arguments),
            "task_depend" => self.task_depend(arguments),
            "task_unblock" => self.task_unblock(arguments),
            "task_checkpoint" => self.task_checkpoint(arguments),
            "task_resume" => self.task_resume(arguments),
            "resource_reserve" => self.resource_reserve(arguments),
            "resource_release" => self.resource_release(arguments),
            "knowledge_get" => self.knowledge_get(arguments),
            "knowledge_supersede" => self.knowledge_supersede(arguments),
            "knowledge_contradict" => self.knowledge_contradict(arguments),
            "knowledge_resolve" => self.knowledge_resolve(arguments),
            "events_sync" => self.events_sync(arguments),
            "goal_join" => self.goal_join(arguments),
            "goal_get" => self.goal_get(arguments),
            "goal_end" => self.goal_end(arguments),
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

    /// `agent_register`, then what the agent needs to start: the tasks it
    /// holds, the claimable ones, and how many events wait after the
    /// cursor it keeps. One call instead of four.
    fn agent_start(&self, mut arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Mine {
            /// How many claimable tasks to list (0 to 50).
            #[serde(default)]
            ready: Option<usize>,
            /// The name of the events cursor to count from ("main").
            #[serde(default)]
            cursor_name: Option<String>,
        }
        let mut mine = serde_json::Map::new();
        if let Some(map) = arguments.as_object_mut() {
            for key in ["ready", "cursor_name"] {
                if let Some(value) = map.remove(key) {
                    mine.insert(key.into(), value);
                }
            }
        }
        let mine: Mine = parse_args(Value::Object(mine))?;
        let ns = self
            .ns(&arguments["namespace"].as_str().map(str::to_owned))
            .to_owned();
        let ToolOutput::Compact(mut out) = self.agent_register(arguments)? else {
            return Err("agent_register answered in another form".into());
        };
        let agent = out["agent"].as_str().unwrap_or_default().to_owned();
        let name = mine.cursor_name.unwrap_or_else(|| "main".into());
        collab::check_key("cursor name", &name).map_err(describe)?;
        let (principal, _) = self.principal();
        let now = Timestamp::now();
        let due = tasks::next_expiry(&self.db.begin_read().map_err(describe)?, &ns)
            .map_err(describe)?
            .is_some_and(|at| at <= now);
        if due && !self.access.read_only {
            self.write(|tx| tasks::expire_due(tx, &ns, now, 256))
                .map_err(describe)?;
        }
        let read = self.db.begin_read().map_err(describe)?;
        let (held, cut) = tasks::held_by(&read, &ns, &agent, 50, now).map_err(describe)?;
        out["held"] = held
            .iter()
            .map(|task| {
                let mut brief = task_brief(task, now);
                if let Some(lease) = task.live_lease(now) {
                    brief["lease"] = json!(lease.id);
                    brief["fence"] = json!(lease.fence);
                }
                if let Some(checkpoint) = &task.checkpoint {
                    brief["checkpoint"] = json!(checkpoint);
                }
                brief
            })
            .collect();
        if cut {
            out["held_more"] = json!(true);
        }
        let ready = mine.ready.unwrap_or(5).min(50);
        if ready > 0 {
            out["ready"] = tasks::ready(&read, &ns, ready)
                .map_err(describe)?
                .iter()
                .map(|task| task_brief(task, now))
                .collect();
        }
        let since = events::cursor(&read, &ns, &principal, &name).map_err(describe)?;
        let waiting = events::sync(&read, &ns, since, &events::Filter::default(), 100, now)
            .map_err(describe)?;
        let mut pending = json!({ "cursor": since, "waiting": waiting.items.len() });
        if waiting.more {
            pending["more"] = json!(true);
        }
        if waiting.gap {
            pending["gap"] = json!(true);
        }
        out["events"] = pending;
        let goals = goals::list(&read, &ns, 5).map_err(describe)?;
        if !goals.is_empty() {
            out["goals"] = goals
                .iter()
                .map(|goal| goal_brief(&read, &ns, goal, now))
                .collect::<Result<Vec<_>, String>>()?
                .into();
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

impl McpServer {
    fn task_create(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            #[serde(flatten)]
            task: tasks::NewTask,
            #[serde(default)]
            namespace: Option<String>,
        }
        // `goal` ties the task to a goal; the rest is the task.
        let mut arguments = arguments;
        let goal = arguments
            .as_object_mut()
            .and_then(|map| map.remove("goal"))
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "goal: a goal id".to_string())
            })
            .transpose()?;
        // `id` is the key, as the answers name it.
        if let Some(map) = arguments.as_object_mut()
            && let Some(id) = map.remove("id")
        {
            map.insert("key".into(), id);
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let by = self.acting_as(&ns, &principal);
        let task = self
            .write(|tx| {
                let task = tasks::create(tx, &ns, &principal, &args.task)?;
                if let Some(goal) = &goal {
                    goals::tie(tx, &ns, goal, &task.key, &by)?;
                }
                Ok(task)
            })
            .map_err(describe)?;
        let mut out = json!({ "ok": true, "id": task.key, "v": task.version });
        if let Some(goal) = goal {
            out["goal"] = json!(goal);
        }
        Ok(ToolOutput::Compact(out))
    }

    fn task_get(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            /// Also the history, after this entry (0: from the start).
            #[serde(default)]
            history: Option<u64>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let read = self.db.begin_read().map_err(describe)?;
        let task = tasks::get(&read, &ns, &args.id)
            .map_err(describe)?
            .ok_or_else(|| format!("no task {:?}", args.id))?;
        let now = Timestamp::now();
        let mut out = task_brief(&task, now);
        if let Some(lease) = task.live_lease(now) {
            out["fence"] = json!(lease.fence);
        }
        if let Some(description) = &task.description {
            out["description"] = json!(description);
        }
        if !task.requires.is_empty() {
            out["requires"] = json!(task.requires);
        }
        if let Some(checkpoint) = &task.checkpoint {
            out["checkpoint"] = json!(checkpoint);
        }
        if let Some(reason) = &task.reason {
            out["reason"] = json!(reason);
        }
        if let Some(last) = &task.last {
            out["last"] =
                json!({ "agent": last.agent, "how": last.how.as_str(), "fence": last.fence });
        }
        if !task.depends_on.is_empty() {
            out["depends_on"] = Value::Array(
                task.depends_on
                    .iter()
                    .map(|d| {
                        if d.optional {
                            json!({ "task": d.task, "optional": true })
                        } else {
                            json!(d.task)
                        }
                    })
                    .collect(),
            );
        }
        if !task.resources.is_empty() {
            out["resources"] = needs(&task.resources);
        }
        if !task.held.is_empty() && task.live_lease(now).is_some() {
            out["held"] = needs(&task.held);
        }
        if let Some(after) = args.history {
            let entries = tasks::history(&read, &ns, &task.key, after, 100).map_err(describe)?;
            out["history"] = Value::Array(
                entries
                    .iter()
                    .map(|entry| {
                        let mut item = json!({
                            "seq": entry.seq, "event": entry.event.as_str(),
                            "at": entry.at.iso(), "v": entry.version,
                        });
                        for (key, value) in [
                            ("agent", &entry.agent),
                            ("reason", &entry.reason),
                            ("checkpoint", &entry.checkpoint),
                            ("other", &entry.other),
                        ] {
                            if let Some(value) = value {
                                item[key] = json!(value);
                            }
                        }
                        if let Some(fence) = entry.fence {
                            item["fence"] = json!(fence);
                        }
                        item
                    })
                    .collect(),
            );
        }
        Ok(ToolOutput::Compact(out))
    }

    fn task_list(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            /// Only these statuses (as they are now).
            #[serde(default)]
            status: Vec<tasks::Status>,
            /// Continue after this task id (the previous page's `next`).
            #[serde(default)]
            after: Option<String>,
            #[serde(default)]
            limit: Option<usize>,
            /// The claimable tasks, best first (status and after ignored).
            #[serde(default)]
            ready: bool,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let limit = args.limit.unwrap_or(20).clamp(1, 200);
        let read = self.db.begin_read().map_err(describe)?;
        let now = Timestamp::now();
        if args.ready {
            let found = tasks::ready(&read, &ns, limit).map_err(describe)?;
            let items: Vec<Value> = found.iter().map(|t| task_brief(t, now)).collect();
            return Ok(ToolOutput::Compact(json!({ "tasks": items })));
        }
        let found = tasks::list(
            &read,
            &ns,
            &args.status,
            args.after.as_deref(),
            limit + 1,
            now,
        )
        .map_err(describe)?;
        let more = found.len() > limit;
        let items: Vec<Value> = found
            .iter()
            .take(limit)
            .map(|t| task_brief(t, now))
            .collect();
        let mut out = json!({ "tasks": items });
        if more {
            out["next"] = json!(found[limit - 1].key);
        }
        Ok(ToolOutput::Compact(out))
    }

    fn task_claim(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            /// None: the best ready task this agent can take.
            #[serde(default)]
            id: Option<String>,
            session: String,
            #[serde(default)]
            lease_seconds: Option<u64>,
            #[serde(default)]
            expected_version: Option<u64>,
            /// Without id: ready tasks to look at, at most.
            #[serde(default)]
            scan: Option<usize>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let policy = self.collab.settings.leases;
        let request = tasks::ClaimRequest {
            session: &args.session,
            lease_secs: args.lease_seconds,
            expected_version: args.expected_version,
        };
        let Some(id) = &args.id else {
            let next = self
                .write(|tx| {
                    tasks::claim_next(
                        tx,
                        &ns,
                        &principal,
                        &request,
                        args.scan.unwrap_or(64),
                        &policy,
                        Timestamp::now(),
                    )
                })
                .map_err(describe)?;
            return Ok(ToolOutput::Compact(match &next.done {
                Some(done) => granted(done),
                None => {
                    let mut out =
                        json!({ "ok": false, "error": "none", "examined": next.examined });
                    let read = self.db.begin_read().map_err(describe)?;
                    let why = waiting(&read, &ns, Timestamp::now()).map_err(describe)?;
                    for (key, value) in why {
                        out[key] = value;
                    }
                    out
                }
            }));
        };
        let outcome = self
            .write(|tx| tasks::claim(tx, &ns, &principal, id, &request, &policy, Timestamp::now()))
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(done) => granted(&done),
            Err(refusal) => refused(id, &refusal),
        }))
    }

    fn task_renew(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            lease: String,
            fence: u64,
            #[serde(default)]
            lease_seconds: Option<u64>,
            /// Also mark the task in progress.
            #[serde(default)]
            start: bool,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let policy = self.collab.settings.leases;
        let holder = tasks::Holder {
            account: &principal,
            lease: &args.lease,
            fence: args.fence,
        };
        let outcome = self
            .write(|tx| {
                tasks::renew(
                    tx,
                    &ns,
                    &args.id,
                    &holder,
                    args.lease_seconds,
                    args.start,
                    &policy,
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(done) => {
                let lease = done.task.lease.as_ref().expect("held");
                json!({
                    "ok": true, "id": done.task.key, "expires_at": lease.expires_at.iso(),
                    "status": done.task.status.as_str(), "v": done.task.version,
                })
            }
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }

    fn task_end(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            lease: String,
            fence: u64,
            /// release (default), complete, fail, block or handoff.
            #[serde(default)]
            how: Option<String>,
            /// With handoff: the agent to keep it for.
            #[serde(default)]
            to: Option<String>,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            checkpoint: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let how = match args.how.as_deref().unwrap_or("release") {
            "release" => Some(tasks::End::Release),
            "complete" => Some(tasks::End::Complete),
            "fail" => Some(tasks::End::Fail),
            "block" => Some(tasks::End::Block),
            "handoff" => None,
            other => {
                return Err(format!(
                    "how: release, complete, fail, block or handoff, not {other:?}"
                ));
            }
        };
        if how.is_none() != args.to.is_some() {
            return Err("to: the agent to hand off to, with how handoff (and only then)".into());
        }
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let holder = tasks::Holder {
            account: &principal,
            lease: &args.lease,
            fence: args.fence,
        };
        let offer = self.collab.settings.leases.default_secs;
        let outcome = self
            .write(|tx| {
                let now = Timestamp::now();
                let (reason, checkpoint) = (args.reason.as_deref(), args.checkpoint.as_deref());
                match (how, &args.to) {
                    (Some(how), _) => {
                        tasks::end(tx, &ns, &args.id, &holder, how, reason, checkpoint, now)
                    }
                    (None, Some(to)) => tasks::hand_off(
                        tx, &ns, &args.id, &holder, to, reason, checkpoint, offer, now,
                    ),
                    (None, None) => unreachable!("checked"),
                }
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(ended) => {
                let mut out = done(&ended);
                if let Some(offer) = &ended.task.offer {
                    out["kept_for"] = json!(offer.agent);
                    out["until"] = json!(offer.until.iso());
                }
                out
            }
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }

    fn task_cancel(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let admin = self.is_admin();
        let outcome = self
            .write(|tx| {
                tasks::cancel(
                    tx,
                    &ns,
                    &principal,
                    admin,
                    &args.id,
                    args.reason.as_deref(),
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(ended) => done(&ended),
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }

    fn task_depend(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            on: String,
            #[serde(default)]
            optional: bool,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let admin = self.is_admin();
        let outcome = self
            .write(|tx| {
                tasks::depend(
                    tx,
                    &ns,
                    &principal,
                    admin,
                    &args.id,
                    &args.on,
                    args.optional,
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(made) => {
                let mut out = done(&made);
                out["waiting"] = json!(made.task.waiting);
                out
            }
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }

    fn task_unblock(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let admin = self.is_admin();
        let outcome = self
            .write(|tx| {
                tasks::unblock(
                    tx,
                    &ns,
                    &principal,
                    admin,
                    &args.id,
                    args.reason.as_deref(),
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(made) => done(&made),
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }

    fn resource_reserve(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            lease: String,
            fence: u64,
            resources: Vec<collab::Need>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let holder = tasks::Holder {
            account: &principal,
            lease: &args.lease,
            fence: args.fence,
        };
        let outcome = self
            .write(|tx| {
                tasks::reserve(
                    tx,
                    &ns,
                    &args.id,
                    &holder,
                    &args.resources,
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(made) => {
                let mut out = done(&made);
                out["resources"] = needs(&made.task.held);
                out
            }
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }

    fn resource_release(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            lease: String,
            fence: u64,
            /// These keys; all when empty or absent.
            #[serde(default)]
            resources: Vec<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let holder = tasks::Holder {
            account: &principal,
            lease: &args.lease,
            fence: args.fence,
        };
        let outcome = self
            .write(|tx| {
                tasks::free(
                    tx,
                    &ns,
                    &args.id,
                    &holder,
                    &args.resources,
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(made) => {
                let mut out = done(&made);
                out["resources"] = needs(&made.task.held);
                out
            }
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }
}

fn edge_id(text: &str) -> Result<grafeno::EdgeId, String> {
    let id = crate::api::parse_id(text).map_err(describe)?;
    Ok(grafeno::EdgeId::from_u128(id.as_u128()))
}

impl McpServer {
    fn knowledge_get(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            /// Also the versions of the line, oldest first.
            #[serde(default)]
            line: bool,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let id = crate::api::parse_id(&args.id).map_err(describe)?;
        let read = self.db.begin_read().map_err(describe)?;
        let now = Timestamp::now();
        let at = knowledge::version(&read, &ns, id, now).map_err(describe)?;
        let text = read
            .text(&ns, at.current)
            .map_err(describe)?
            .unwrap_or_default();
        let mut out = json!({
            "id": id, "v": at.version, "current": at.current,
            "current_v": at.current_version, "text": text,
        });
        if !at.branches.is_empty() {
            out["branches"] = json!(at.branches);
        }
        if !at.conflicts.is_empty() {
            // Each side with its text: knowledge_resolve's first and second.
            let side = |id| -> Result<Value, String> {
                let text = read.text(&ns, id).map_err(describe)?.unwrap_or_default();
                Ok(json!({ "id": id, "text": text }))
            };
            let mut conflicts = Vec::new();
            for fact in &at.conflicts {
                let Some(edge) = read.edge(&ns, *fact).map_err(describe)? else {
                    continue;
                };
                conflicts.push(json!({
                    "conflict": fact, "first": side(edge.from)?, "second": side(edge.to)?,
                }));
            }
            out["conflicts"] = Value::Array(conflicts);
        }
        if args.line {
            let steps = knowledge::line(&read, &ns, id, now).map_err(describe)?;
            out["line"] = Value::Array(
                steps
                    .iter()
                    .map(|step| {
                        let mut item =
                            json!({ "id": step.id, "v": step.version, "at": step.at.iso() });
                        for (key, value) in [
                            ("change", &step.change),
                            ("reason", &step.reason),
                            ("by", &step.by),
                        ] {
                            if let Some(value) = value {
                                item[key] = json!(value);
                            }
                        }
                        item
                    })
                    .collect(),
            );
        }
        Ok(ToolOutput::Compact(out))
    }

    fn knowledge_supersede(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            text: String,
            /// The version read; refused if the memory is at another.
            #[serde(default)]
            expected_version: Option<u64>,
            /// supersession (default) or correction.
            #[serde(default)]
            change: knowledge::Change,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            evidence: Vec<String>,
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            label: Option<String>,
            #[serde(default)]
            props: serde_json::Map<String, Value>,
            #[serde(default)]
            embedding: Option<Vec<f32>>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let id = crate::api::parse_id(&args.id).map_err(describe)?;
        let evidence = super::parse_ids(&args.evidence)?;
        let (principal, _) = self.principal();
        let by = self.acting_as(&ns, &principal);
        let replacement = knowledge::Replacement {
            text: args.text,
            name: args.name,
            label: args.label,
            props: args.props,
            embedding: args.embedding,
        };
        let outcome = self
            .write(|tx| {
                knowledge::supersede(
                    tx,
                    &ns,
                    &by,
                    id,
                    args.expected_version,
                    args.change,
                    &replacement,
                    args.reason.as_deref(),
                    &evidence,
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(done) => {
                let mut out =
                    json!({ "ok": true, "id": done.new, "replaces": done.old, "v": done.version });
                if !done.conflicts.is_empty() {
                    out["conflicts"] = json!(done.conflicts);
                }
                out
            }
            Err(stale) => json!({
                "ok": false, "id": id, "error": stale.code,
                "current": stale.current, "v": stale.version, "text": stale.text,
            }),
        }))
    }

    fn knowledge_contradict(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            with: String,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            evidence: Vec<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let a = crate::api::parse_id(&args.id).map_err(describe)?;
        let b = crate::api::parse_id(&args.with).map_err(describe)?;
        let evidence = super::parse_ids(&args.evidence)?;
        let (principal, _) = self.principal();
        let by = self.acting_as(&ns, &principal);
        let (fact, created) = self
            .write(|tx| {
                knowledge::contradict(
                    tx,
                    &ns,
                    &by,
                    a,
                    b,
                    args.reason.as_deref(),
                    &evidence,
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        let mut out = json!({ "ok": true, "conflict": fact });
        if !created {
            out["again"] = json!(true);
        }
        Ok(ToolOutput::Compact(out))
    }

    fn knowledge_resolve(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            conflict: String,
            /// first, second, both or neither.
            outcome: knowledge::Outcome,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            evidence: Vec<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let fact = edge_id(&args.conflict)?;
        let evidence = super::parse_ids(&args.evidence)?;
        let (principal, _) = self.principal();
        let by = self.acting_as(&ns, &principal);
        let (resolution, created) = self
            .write(|tx| {
                knowledge::resolve(
                    tx,
                    &ns,
                    &by,
                    fact,
                    args.outcome,
                    args.reason.as_deref(),
                    &evidence,
                    Timestamp::now(),
                )
            })
            .map_err(describe)?;
        let mut out = json!({ "ok": true, "conflict": fact, "archived": resolution.archived });
        if !created {
            out["again"] = json!(true);
        }
        Ok(ToolOutput::Compact(out))
    }
}

impl McpServer {
    /// What happened since a cursor, filtered. Handing a cursor back keeps
    /// it on the server (the reader handled everything up to it); without
    /// one, the cursor kept is where reading starts. Leases past their time
    /// end first, so their `task.expired` is there to read.
    fn events_sync(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            #[serde(default)]
            cursor: Option<u64>,
            /// The cursor's name, one per reader of a principal ("main").
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            types: Vec<String>,
            #[serde(default)]
            task: Option<String>,
            #[serde(default)]
            entity: Option<String>,
            #[serde(default)]
            room: Option<String>,
            #[serde(default)]
            changes: bool,
            #[serde(default)]
            limit: Option<usize>,
            /// Wait up to this long for something new when nothing is.
            #[serde(default)]
            wait_seconds: Option<u64>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let name = args.name.unwrap_or_else(|| "main".into());
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(args.wait_seconds.unwrap_or(0).min(MAX_WAIT_SECS));
        collab::check_key("cursor name", &name).map_err(describe)?;
        let filter = events::Filter {
            types: args.types,
            task: args.task,
            entity: args
                .entity
                .as_deref()
                .map(crate::api::parse_id)
                .transpose()
                .map_err(describe)?
                .map(|id| id.as_u128()),
            room: args
                .room
                .as_deref()
                .map(crate::api::parse_id)
                .transpose()
                .map_err(describe)?,
            changes: args.changes,
        };
        let (principal, _) = self.principal();
        if !self.access.read_only
            && let Some(cursor) = args.cursor
        {
            let now = Timestamp::now();
            self.write(|tx| events::set_cursor(tx, &ns, &principal, &name, cursor, now))
                .map_err(describe)?;
        }
        let limit = args.limit.unwrap_or(100);
        let synced = loop {
            let now = Timestamp::now();
            if !self.access.read_only {
                self.settle_due(&ns, now)?;
            }
            let read = self.db.begin_read().map_err(describe)?;
            let since = match args.cursor {
                Some(cursor) => cursor,
                None => events::cursor(&read, &ns, &principal, &name).map_err(describe)?,
            };
            let synced = events::sync(&read, &ns, since, &filter, limit, now).map_err(describe)?;
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if !synced.items.is_empty() || synced.gap || left.is_zero() {
                break synced;
            }
            std::thread::sleep(left.min(WAIT_STEP));
        };
        let items: Vec<Value> = synced
            .items
            .iter()
            .map(|item| {
                let mut value = json!(item);
                value["at"] = json!(item.at.iso());
                value
            })
            .collect();
        let unacknowledged = args.cursor.is_none() && !items.is_empty();
        let mut out = json!({ "cursor": synced.cursor, "changes": items });
        if unacknowledged {
            // The kept cursor moves only when handed back: without it the
            // same events come again next time.
            out["ack"] = json!(format!(
                "pass cursor {} back once handled, or these come again",
                synced.cursor
            ));
        }
        if synced.more {
            out["more"] = json!(true);
        }
        if synced.gap {
            out["gap"] = json!(true);
            out["snapshot"] = json!(synced.snapshot);
        }
        Ok(ToolOutput::Compact(out))
    }
}

/// A goal as answers show it: its status, who planned and joined it, and
/// where its tasks stand.
fn goal_brief(
    read: &grafeno::ReadTx,
    ns: &str,
    goal: &goals::Goal,
    now: Timestamp,
) -> Result<Value, String> {
    let progress = goals::progress(read, ns, goal, now).map_err(describe)?;
    let mut out = json!({
        "id": goal.key,
        "title": goal.title,
        "status": goal.status.as_str(),
        "planner": goal.planner,
        "members": goal.members,
        "tasks": {
            "total": progress.total,
            "pending": progress.pending,
            "held": progress.held,
            "blocked": progress.blocked,
            "completed": progress.completed,
            "cancelled": progress.cancelled,
        },
        "v": goal.version,
    });
    if !progress.open.is_empty() {
        out["open"] = Value::Array(progress.open.into_iter().take(50).collect());
    }
    if let Some(summary) = &goal.summary {
        out["summary"] = json!(summary);
    }
    if let (Some(at), Some(by)) = (goal.ended_at, &goal.ended_by) {
        out["ended_at"] = json!(at.iso());
        out["ended_by"] = json!(by);
    }
    Ok(out)
}

impl McpServer {
    /// Opens the goal or joins it: one answer says what to do next.
    fn goal_join(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            title: String,
            #[serde(default)]
            id: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let by = self.acting_as(&ns, &principal);
        let joined = self
            .write(|tx| goals::join(tx, &ns, &by, args.id.as_deref(), &args.title))
            .map_err(describe)?;
        let read = self.db.begin_read().map_err(describe)?;
        let mut out = goal_brief(&read, &ns, &joined.goal, Timestamp::now())?;
        out["role"] = json!(joined.role);
        out["opened"] = json!(joined.opened);
        out["next"] = json!(match joined.role {
            goals::Role::Planner if joined.goal.tasks.is_empty() =>
                "you opened this goal: plan it as tasks (task_create with goal and depends_on), then claim them with the others",
            goals::Role::Planner =>
                "your goal: claim its tasks (task_claim) and close it with goal_end once all are done",
            goals::Role::Member if joined.goal.tasks.is_empty() =>
                "another agent opened this goal and is planning it: wait for its tasks (events_sync with wait_seconds), then claim them; do not start the work on your own",
            goals::Role::Member =>
                "join the work: claim its tasks (task_claim); do not redo what others hold or finished",
            goals::Role::Done =>
                "this goal is over: do not work on it; tell the user what was done (summary)",
        });
        Ok(ToolOutput::Compact(out))
    }

    fn goal_get(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            #[serde(default)]
            id: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let read = self.db.begin_read().map_err(describe)?;
        let now = Timestamp::now();
        if let Some(id) = &args.id {
            let goal = goals::get(&read, &ns, id)
                .map_err(describe)?
                .ok_or_else(|| format!("no goal {id:?}"))?;
            let mut out = goal_brief(&read, &ns, &goal, now)?;
            out["task_ids"] = json!(goal.tasks);
            return Ok(ToolOutput::Compact(out));
        }
        let goals = goals::list(&read, &ns, 20).map_err(describe)?;
        let list: Vec<Value> = goals
            .iter()
            .map(|goal| goal_brief(&read, &ns, goal, now))
            .collect::<Result<_, String>>()?;
        Ok(ToolOutput::Compact(json!({ "goals": list })))
    }

    fn goal_end(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            how: String,
            #[serde(default)]
            summary: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let complete = match args.how.as_str() {
            "complete" => true,
            "cancel" => false,
            other => return Err(format!("how {other:?}: complete or cancel")),
        };
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let by = self.acting_as(&ns, &principal);
        let outcome = self
            .write(|tx| goals::end(tx, &ns, &by, &args.id, complete, args.summary.clone()))
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok(goal) => {
                let read = self.db.begin_read().map_err(describe)?;
                let mut out = goal_brief(&read, &ns, &goal, Timestamp::now())?;
                out["ok"] = json!(true);
                out
            }
            Err(goals::Refusal::Unplanned) => {
                json!({ "ok": false, "error": "unplanned", "hint": "the goal has no task yet: plan it with task_create and goal" })
            }
            Err(goals::Refusal::OpenTasks(open)) => {
                json!({ "ok": false, "error": "open_tasks", "open": open, "hint": "finish or cancel these tasks first" })
            }
            Err(goals::Refusal::Over(status)) => {
                json!({ "ok": false, "error": "over", "status": status.as_str() })
            }
        }))
    }
}

/// The longest an `events_sync` waits for something new.
const MAX_WAIT_SECS: u64 = 60;
/// How often a waiting `events_sync` looks again.
const WAIT_STEP: std::time::Duration = std::time::Duration::from_millis(250);

/// Why no task could be claimed: the open tasks, each with who holds it
/// (until when) or what it waits on, and a hint.
fn waiting(
    read: &grafeno::ReadTx,
    ns: &str,
    now: Timestamp,
) -> grafeno::Result<Vec<(&'static str, Value)>> {
    use tasks::Status;
    let open = [
        Status::Pending,
        Status::Reserved,
        Status::InProgress,
        Status::Blocked,
    ];
    let found = tasks::list(read, ns, &open, None, 51, now)?;
    let mut list = Vec::new();
    let mut soonest: Option<Timestamp> = None;
    for task in found.iter().take(50) {
        let mut item = json!({ "id": task.key, "status": task.status_at(now) });
        if let Some(lease) = task.live_lease(now) {
            item["owner"] = json!(lease.agent);
            item["expires_at"] = json!(lease.expires_at.iso());
            soonest = Some(soonest.map_or(lease.expires_at, |at| at.min(lease.expires_at)));
        }
        let mut blocked_by = Vec::new();
        for dependency in task.depends_on.iter().filter(|d| !d.optional) {
            let done = tasks::get(read, ns, &dependency.task)?
                .is_some_and(|other| other.status_at(now) == Status::Completed);
            if !done {
                blocked_by.push(dependency.task.clone());
            }
        }
        if !blocked_by.is_empty() {
            item["blocked_by"] = json!(blocked_by);
        }
        list.push(item);
    }
    let mut out = vec![];
    if list.is_empty() {
        out.push(("hint", json!("no open task: nothing to claim")));
        return Ok(out);
    }
    out.push(("waiting", Value::Array(list)));
    if found.len() > 50 {
        out.push(("more", json!(true)));
    }
    if let Some(at) = soonest {
        out.push(("next_expiry", json!(at.iso())));
    }
    out.push((
        "hint",
        json!("nothing ready for you: open tasks are held by others or wait on other tasks (or need what you lack); events_sync with wait_seconds waits for a change"),
    ));
    Ok(out)
}

impl McpServer {
    /// What time settles on its own, written down: leases that ran out
    /// end (task.expired) and sessions that went quiet are marked
    /// (agent.absent), so readers see both as events.
    fn settle_due(&self, ns: &str, now: Timestamp) -> Result<(), String> {
        let due = tasks::next_expiry(&self.db.begin_read().map_err(describe)?, ns)
            .map_err(describe)?
            .is_some_and(|at| at <= now);
        if due {
            self.write(|tx| tasks::expire_due(tx, ns, now, 256))
                .map_err(describe)?;
        }
        let lapsed = self.collab.presence.take_lapsed(ns);
        if !lapsed.is_empty() {
            self.write(|tx| collab::note_absent(tx, ns, &lapsed))
                .map_err(describe)?;
        }
        Ok(())
    }

    /// Saves where the work stands, by the lease's holder.
    fn task_checkpoint(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            lease: String,
            fence: u64,
            summary: String,
            #[serde(default)]
            done: Vec<String>,
            #[serde(default)]
            next: Vec<String>,
            #[serde(default)]
            decisions: Vec<String>,
            #[serde(default)]
            files: Vec<String>,
            #[serde(default)]
            commit: Option<String>,
            #[serde(default)]
            tests: Vec<String>,
            #[serde(default)]
            blockers: Vec<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let (principal, _) = self.principal();
        let holder = tasks::Holder {
            account: &principal,
            lease: &args.lease,
            fence: args.fence,
        };
        let change = self
            .db
            .begin_read()
            .and_then(|read| read.changes(&ns, 0, 0))
            .map(|page| page.last)
            .map_err(describe)?;
        let new = grafeno_memory::NewCheckpoint {
            summary: args.summary,
            done: args.done,
            next: args.next,
            decisions: args.decisions,
            files: args.files,
            commit: args.commit,
            tests: args.tests,
            blockers: args.blockers,
            change,
            ..grafeno_memory::NewCheckpoint::default()
        };
        let outcome = self
            .write(|tx| {
                tasks::checkpoint(tx, &ns, &args.id, &holder, new.clone(), Timestamp::now())
            })
            .map_err(describe)?;
        Ok(ToolOutput::Compact(match outcome {
            Ok((saved, id)) => {
                let mut out = done(&saved);
                out["checkpoint"] = json!(id);
                out
            }
            Err(refusal) => refused(&args.id, &refusal),
        }))
    }

    /// What another agent needs to go on with a task.
    fn task_resume(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: String,
            /// The checkpoint already held: not sent again if still the latest.
            #[serde(default)]
            known_checkpoint: Option<String>,
            /// History events at the end (5).
            #[serde(default)]
            history: Option<usize>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let read = self.db.begin_read().map_err(describe)?;
        let now = Timestamp::now();
        let resumed = tasks::resume(&read, &ns, &args.id, args.history.unwrap_or(5).min(50))
            .map_err(describe)?;
        let task = &resumed.task;
        let mut out = task_brief(task, now);
        if let Some(description) = &task.description {
            out["description"] = json!(description);
        }
        if let Some(reason) = &task.reason {
            out["reason"] = json!(reason);
        }
        if let Some(last) = &task.last {
            out["last"] = json!({ "agent": last.agent, "how": last.how.as_str() });
        }
        if !task.resources.is_empty() {
            out["resources"] = needs(&task.resources);
        }
        if let Some(room) = task.room {
            out["room"] = json!(room);
        }
        match &resumed.checkpoint {
            Some(checkpoint)
                if args.known_checkpoint.as_deref() == Some(checkpoint.id.to_string().as_str()) =>
            {
                out["checkpoint"] = json!({ "id": checkpoint.id, "unchanged": true });
            }
            Some(checkpoint) => {
                let mut value = json!({
                    "id": checkpoint.id, "at": checkpoint.at.iso(), "summary": checkpoint.summary,
                });
                for (key, items) in [
                    ("done", &checkpoint.done),
                    ("next", &checkpoint.next),
                    ("decisions", &checkpoint.decisions),
                    ("files", &checkpoint.files),
                    ("tests", &checkpoint.tests),
                    ("blockers", &checkpoint.blockers),
                ] {
                    if !items.is_empty() {
                        value[key] = json!(items);
                    }
                }
                for (key, text) in [("agent", &checkpoint.agent), ("commit", &checkpoint.commit)] {
                    if let Some(text) = text {
                        value[key] = json!(text);
                    }
                }
                out["checkpoint"] = value;
            }
            None => {}
        }
        out["history"] = Value::Array(
            resumed
                .history
                .iter()
                .map(|entry| {
                    let mut item = json!({ "event": entry.event.as_str(), "at": entry.at.iso() });
                    if let Some(agent) = &entry.agent {
                        item["agent"] = json!(agent);
                    }
                    item
                })
                .collect(),
        );
        Ok(ToolOutput::Compact(out))
    }
}

/// The definitions of the collaboration tools: short descriptions,
/// compact schemas.
pub(super) fn definitions() -> Value {
    let namespace = json!({ "type": "string", "description": "Namespace; default: the server's." });
    let session = json!({ "type": "string", "description": "Session id from agent_register." });
    let id = json!({ "type": "string", "description": "Task id." });
    let lease = json!({ "type": "string", "description": "Lease id from task_claim." });
    let fence = json!({ "type": "integer", "description": "Fencing token from task_claim." });
    let strings = json!({ "type": "array", "items": { "type": "string" } });
    let seconds = json!({ "type": "integer", "minimum": 1, "description": "Lease length; the server bounds it." });
    let resources = json!({
        "type": "array",
        "items": { "anyOf": [
            { "type": "string" },
            { "type": "object", "properties": { "key": { "type": "string" }, "mode": { "type": "string", "enum": ["exclusive", "shared"] } }, "required": ["key"] }
        ] },
        "description": "Resource keys (a file, a module, a schema); a key alone is exclusive."
    });
    let statuses = json!({ "type": "string", "enum": ["pending", "reserved", "in_progress", "blocked", "completed", "failed", "cancelled"] });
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
            "name": "agent_start",
            "description": "Start or resume work in one call: registers this agent (as agent_register; pass `session` to take one up) and returns the tasks it holds (`held`, with lease and fence), the claimable ones (`ready`, default 5) and how many events wait after its kept cursor (`events.waiting`: read them with events_sync).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Stable id of this agent." },
                    "provider": { "type": "string" },
                    "model": { "type": "string" },
                    "runtime": { "type": "string" },
                    "capabilities": strings.clone(),
                    "session": session.clone(),
                    "ready": { "type": "integer", "minimum": 0, "maximum": 50 },
                    "cursor_name": { "type": "string", "description": "Events cursor; default main." },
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
                    "session": session.clone(),
                    "reason": { "type": "string" },
                    "namespace": namespace.clone()
                },
                "required": ["session"]
            }
        },
        {
            "name": "task_create",
            "description": "Create a pending task.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Stable task id, such as task-001." },
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "priority": { "type": "integer", "description": "Higher first. Default 0." },
                    "requires": { "type": "array", "items": { "type": "string" }, "description": "Capabilities a claimant must have." },
                    "depends_on": { "type": "array", "items": { "anyOf": [
                        { "type": "string" },
                        { "type": "object", "properties": { "task": { "type": "string" }, "optional": { "type": "boolean" } }, "required": ["task"] }
                    ] }, "description": "Task ids that must be completed first (optional ones only order)." },
                    "resources": resources.clone(),
                    "room": { "type": "string", "description": "Id of the palace room the work belongs to." },
                    "goal": { "type": "string", "description": "Id of the open goal this task is part of (goal_join)." },
                    "namespace": namespace.clone()
                },
                "required": ["id", "title"]
            }
        },
        {
            "name": "task_get",
            "description": "A task: status, version, owner, checkpoint; with history, its events.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(),
                    "history": { "type": "integer", "minimum": 0, "description": "Include history entries after this one (0: all)." },
                    "namespace": namespace.clone()
                },
                "required": ["id"]
            }
        },
        {
            "name": "task_list",
            "description": "Tasks in id order, a page at a time (next); with ready, the claimable ones, best first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "array", "items": statuses },
                    "after": { "type": "string", "description": "The previous page's next." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "ready": { "type": "boolean" },
                    "namespace": namespace.clone()
                }
            }
        },
        {
            "name": "task_claim",
            "description": "Reserve a task for your session (without id: the best ready task you can take). \
                One holder at a time: answers {id, lease, fence, expires_at} or {ok:false, error, owner}. \
                Pass lease and fence to every later task call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(),
                    "session": session.clone(),
                    "lease_seconds": seconds.clone(),
                    "expected_version": { "type": "integer", "description": "Refuse if the task changed since." },
                    "scan": { "type": "integer", "minimum": 1, "maximum": 1024, "description": "Without id: ready tasks to look at." },
                    "namespace": namespace.clone()
                },
                "required": ["session"]
            }
        },
        {
            "name": "task_renew",
            "description": "Extend your lease before expires_at; start marks it in progress.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(), "lease": lease.clone(), "fence": fence.clone(),
                    "lease_seconds": seconds,
                    "start": { "type": "boolean" },
                    "namespace": namespace.clone()
                },
                "required": ["id", "lease", "fence"]
            }
        },
        {
            "name": "task_checkpoint",
            "description": "Save where your task stands (holder only): enough for another agent to go on from it alone.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(),
                    "lease": lease.clone(),
                    "fence": fence.clone(),
                    "summary": { "type": "string" },
                    "done": strings.clone(),
                    "next": strings.clone(),
                    "decisions": strings.clone(),
                    "files": strings.clone(),
                    "commit": { "type": "string" },
                    "tests": strings.clone(),
                    "blockers": strings.clone(),
                    "namespace": namespace.clone()
                },
                "required": ["id", "lease", "fence", "summary"]
            }
        },
        {
            "name": "task_resume",
            "description": "Take a task up: the task, its latest checkpoint (not again if known_checkpoint is still it) and its last events.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(),
                    "known_checkpoint": { "type": "string" },
                    "history": { "type": "integer", "minimum": 0, "maximum": 50 },
                    "namespace": namespace.clone()
                },
                "required": ["id"]
            }
        },
        {
            "name": "task_end",
            "description": "End your lease: release (give it back), complete, fail, block (until task_unblock) \
                or handoff (kept for agent `to` a while); name the checkpoint to resume from.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(), "lease": lease.clone(), "fence": fence.clone(),
                    "how": { "type": "string", "enum": ["release", "complete", "fail", "block", "handoff"] },
                    "to": { "type": "string", "description": "With handoff: the agent id." },
                    "reason": { "type": "string", "description": "Such as done, blocked, quota_exhausted." },
                    "checkpoint": { "type": "string", "description": "Checkpoint id to resume from." },
                    "namespace": namespace.clone()
                },
                "required": ["id", "lease", "fence"]
            }
        },
        {
            "name": "task_cancel",
            "description": "Cancel a task (its creator or an administrator); any lease on it ends.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(),
                    "reason": { "type": "string" },
                    "namespace": namespace.clone()
                },
                "required": ["id"]
            }
        },
        {
            "name": "task_depend",
            "description": "Make task id depend on task on (its creator); refused if it would close a cycle.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(),
                    "on": { "type": "string", "description": "The task to wait for." },
                    "optional": { "type": "boolean", "description": "Only an ordering hint." },
                    "namespace": namespace.clone()
                },
                "required": ["id", "on"]
            }
        },
        {
            "name": "task_unblock",
            "description": "Set a blocked or failed task pending again.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(),
                    "reason": { "type": "string" },
                    "namespace": namespace.clone()
                },
                "required": ["id"]
            }
        },
        {
            "name": "resource_reserve",
            "description": "Reserve resources for your lease: all or none; a refusal names who holds them. \
                Released with the lease.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id.clone(), "lease": lease.clone(), "fence": fence.clone(),
                    "resources": resources,
                    "namespace": namespace.clone()
                },
                "required": ["id", "lease", "fence", "resources"]
            }
        },
        {
            "name": "resource_release",
            "description": "Give back resources held by your lease (all when none named).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id, "lease": lease, "fence": fence,
                    "resources": { "type": "array", "items": { "type": "string" } },
                    "namespace": namespace.clone()
                },
                "required": ["id", "lease", "fence"]
            }
        },
        {
            "name": "knowledge_get",
            "description": "A memory's version (v) and its line's current version (current, current_v, text); \
                open conflicts; with line, every version and why it changed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Memory id." },
                    "line": { "type": "boolean" },
                    "namespace": namespace.clone()
                },
                "required": ["id"]
            }
        },
        {
            "name": "knowledge_supersede",
            "description": "Write a new version of a memory. Refused ({ok:false, error, current, v, text}) \
                if it is not the current version, or not at expected_version: read, then decide.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The memory replaced." },
                    "text": { "type": "string" },
                    "expected_version": { "type": "integer", "description": "The version you read." },
                    "change": { "type": "string", "enum": ["supersession", "correction"], "description": "supersession: things changed; correction: it was wrong." },
                    "reason": { "type": "string" },
                    "evidence": { "type": "array", "items": { "type": "string" }, "description": "Ids of memories that support it." },
                    "name": { "type": "string" },
                    "label": { "type": "string", "description": "Default: the old version's labels." },
                    "props": { "type": "object" },
                    "embedding": { "type": "array", "items": { "type": "number" } },
                    "namespace": namespace.clone()
                },
                "required": ["id", "text"]
            }
        },
        {
            "name": "knowledge_contradict",
            "description": "Record that two memories contradict each other; it stays open until knowledge_resolve.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "with": { "type": "string" },
                    "reason": { "type": "string" },
                    "evidence": { "type": "array", "items": { "type": "string" } },
                    "namespace": namespace.clone()
                },
                "required": ["id", "with"]
            }
        },
        {
            "name": "knowledge_resolve",
            "description": "Settle a contradiction (knowledge_get names its first and second): first or second holds (the other is archived as wrong), \
                both hold, or neither. Recorded with who decided and why.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "conflict": { "type": "string", "description": "The conflict id from knowledge_contradict or knowledge_get." },
                    "outcome": { "type": "string", "enum": ["first", "second", "both", "neither"] },
                    "reason": { "type": "string" },
                    "evidence": { "type": "array", "items": { "type": "string" } },
                    "namespace": namespace.clone()
                },
                "required": ["conflict", "outcome"]
            }
        },
        {
            "name": "events_sync",
            "description": "What happened since your cursor, oldest first: {cursor, changes:[{seq, type, id, v, key, agent, other}], more}. \
                Pass back the cursor you got once you handled it: it is kept for you (by name), and you get exactly what came after; until you do, the same events come again. \
                By default: tasks, goals, knowledge (versions, contradictions), agents and the memories others record (memory.recorded). \
                gap: the log no longer holds it; snapshot is the open tasks now. \
                Leases that ran out show as task.expired and agents that stopped sending heartbeats as agent.absent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cursor": { "type": "integer", "minimum": 0, "description": "Handled up to here; default: the cursor kept." },
                    "name": { "type": "string", "description": "Your cursor's name (default main), e.g. your agent id." },
                    "types": { "type": "array", "items": { "type": "string" }, "description": "Types or families: task, task.claimed, knowledge, agent." },
                    "task": { "type": "string", "description": "Only this task's events." },
                    "entity": { "type": "string", "description": "Only events of or naming this id." },
                    "room": { "type": "string", "description": "Only records anchored in this room or palace (id)." },
                    "changes": { "type": "boolean", "description": "Also ordinary changes (type change)." },
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": 60, "description": "When nothing new is there yet, wait up to this long for it (a task freed, a lease run out, a teammate's memory) instead of calling again and again. Default 0." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000 },
                    "namespace": namespace.clone()
                }
            }
        },
        {
            "name": "goal_join",
            "description": "Call first, with the user's request as title, before planning or writing anything: \
                agents given the same request share one goal. The first opens it (role planner: plan it as tasks with task_create and goal), \
                the others join it (role member: claim its tasks, do not start the work alone); \
                a goal already over answers role done: stop and report its summary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "The request, as the user gave it." },
                    "id": { "type": "string", "description": "A goal id, when known (otherwise found by title, or the one open goal)." },
                    "namespace": namespace.clone()
                },
                "required": ["title"]
            }
        },
        {
            "name": "goal_get",
            "description": "A goal and where its tasks stand (open ones with their holders); without id, the goals, open first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "namespace": namespace.clone()
                }
            }
        },
        {
            "name": "goal_end",
            "description": "Close a goal: complete (every task tied to it must be completed or cancelled) or cancel, with a summary of what was done. \
                Every agent on it then sees goal.completed and stops.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "how": { "type": "string", "enum": ["complete", "cancel"] },
                    "summary": { "type": "string", "description": "What was done, for the user and the other agents." },
                    "namespace": namespace
                },
                "required": ["id", "how"]
            }
        }
    ])
}
