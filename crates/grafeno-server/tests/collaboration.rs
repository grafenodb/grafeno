//! Collaborative memory, Phase 1: agents, sessions and presence, over MCP
//! and over the HTTP API, with the tool profiles that keep them out of
//! clients that do not ask for them.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use grafeno::Grafeno;
use grafeno_server::collaboration::{Collaboration, CollaborationSettings};
use grafeno_server::http::{AppState, router};
use grafeno_server::mcp::{McpAccess, McpServer, Profiles};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const NS: &str = "team";

fn server(db: &Arc<Grafeno>, collab: &Arc<Collaboration>, actor: &str) -> McpServer {
    McpServer::shared(db.clone(), NS.into())
        .with_access(McpAccess {
            actor: Some(grafeno::Actor {
                name: actor.into(),
                own_only: false,
                view: None,
            }),
            ..McpAccess::default()
        })
        .with_profiles(Profiles::ALL)
        .with_collaboration(collab.clone())
}

/// The tool's structured answer, or its error text.
fn call(server: &McpServer, name: &str, arguments: Value) -> Result<Value, String> {
    let out = server.call(name, arguments).unwrap();
    if out["isError"] == json!(true) {
        Err(out["content"][0]["text"].as_str().unwrap().to_owned())
    } else {
        // Compact answers: the text is the same JSON, without spaces.
        let text = out["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains('\n'), "compact: {text}");
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            out["structuredContent"]
        );
        Ok(out["structuredContent"].clone())
    }
}

/// A tool's structured answer, compact or not, or its error text.
fn answer(server: &McpServer, name: &str, arguments: Value) -> Result<Value, String> {
    let out = server.call(name, arguments).unwrap();
    if out["isError"] == json!(true) {
        Err(out["content"][0]["text"].as_str().unwrap().to_owned())
    } else {
        Ok(out["structuredContent"].clone())
    }
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn profiles_decide_which_tools_are_offered() {
    let db = Grafeno::in_memory().unwrap();
    let default = McpServer::new(db, NS.into());
    let memory = names(&default.tool_list());
    assert!(memory.contains(&"remember".to_owned()));
    assert!(!memory.iter().any(|name| name.starts_with("agent_")));
    // Calling a tool outside the profile is refused, not run.
    let out = default
        .call("agent_register", json!({ "agent_id": "a" }))
        .unwrap();
    assert_eq!(out["isError"], true, "{out}");

    let collab_only = McpServer::new(Grafeno::in_memory().unwrap(), NS.into())
        .with_profiles(Profiles::parse(&["collaboration".into()]).unwrap().0);
    let listed = names(&collab_only.tool_list());
    assert_eq!(
        listed,
        [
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
            "task_checkpoint",
            "task_resume",
            "task_end",
            "task_cancel",
            "task_depend",
            "task_unblock",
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
            "batch"
        ]
    );
    let out = collab_only.call("recall", json!({ "query": "x" })).unwrap();
    assert_eq!(out["isError"], true);
    let bytes = serde_json::to_string(&collab_only.tool_list())
        .unwrap()
        .len();
    let all = serde_json::to_string(&default.tool_list()).unwrap().len();
    // A third of the memory tools; `worker` is smaller still (tests/profiles.rs).
    assert!(
        bytes * 5 < all * 2,
        "collaboration {bytes} bytes, memory {all}"
    );

    let (read_only, flagged) = Profiles::parse(&["read-only".into()]).unwrap();
    assert!(flagged && read_only.memory && !read_only.collaboration);
    assert!(Profiles::parse(&["nonsense".into()]).is_err());

    // Off in the settings: neither listed nor run.
    let off = Arc::new(Collaboration::new(CollaborationSettings {
        enabled: false,
        ..CollaborationSettings::default()
    }));
    let server = McpServer::new(Grafeno::in_memory().unwrap(), NS.into())
        .with_profiles(Profiles::ALL)
        .with_collaboration(off);
    assert!(
        !names(&server.tool_list())
            .iter()
            .any(|n| n.starts_with("agent_"))
    );
    let out = server.call("agent_list", json!({})).unwrap();
    assert_eq!(out["isError"], true);
}

#[test]
fn an_agent_registers_beats_and_disconnects_and_heartbeats_write_nothing() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let commits = Arc::new(AtomicU64::new(0));
    let counter = commits.clone();
    db.on_commit(move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
    });
    let collab = Arc::new(Collaboration::default());
    let ana = server(&db, &collab, "ana");

    let first = call(
        &ana,
        "agent_register",
        json!({ "agent_id": "backend-agent", "provider": "acme", "runtime": "cli",
                "capabilities": ["rust", "testing"] }),
    )
    .unwrap();
    assert_eq!(first["ok"], true);
    assert_eq!(first["created"], true);
    assert_eq!(first["v"], 1);
    let session = first["session"].as_str().unwrap().to_owned();

    // Heartbeats: no commit at all.
    let before = commits.load(Ordering::Relaxed);
    let changes_before = db.begin_read().unwrap().changes(NS, 0, 1).unwrap().last;
    for i in 0..200 {
        let beat = call(
            &ana,
            "agent_heartbeat",
            json!({ "session": session, "status": "working", "task": format!("task-{i}") }),
        )
        .unwrap();
        assert_eq!(beat["ok"], true);
        assert_eq!(beat["ttl"], 60);
    }
    assert_eq!(
        commits.load(Ordering::Relaxed),
        before,
        "a heartbeat committed"
    );
    assert_eq!(
        db.begin_read().unwrap().changes(NS, 0, 1).unwrap().last,
        changes_before
    );

    let present = call(&ana, "agent_list", json!({})).unwrap();
    assert_eq!(present["present"][0]["agent"], "backend-agent");
    assert_eq!(present["present"][0]["task"], "task-199");

    // Taking the session up again writes nothing either.
    let resumed = call(
        &ana,
        "agent_register",
        json!({ "agent_id": "backend-agent", "session": session }),
    )
    .unwrap();
    assert_eq!(resumed["resumed"], true);
    assert_eq!(resumed["session"], session.as_str());
    assert_eq!(commits.load(Ordering::Relaxed), before);

    // A second session of the same agent.
    let second = call(
        &ana,
        "agent_register",
        json!({ "agent_id": "backend-agent", "provider": "acme",
        "runtime": "cli", "capabilities": ["rust", "testing"] }),
    )
    .unwrap();
    assert_ne!(second["session"], first["session"]);
    let all = call(&ana, "agent_list", json!({ "all": true })).unwrap();
    assert_eq!(all["agents"][0]["open"], 2);
    assert_eq!(all["agents"][0]["present"], 2);
    assert_eq!(all["agents"][0]["caps"], json!(["rust", "testing"]));

    let closed = call(&ana, "agent_disconnect", json!({ "session": session })).unwrap();
    assert_eq!(closed["closed"], true);
    let again = call(&ana, "agent_disconnect", json!({ "session": session })).unwrap();
    assert_eq!(again["closed"], false);
    let refused = call(&ana, "agent_heartbeat", json!({ "session": session })).unwrap_err();
    assert!(refused.contains("closed"), "{refused}");
    // The agent and its projection stay.
    let all = call(&ana, "agent_list", json!({ "all": true })).unwrap();
    assert_eq!(all["agents"][0]["open"], 1);
    let rows = db
        .begin_read()
        .unwrap()
        .nodes_with_label(NS, "Agent")
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn another_principal_cannot_take_an_agent_or_its_session() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let ana = server(&db, &collab, "ana");
    let bob = server(&db, &collab, "bob");
    let registered = call(
        &ana,
        "agent_register",
        json!({ "agent_id": "backend-agent" }),
    )
    .unwrap();
    let session = registered["session"].as_str().unwrap();

    let refused = call(
        &bob,
        "agent_register",
        json!({ "agent_id": "backend-agent" }),
    )
    .unwrap_err();
    assert!(refused.contains("another principal"), "{refused}");
    let refused = call(&bob, "agent_heartbeat", json!({ "session": session })).unwrap_err();
    assert!(refused.contains("another principal"), "{refused}");
    let refused = call(&bob, "agent_disconnect", json!({ "session": session })).unwrap_err();
    assert!(refused.contains("another principal"), "{refused}");
    // Taking up ana's session by its id registers bob's own agent instead.
    let other = call(
        &bob,
        "agent_register",
        json!({ "agent_id": "bob-agent", "session": session }),
    )
    .unwrap();
    assert_ne!(other["session"], session);
}

#[test]
fn presence_survives_a_restart_of_the_registry_from_the_session_record() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let first = Arc::new(Collaboration::default());
    let registered = call(
        &server(&db, &first, "ana"),
        "agent_register",
        json!({ "agent_id": "a" }),
    )
    .unwrap();
    let session = registered["session"].as_str().unwrap();
    // A new process: empty presence, the session still open on disk.
    let restarted = Arc::new(Collaboration::default());
    let ana = server(&db, &restarted, "ana");
    assert_eq!(
        call(&ana, "agent_list", json!({})).unwrap()["present"],
        json!([])
    );
    call(&ana, "agent_heartbeat", json!({ "session": session })).unwrap();
    assert_eq!(
        call(&ana, "agent_list", json!({})).unwrap()["present"][0]["agent"],
        "a"
    );
}

// ------------------------------------------------------------- over HTTP

const OWNER: &str = "collaboration-owner";

async fn request(app: &Router, method: &str, key: &str, uri: &str, body: Value) -> (bool, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(if method == "GET" {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (
        status.is_success() && value["isError"] != json!(true),
        value,
    )
}

async fn key(app: &Router, name: &str) -> String {
    let (ok, body) = request(
        app,
        "POST",
        OWNER,
        "/v1/keys",
        json!({ "name": name, "grants": [{ "namespace": NS, "role": "write" }] }),
    )
    .await;
    assert!(ok, "{body}");
    body["secret"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn agents_over_http_are_bound_to_their_keys() {
    let app = router(AppState::new(
        Arc::new(Grafeno::in_memory().unwrap()),
        Some(OWNER),
    ));
    // Listing keeps its old answer unless a profile is asked for.
    let (ok, listed) = request(&app, "GET", OWNER, "/v1/team/tools", Value::Null).await;
    assert!(ok, "{listed}");
    assert!(
        !names(&listed["tools"])
            .iter()
            .any(|n| n.starts_with("agent_"))
    );
    let (ok, listed) = request(
        &app,
        "GET",
        OWNER,
        "/v1/team/tools?profile=collaboration",
        Value::Null,
    )
    .await;
    assert!(ok, "{listed}");
    assert_eq!(names(&listed["tools"]).len(), 27);

    let ana = key(&app, "ana").await;
    let bob = key(&app, "bob").await;
    let (ok, registered) = request(
        &app,
        "POST",
        &ana,
        "/v1/team/tools/agent_register",
        json!({ "agent_id": "backend-agent", "provider": "acme" }),
    )
    .await;
    assert!(ok, "{registered}");
    let session = registered["structuredContent"]["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let (ok, refused) = request(
        &app,
        "POST",
        &bob,
        "/v1/team/tools/agent_register",
        json!({ "agent_id": "backend-agent" }),
    )
    .await;
    assert!(!ok, "{refused}");
    let (ok, refused) = request(
        &app,
        "POST",
        &bob,
        "/v1/team/tools/agent_heartbeat",
        json!({ "session": session }),
    )
    .await;
    assert!(!ok, "{refused}");
    let (ok, beat) = request(
        &app,
        "POST",
        &ana,
        "/v1/team/tools/agent_heartbeat",
        json!({ "session": session, "status": "working" }),
    )
    .await;
    assert!(ok, "{beat}");
    // Presence is shared by every request of the server.
    let (ok, present) = request(&app, "POST", &bob, "/v1/team/tools/agent_list", json!({})).await;
    assert!(ok, "{present}");
    assert_eq!(
        present["structuredContent"]["present"][0]["status"],
        "working"
    );
    // The projection is readable with GQ.
    let (ok, rows) = request(
        &app,
        "POST",
        OWNER,
        "/v1/team/query",
        json!({ "query": "MATCH (a:Agent) RETURN a.agent_id AS id, a.account AS account" }),
    )
    .await;
    assert!(ok, "{rows}");
    let text = rows.to_string();
    assert!(text.contains("backend-agent"), "{text}");
    assert!(text.contains("account:"), "{text}");
}

// ------------------------------------------------------------- tasks

fn session_of(server: &McpServer, agent: &str) -> String {
    call(server, "agent_register", json!({ "agent_id": agent })).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn simultaneous_claims_over_mcp_have_exactly_one_winner() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let lead = server(&db, &collab, "lead");
    call(
        &lead,
        "task_create",
        json!({ "id": "task-001", "title": "Shared work" }),
    )
    .unwrap();
    let agents: Vec<(McpServer, String)> = ["reviewer", "tester", "builder"]
        .iter()
        .cycle()
        .take(30)
        .enumerate()
        .map(|(i, name)| {
            let server = server(&db, &collab, &format!("{name}-{i}"));
            let session = session_of(&server, &format!("{name}-{i}"));
            (server, session)
        })
        .collect();
    let barrier = Arc::new(std::sync::Barrier::new(agents.len()));
    let handles: Vec<_> = agents
        .into_iter()
        .map(|(server, session)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                call(
                    &server,
                    "task_claim",
                    json!({ "id": "task-001", "session": session }),
                )
                .unwrap()
            })
        })
        .collect();
    let answers: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let won: Vec<&Value> = answers.iter().filter(|a| a["ok"] == true).collect();
    assert_eq!(won.len(), 1, "{answers:?}");
    assert_eq!(won[0]["fence"], 1);
    for lost in answers.iter().filter(|a| a["ok"] == false) {
        assert_eq!(lost["error"], "unavailable");
        assert!(lost["owner"].is_string());
        // Compact: a refusal is a handful of fields.
        assert!(lost.to_string().len() < 200, "{lost}");
    }
}

#[test]
fn a_release_hands_the_task_on_and_the_old_lease_is_refused() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let builder = server(&db, &collab, "builder");
    let tester = server(&db, &collab, "tester");
    let (c, a) = (
        session_of(&builder, "builder"),
        session_of(&tester, "tester"),
    );
    call(
        &builder,
        "task_create",
        json!({ "id": "task-001", "title": "Auth" }),
    )
    .unwrap();
    let claimed = call(
        &builder,
        "task_claim",
        json!({ "id": "task-001", "session": c, "lease_seconds": 900, "expected_version": 1 }),
    )
    .unwrap();
    assert_eq!(claimed["ok"], true);
    let (lease, fence) = (claimed["lease"].clone(), claimed["fence"].clone());
    let refused = call(
        &tester,
        "task_claim",
        json!({ "id": "task-001", "session": a }),
    )
    .unwrap();
    assert_eq!(refused["error"], "unavailable");
    assert_eq!(refused["owner"], "builder");
    // Another agent cannot end builder's lease, even knowing it.
    let stolen = call(
        &tester,
        "task_end",
        json!({ "id": "task-001", "lease": lease, "fence": fence }),
    )
    .unwrap();
    assert_eq!(stolen["error"], "not_holder");
    let started = call(
        &builder,
        "task_renew",
        json!({ "id": "task-001", "lease": lease, "fence": fence, "start": true }),
    )
    .unwrap();
    assert_eq!(started["status"], "in_progress");
    let released = call(
        &builder,
        "task_end",
        json!({ "id": "task-001", "lease": lease, "fence": fence,
                "reason": "quota_exhausted", "checkpoint": "checkpoint-004" }),
    )
    .unwrap();
    assert_eq!(released["status"], "pending");
    let taken = call(
        &tester,
        "task_claim",
        json!({ "id": "task-001", "session": a }),
    )
    .unwrap();
    assert_eq!(taken["ok"], true);
    assert!(taken["fence"].as_u64() > fence.as_u64());
    for how in ["release", "complete", "fail"] {
        let stale = call(
            &builder,
            "task_end",
            json!({ "id": "task-001", "lease": lease, "fence": fence, "how": how }),
        )
        .unwrap();
        assert_eq!(stale["ok"], false, "{how}");
        assert_eq!(stale["error"], "stale", "{how}");
    }
    let got = call(
        &tester,
        "task_get",
        json!({ "id": "task-001", "history": 0 }),
    )
    .unwrap();
    assert_eq!(got["owner"], "tester");
    assert_eq!(got["checkpoint"], "checkpoint-004");
    assert_eq!(got["last"]["agent"], "builder");
    let events: Vec<&str> = got["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        events,
        ["created", "claimed", "started", "released", "claimed"]
    );
    let listed = call(&tester, "task_list", json!({ "status": ["reserved"] })).unwrap();
    assert_eq!(listed["tasks"][0]["id"], "task-001");
    // Only the creator (or an administrator) cancels.
    let refused = call(&tester, "task_cancel", json!({ "id": "task-001" })).unwrap_err();
    assert!(refused.contains("creator"), "{refused}");
    let cancelled = call(&builder, "task_cancel", json!({ "id": "task-001" })).unwrap();
    assert_eq!(cancelled["status"], "cancelled");
}

#[tokio::test]
async fn gq_rest_and_batch_cannot_change_a_task() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let state = AppState::new(db.clone(), Some(OWNER));
    let collab = state.collaboration.clone();
    let app = router(state);
    let lead = server(&db, &collab, "lead");
    call(
        &lead,
        "task_create",
        json!({ "id": "t1", "title": "Guarded" }),
    )
    .unwrap();
    let node = db
        .begin_read()
        .unwrap()
        .nodes_with_label(NS, "Task")
        .unwrap()[0];

    let (ok, body) = request(
        &app,
        "POST",
        OWNER,
        "/v1/team/query",
        json!({ "query": "MATCH (t:Task) SET t.status = 'completed' RETURN t" }),
    )
    .await;
    assert!(!ok, "GQ changed a task: {body}");
    let (ok, body) = request(
        &app,
        "PATCH",
        OWNER,
        &format!("/v1/team/nodes/{node}"),
        json!({ "props": { "owner": "mallory" } }),
    )
    .await;
    assert!(!ok, "REST changed a task: {body}");
    let (ok, body) = request(
        &app,
        "POST",
        OWNER,
        "/v1/team/batch",
        json!({ "ops": [{ "op": "create_node", "node": { "labels": ["Task"], "props": { "@collab": "task", "task": "forged" } } }] }),
    )
    .await;
    assert!(!ok, "a batch forged a task: {body}");
    let (ok, body) = request(
        &app,
        "POST",
        OWNER,
        "/v1/team/query",
        json!({ "query": "MATCH (t:Task) DETACH DELETE t" }),
    )
    .await;
    assert!(!ok, "GQ deleted a task: {body}");
    // Reading is not restricted.
    let (ok, rows) = request(
        &app,
        "POST",
        OWNER,
        "/v1/team/query",
        json!({ "query": "MATCH (t:Task) RETURN t.status AS status, t.version AS v" }),
    )
    .await;
    assert!(ok, "{rows}");
    assert!(rows.to_string().contains("pending"), "{rows}");
    // A user's own Task nodes stay theirs.
    let (ok, body) = request(
        &app,
        "POST",
        OWNER,
        "/v1/team/query",
        json!({ "query": "CREATE (t:Task {name: 'mine'}) SET t.status = 'done' RETURN t" }),
    )
    .await;
    assert!(ok, "{body}");
}

#[test]
fn agents_work_through_a_task_graph_with_resources_over_mcp() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let lead = server(&db, &collab, "lead");
    let builder = server(&db, &collab, "builder");
    let tester = server(&db, &collab, "tester");
    let (b, t) = (
        session_of(&builder, "builder"),
        session_of(&tester, "tester"),
    );
    for task in [
        json!({ "id": "schema", "title": "Schema", "priority": 1, "resources": [{ "key": "db", "mode": "shared" }] }),
        json!({ "id": "api", "title": "API", "priority": 5, "depends_on": ["schema"],
                "resources": ["src/api.rs", { "key": "db", "mode": "shared" }] }),
        json!({ "id": "migrate", "title": "Migrate", "resources": ["db"] }),
    ] {
        assert_eq!(call(&lead, "task_create", task).unwrap()["ok"], true);
    }
    // A cycle is refused, with the path.
    let cycle = call(&lead, "task_depend", json!({ "id": "schema", "on": "api" })).unwrap_err();
    assert!(cycle.contains("schema → api → schema"), "{cycle}");
    // Only what can be claimed, best first: api waits for schema.
    let ready = call(&lead, "task_list", json!({ "ready": true })).unwrap();
    let ids: Vec<&str> = ready["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["schema", "migrate"]);
    let waiting = call(&builder, "task_claim", json!({ "id": "api", "session": b })).unwrap();
    assert_eq!(
        (waiting["error"].as_str(), &waiting["waiting_on"]),
        (Some("waiting"), &json!(["schema"]))
    );

    // Without an id: the best ready task.
    let schema = call(&tester, "task_claim", json!({ "session": t })).unwrap();
    assert_eq!(
        (schema["id"].as_str(), &schema["resources"]),
        (Some("schema"), &json!([{ "key": "db", "mode": "shared" }]))
    );
    // migrate needs db exclusive: held shared by schema.
    let blocked = call(
        &builder,
        "task_claim",
        json!({ "id": "migrate", "session": b }),
    )
    .unwrap();
    assert_eq!(blocked["error"], "resources");
    assert_eq!(blocked["conflicts"][0]["task"], "schema");
    let nothing = call(&builder, "task_claim", json!({ "session": b })).unwrap();
    assert_eq!(nothing["error"], "none");
    // Completing schema lets api go.
    let completed = call(
        &tester,
        "task_end",
        json!({ "id": "schema", "lease": schema["lease"], "fence": schema["fence"], "how": "complete" }),
    )
    .unwrap();
    assert_eq!(completed["status"], "completed");
    let api = call(&builder, "task_claim", json!({ "session": b })).unwrap();
    assert_eq!(api["id"], "api");
    assert_eq!(
        api["resources"],
        json!([{ "key": "db", "mode": "shared" }, "src/api.rs"]),
        "in key order"
    );
    let more = call(
        &builder,
        "resource_reserve",
        json!({ "id": "api", "lease": api["lease"], "fence": api["fence"], "resources": ["docs/api.md"] }),
    )
    .unwrap();
    assert_eq!(more["resources"].as_array().unwrap().len(), 3);

    // Handed off to the tester: kept for it, with the checkpoint.
    let handed = call(
        &builder,
        "task_end",
        json!({ "id": "api", "lease": api["lease"], "fence": api["fence"], "how": "handoff",
                "to": "tester", "checkpoint": "cp-7", "reason": "quota_exhausted" }),
    )
    .unwrap();
    assert_eq!(
        (handed["status"].as_str(), handed["kept_for"].as_str()),
        (Some("pending"), Some("tester"))
    );
    let kept = call(&builder, "task_claim", json!({ "id": "api", "session": b })).unwrap();
    assert_eq!(
        (kept["error"].as_str(), kept["owner"].as_str()),
        (Some("unavailable"), Some("tester"))
    );
    let taken = call(&tester, "task_claim", json!({ "session": t })).unwrap();
    assert_eq!(
        (taken["id"].as_str(), taken["checkpoint"].as_str()),
        (Some("api"), Some("cp-7"))
    );
    // Blocked, then unblocked by its last holder.
    let blocked = call(
        &tester,
        "task_end",
        json!({ "id": "api", "lease": taken["lease"], "fence": taken["fence"], "how": "block", "reason": "needs a decision" }),
    )
    .unwrap();
    assert_eq!(blocked["status"], "blocked");
    assert!(call(&builder, "task_unblock", json!({ "id": "api" })).is_err());
    let open = call(&tester, "task_unblock", json!({ "id": "api" })).unwrap();
    assert_eq!(open["status"], "pending");
    let got = call(&lead, "task_get", json!({ "id": "api", "history": 0 })).unwrap();
    assert_eq!(got["depends_on"], json!(["schema"]));
    let events: Vec<&str> = got["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        events,
        [
            "created",
            "dependency_met",
            "claimed",
            "reserved",
            "handed_off",
            "claimed",
            "blocked",
            "unblocked"
        ]
    );
}

#[test]
fn two_agents_replacing_one_version_never_overwrite_each_other() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let builder = server(&db, &collab, "builder");
    let tester = server(&db, &collab, "tester");
    let (decision, other) = db
        .write(|tx| {
            let a = tx.create_node(
                NS,
                grafeno::NewNode::new("Decision").text("Tokens expire after 1 hour"),
            )?;
            let b = tx.create_node(
                NS,
                grafeno::NewNode::new("Decision").text("Tokens never expire"),
            )?;
            Ok((a, b))
        })
        .unwrap();
    let id = decision.to_string();
    // Both read version 1.
    for agent in [&builder, &tester] {
        let read = call(agent, "knowledge_get", json!({ "id": id })).unwrap();
        assert_eq!(
            (read["v"].as_u64(), read["current_v"].as_u64()),
            (Some(1), Some(1))
        );
    }
    let won = call(
        &builder,
        "knowledge_supersede",
        json!({ "id": id, "text": "Tokens expire after 15 minutes", "expected_version": 1,
                "reason": "security review" }),
    )
    .unwrap();
    assert_eq!(
        (won["ok"].as_bool(), won["v"].as_u64()),
        (Some(true), Some(2))
    );
    // The second writer is told what is current instead of overwriting it.
    let lost = call(
        &tester,
        "knowledge_supersede",
        json!({ "id": id, "text": "Tokens expire after 2 hours", "expected_version": 1 }),
    )
    .unwrap();
    assert_eq!(lost["error"], "superseded");
    assert_eq!(lost["current"], won["id"]);
    assert_eq!(lost["text"], "Tokens expire after 15 minutes");
    assert!(lost.to_string().len() < 300, "compact: {lost}");
    // It disagrees: a contradiction, open until someone resolves it.
    let conflict = call(
        &tester,
        "knowledge_contradict",
        json!({ "id": won["id"], "with": other.to_string(), "reason": "the mobile app needs long tokens" }),
    )
    .unwrap();
    let got = call(&builder, "knowledge_get", json!({ "id": id, "line": true })).unwrap();
    assert_eq!(got["current"], won["id"]);
    // Each side is named with its text, so whoever resolves it knows which is first.
    assert_eq!(
        got["conflicts"],
        json!([{
            "conflict": conflict["conflict"],
            "first": { "id": won["id"], "text": "Tokens expire after 15 minutes" },
            "second": { "id": other.to_string(), "text": "Tokens never expire" },
        }])
    );
    let line: Vec<(u64, Option<&str>)> = got["line"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| (step["v"].as_u64().unwrap(), step["by"].as_str()))
        .collect();
    assert_eq!(line, [(1, None), (2, Some("as:builder"))]);
    let resolved = call(
        &builder,
        "knowledge_resolve",
        json!({ "conflict": conflict["conflict"], "outcome": "first", "reason": "agreed with the team" }),
    )
    .unwrap();
    assert_eq!(resolved["archived"], json!([other.to_string()]));
    let after = call(&tester, "knowledge_get", json!({ "id": won["id"] })).unwrap();
    assert!(after.get("conflicts").is_none());
    // Wrong input is an error, not a refusal.
    assert!(
        call(
            &tester,
            "knowledge_resolve",
            json!({ "conflict": "nope", "outcome": "first" })
        )
        .is_err()
    );
}

#[test]
fn a_reconnecting_agent_gets_exactly_what_it_missed_in_order() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::new(CollaborationSettings {
        leases: grafeno_memory::collab::LeasePolicy {
            default_secs: 60,
            min_secs: 1,
            max_secs: 3_600,
        },
        ..CollaborationSettings::default()
    }));
    let builder = server(&db, &collab, "builder");
    let tester = server(&db, &collab, "tester");
    let session = session_of(&builder, "builder");
    for id in ["t1", "t2", "t3"] {
        call(&builder, "task_create", json!({ "id": id, "title": id })).unwrap();
    }
    // The tester catches up and acknowledges.
    let first = call(&tester, "events_sync", json!({ "types": ["task"] })).unwrap();
    let created: Vec<&str> = first["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["key"].as_str().unwrap())
        .collect();
    assert_eq!(created, ["t1", "t2", "t3"]);
    call(
        &tester,
        "events_sync",
        json!({ "cursor": first["cursor"], "limit": 1 }),
    )
    .unwrap();
    // Away: the builder works on two tasks; one lease runs out.
    for id in ["t1", "t2"] {
        let claimed = call(
            &builder,
            "task_claim",
            json!({ "id": id, "session": session, "lease_seconds": 60 }),
        )
        .unwrap();
        call(
            &builder,
            "task_end",
            json!({ "id": id, "lease": claimed["lease"], "fence": claimed["fence"], "how": "complete" }),
        )
        .unwrap();
    }
    call(
        &builder,
        "task_claim",
        json!({ "id": "t3", "session": session, "lease_seconds": 1 }),
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    // Back: no cursor given, the one kept is used; the expired lease is
    // there to read.
    let missed = call(&tester, "events_sync", json!({ "types": ["task"] })).unwrap();
    let got: Vec<(String, String, u64)> = missed["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["type"].as_str().unwrap().to_owned(),
                c["key"].as_str().unwrap().to_owned(),
                c["v"].as_u64().unwrap(),
            )
        })
        .collect();
    let kinds: Vec<(&str, &str)> = got
        .iter()
        .map(|(t, k, _)| (t.as_str(), k.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("task.claimed", "t1"),
            ("task.completed", "t1"),
            ("task.claimed", "t2"),
            ("task.completed", "t2"),
            ("task.claimed", "t3"),
            ("task.expired", "t3"),
        ]
    );
    assert!(
        got.windows(2)
            .all(|w| w[0].0 == w[1].0 || w[0].1 != w[1].1 || w[0].2 < w[1].2)
    );
    assert_eq!(missed["changes"][0]["agent"], "builder");
    // Acknowledged: nothing new is exactly a cursor and no changes.
    let done = call(
        &tester,
        "events_sync",
        json!({ "cursor": missed["cursor"] }),
    )
    .unwrap();
    assert_eq!(done, json!({ "cursor": missed["cursor"], "changes": [] }));
    let again = call(&tester, "events_sync", json!({})).unwrap();
    assert_eq!(again, done, "the cursor was kept");
    // Cursors are per principal and name: the builder's own starts at 0.
    let own = call(&builder, "events_sync", json!({ "types": ["agent"] })).unwrap();
    assert_eq!(own["changes"][0]["type"], "agent.registered");
    // A wrong filter is an error.
    assert!(call(&tester, "events_sync", json!({ "entity": "nope" })).is_err());
}

#[test]
fn another_agent_takes_a_task_up_from_its_checkpoint_over_mcp() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let builder = server(&db, &collab, "builder");
    let tester = server(&db, &collab, "tester");
    answer(&builder, "palace_create", json!({ "name": "Grafeno" })).unwrap();
    let room = answer(
        &builder,
        "palace_create_room",
        json!({ "palace": "Grafeno", "name": "Parser" }),
    );
    let room = room.unwrap()["id"].as_str().unwrap().to_owned();
    call(
        &builder,
        "task_create",
        json!({ "id": "parser", "title": "Rewrite the parser", "room": room }),
    )
    .unwrap();
    let session = session_of(&builder, "builder");
    let claimed = call(
        &builder,
        "task_claim",
        json!({ "id": "parser", "session": session }),
    )
    .unwrap();
    let saved = call(
        &builder,
        "task_checkpoint",
        json!({ "id": "parser", "lease": claimed["lease"], "fence": claimed["fence"],
                "summary": "Tokenizer done", "next": ["finish the grammar"],
                "commit": "abc123", "tests": ["unit: 41 passed"] }),
    )
    .unwrap();
    assert_eq!(saved["ok"], true);
    // The room shows the open task.
    let entered = answer(&tester, "palace_enter", json!({ "room": room })).unwrap();
    assert_eq!(entered["tasks"][0]["id"], "parser");
    assert_eq!(entered["tasks"][0]["owner"], "builder");
    call(
        &builder,
        "task_end",
        json!({ "id": "parser", "lease": claimed["lease"], "fence": claimed["fence"], "reason": "quota" }),
    )
    .unwrap();
    // The tester knows only the task's id.
    let resumed = call(&tester, "task_resume", json!({ "id": "parser" })).unwrap();
    assert_eq!(resumed["status"], "pending");
    assert_eq!(resumed["reason"], "quota");
    assert_eq!(resumed["checkpoint"]["id"], saved["checkpoint"]);
    assert_eq!(resumed["checkpoint"]["next"], json!(["finish the grammar"]));
    assert_eq!(resumed["checkpoint"]["commit"], "abc123");
    let events: Vec<&str> = resumed["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(events, ["created", "claimed", "checkpointed", "released"]);
    // Asked again with the checkpoint it holds: not sent again.
    let again = call(
        &tester,
        "task_resume",
        json!({ "id": "parser", "known_checkpoint": saved["checkpoint"], "history": 0 }),
    )
    .unwrap();
    assert_eq!(
        again["checkpoint"],
        json!({ "id": saved["checkpoint"], "unchanged": true })
    );
    assert!(
        again.to_string().len() * 2 < resumed.to_string().len(),
        "{again}"
    );
    // A stranger cannot write the task's checkpoint.
    let stranger = call(
        &tester,
        "task_checkpoint",
        json!({ "id": "parser", "lease": claimed["lease"], "fence": claimed["fence"], "summary": "x" }),
    )
    .unwrap();
    assert_eq!(stranger["ok"], false);
}

#[test]
fn a_differential_context_sends_only_what_changed() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let agent = server(&db, &collab, "builder");
    for i in 0..8 {
        answer(
            &agent,
            "remember",
            json!({ "text": format!("Release decision {i}: ship the parser behind a flag number {i}") }),
        )
        .unwrap();
    }
    let first = call(
        &agent,
        "context",
        json!({ "query": "release decision parser", "versions": true }),
    )
    .unwrap();
    let held = first["v"].as_object().unwrap().clone();
    assert!(held.len() >= 4, "{first}");
    let again = call(
        &agent,
        "context",
        json!({ "query": "release decision parser", "known": held, "known_cursor": first["cursor"] }),
    )
    .unwrap();
    assert_eq!(again["known"].as_u64(), Some(held.len() as u64));
    assert!(
        again["tokens"].as_u64() < first["tokens"].as_u64(),
        "{again}"
    );
    // Without the cursor, nothing is taken as held.
    let blind = call(
        &agent,
        "context",
        json!({ "query": "release decision parser", "known": held }),
    )
    .unwrap();
    assert_eq!(blind["known"], 0);
}

#[test]
fn events_show_recorded_memories_and_name_agents_one_way() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let ana = server(&db, &collab, "ana");
    let bo = server(&db, &collab, "bo");
    call(&ana, "agent_register", json!({ "agent_id": "ana-bot" })).unwrap();
    call(&bo, "agent_register", json!({ "agent_id": "bo-bot" })).unwrap();
    let first = answer(
        &ana,
        "remember",
        json!({ "name": "sync plan", "text": "Merge per field" }),
    )
    .unwrap();
    let second = answer(
        &ana,
        "remember",
        json!({ "name": "sync risk", "text": "Clocks drift" }),
    )
    .unwrap();
    call(
        &bo,
        "knowledge_contradict",
        json!({ "id": second["id"], "with": first["id"], "reason": "drift breaks it" }),
    )
    .unwrap();
    let seen = call(&bo, "events_sync", json!({ "name": "bo-bot" })).unwrap();
    let changes = seen["changes"].as_array().unwrap();
    let recorded: Vec<&Value> = changes
        .iter()
        .filter(|c| c["type"] == "memory.recorded")
        .collect();
    assert_eq!(recorded.len(), 2, "{seen}");
    assert_eq!(recorded[0]["agent"], "ana-bot");
    assert_eq!(recorded[0]["key"], "sync plan");
    let knowledge = changes
        .iter()
        .find(|c| c["type"].as_str().unwrap().starts_with("knowledge."))
        .expect("a knowledge event");
    assert_eq!(knowledge["agent"], "bo-bot", "{seen}");
    // Not handed back: the same events again, and the answer says so.
    assert!(seen["ack"].as_str().unwrap().contains("pass cursor"));
    let again = call(&bo, "events_sync", json!({ "name": "bo-bot" })).unwrap();
    assert_eq!(again["changes"], seen["changes"]);
    // Handed back: nothing after it.
    let past = call(
        &bo,
        "events_sync",
        json!({ "name": "bo-bot", "cursor": seen["cursor"] }),
    )
    .unwrap();
    assert!(past["changes"].as_array().unwrap().is_empty(), "{past}");
    assert!(past.get("ack").is_none());
}

#[test]
fn remember_can_replace_the_text_of_an_existing_memory() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let ana = server(&db, &collab, "ana");
    let first = answer(
        &ana,
        "remember",
        json!({ "name": "review", "text": "First take" }),
    )
    .unwrap();
    answer(
        &ana,
        "remember",
        json!({ "name": "review", "text": "Second take", "on_existing": "update" }),
    )
    .unwrap();
    let id: grafeno::NodeId = first["id"]
        .as_str()
        .unwrap()
        .parse::<uuid::Uuid>()
        .unwrap()
        .into();
    let text = |db: &Grafeno| db.begin_read().unwrap().text(NS, id).unwrap().unwrap();
    assert_eq!(text(&db), "review: First take\n\nreview: Second take");
    let replaced = answer(
        &ana,
        "remember",
        json!({ "name": "review", "text": "Final take", "on_existing": "replace" }),
    )
    .unwrap();
    assert_eq!(replaced["reused"], true);
    assert_eq!(text(&db), "review: Final take");
}

#[test]
fn events_sync_waits_for_something_new() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let ana = server(&db, &collab, "ana");
    let bo = server(&db, &collab, "bo");
    call(&bo, "agent_register", json!({ "agent_id": "bo-bot" })).unwrap();
    let past = call(&bo, "events_sync", json!({ "name": "bo-bot" })).unwrap();
    let cursor = past["cursor"].clone();
    // Nothing new: it waits the time asked, then answers empty.
    let started = std::time::Instant::now();
    let quiet = call(
        &bo,
        "events_sync",
        json!({ "name": "bo-bot", "cursor": cursor, "wait_seconds": 1 }),
    )
    .unwrap();
    assert!(quiet["changes"].as_array().unwrap().is_empty(), "{quiet}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(900));
    // Something new while it waits: it answers then, not at the end.
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        answer(
            &ana,
            "remember",
            json!({ "name": "plan", "text": "Ship on Friday" }),
        )
        .unwrap();
    });
    let started = std::time::Instant::now();
    let woke = call(
        &bo,
        "events_sync",
        json!({ "name": "bo-bot", "cursor": cursor, "wait_seconds": 30 }),
    )
    .unwrap();
    writer.join().unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "it waited it all"
    );
    let kinds: Vec<&str> = woke["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["type"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"memory.recorded"), "{woke}");
}

#[test]
fn a_claim_with_nothing_ready_says_what_the_tasks_wait_on() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let ana = server(&db, &collab, "ana");
    let bo = server(&db, &collab, "bo");
    let a = call(&ana, "agent_register", json!({ "agent_id": "ana-bot" })).unwrap();
    let b = call(&bo, "agent_register", json!({ "agent_id": "bo-bot" })).unwrap();
    call(
        &ana,
        "task_create",
        json!({ "id": "model", "title": "Model" }),
    )
    .unwrap();
    call(
        &ana,
        "task_create",
        json!({ "id": "cli", "title": "CLI", "depends_on": ["model"] }),
    )
    .unwrap();
    let held = call(
        &ana,
        "task_claim",
        json!({ "id": "model", "session": a["session"], "lease_seconds": 120 }),
    )
    .unwrap();
    assert!(held.get("lease").is_some(), "{held}");
    let none = call(&bo, "task_claim", json!({ "session": b["session"] })).unwrap();
    assert_eq!(none["error"], "none", "{none}");
    let waiting = none["waiting"].as_array().unwrap();
    let model = waiting.iter().find(|t| t["id"] == "model").unwrap();
    assert_eq!(model["owner"], "ana-bot");
    assert!(model["expires_at"].is_string());
    let cli = waiting.iter().find(|t| t["id"] == "cli").unwrap();
    assert_eq!(cli["blocked_by"], json!(["model"]));
    assert!(none["next_expiry"].is_string());
    assert!(none["hint"].as_str().unwrap().contains("wait_seconds"));
}

#[test]
fn an_agent_that_stops_its_heartbeats_shows_as_absent() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let mut settings = CollaborationSettings::default();
    settings.presence.ttl = std::time::Duration::from_millis(200);
    let collab = Arc::new(Collaboration::new(settings));
    let ana = server(&db, &collab, "ana");
    let bo = server(&db, &collab, "bo");
    call(&ana, "agent_register", json!({ "agent_id": "ana-bot" })).unwrap();
    call(&bo, "agent_register", json!({ "agent_id": "bo-bot" })).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let seen = call(
        &bo,
        "events_sync",
        json!({ "name": "bo-bot", "types": ["agent"] }),
    )
    .unwrap();
    let absent: Vec<&Value> = seen["changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "agent.absent")
        .collect();
    assert!(absent.iter().any(|c| c["agent"] == "ana-bot"), "{seen}");
    // Marked once.
    let again = call(
        &bo,
        "events_sync",
        json!({ "name": "bo-bot", "types": ["agent"], "cursor": seen["cursor"] }),
    )
    .unwrap();
    assert!(
        !again["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["type"] == "agent.absent"),
        "{again}"
    );
}

#[test]
fn agents_given_the_same_request_share_one_goal_and_stop_once_it_is_done() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let ana = server(&db, &collab, "ana");
    let bo = server(&db, &collab, "bo");
    let cy = server(&db, &collab, "cy");
    let a = call(&ana, "agent_register", json!({ "agent_id": "ana-bot" })).unwrap();
    call(&bo, "agent_register", json!({ "agent_id": "bo-bot" })).unwrap();
    call(&cy, "agent_register", json!({ "agent_id": "cy-bot" })).unwrap();

    // The first opens it and plans it; the next, worded alike, joins it.
    let opened = call(
        &ana,
        "goal_join",
        json!({ "title": "Build me a notes app" }),
    )
    .unwrap();
    assert_eq!(opened["role"], "planner", "{opened}");
    assert_eq!(opened["opened"], true);
    let goal = opened["id"].as_str().unwrap().to_owned();
    let joined = call(
        &bo,
        "goal_join",
        json!({ "title": "build me a notes app." }),
    )
    .unwrap();
    assert_eq!(joined["role"], "member", "{joined}");
    assert_eq!(joined["id"], goal.as_str());
    assert!(joined["next"].as_str().unwrap().contains("wait"));
    // Worded otherwise, it joins the one open goal too.
    let other = call(
        &cy,
        "goal_join",
        json!({ "title": "Make a note taking application" }),
    )
    .unwrap();
    assert_eq!(other["id"], goal.as_str());
    assert_eq!(other["members"], json!(["ana-bot", "bo-bot", "cy-bot"]));

    // Nothing to close before it is planned and done.
    let early = call(&ana, "goal_end", json!({ "id": goal, "how": "complete" })).unwrap();
    assert_eq!(early["error"], "unplanned");
    call(
        &ana,
        "task_create",
        json!({ "id": "model", "title": "Model", "goal": goal }),
    )
    .unwrap();
    let started = call(&bo, "agent_start", json!({ "agent_id": "bo-bot" })).unwrap();
    assert_eq!(started["goals"][0]["tasks"]["pending"], 1, "{started}");
    let lease = call(
        &ana,
        "task_claim",
        json!({ "id": "model", "session": a["session"], "lease_seconds": 120 }),
    )
    .unwrap();
    let open = call(&ana, "goal_end", json!({ "id": goal, "how": "complete" })).unwrap();
    assert_eq!(open["error"], "open_tasks");
    assert_eq!(open["open"], json!(["model"]));
    let got = call(&bo, "goal_get", json!({ "id": goal })).unwrap();
    assert_eq!(got["open"][0]["owner"], "ana-bot");
    call(
        &ana,
        "task_end",
        json!({ "id": "model", "lease": lease["lease"], "fence": lease["fence"], "how": "complete" }),
    )
    .unwrap();
    let done = call(
        &ana,
        "goal_end",
        json!({ "id": goal, "how": "complete", "summary": "Notes app built and tested" }),
    )
    .unwrap();
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["status"], "completed");

    // Others see it end, and an agent asking later is told to stop.
    let seen = call(
        &bo,
        "events_sync",
        json!({ "name": "bo-bot", "types": ["goal"] }),
    )
    .unwrap();
    let kinds: Vec<&str> = seen["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["type"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"goal.completed"), "{seen}");
    let late = call(&cy, "goal_join", json!({ "title": "Build me a notes app" })).unwrap();
    assert_eq!(late["role"], "done");
    assert_eq!(late["summary"], "Notes app built and tested");
    // A later, different request opens a goal of its own.
    let next = call(
        &cy,
        "goal_join",
        json!({ "title": "Add sync to the notes app" }),
    )
    .unwrap();
    assert_eq!(next["role"], "planner");
    assert_ne!(next["id"], goal.as_str());
    let closed = call(
        &cy,
        "task_create",
        json!({ "id": "late", "title": "Late", "goal": goal }),
    );
    assert!(closed.is_err(), "{closed:?}");
}
