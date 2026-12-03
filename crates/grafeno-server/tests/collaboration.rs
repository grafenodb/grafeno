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
            "agent_heartbeat",
            "agent_list",
            "agent_disconnect",
            "task_create",
            "task_get",
            "task_list",
            "task_claim",
            "task_renew",
            "task_end",
            "task_cancel"
        ]
    );
    let out = collab_only.call("recall", json!({ "query": "x" })).unwrap();
    assert_eq!(out["isError"], true);
    let bytes = serde_json::to_string(&collab_only.tool_list())
        .unwrap()
        .len();
    let all = serde_json::to_string(&default.tool_list()).unwrap().len();
    assert!(bytes * 4 < all, "collaboration {bytes} bytes, memory {all}");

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
    assert_eq!(names(&listed["tools"]).len(), 11);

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
    let agents: Vec<(McpServer, String)> = ["grok", "agy", "codex"]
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
    let codex = server(&db, &collab, "codex");
    let agy = server(&db, &collab, "agy");
    let (c, a) = (session_of(&codex, "codex"), session_of(&agy, "agy"));
    call(
        &codex,
        "task_create",
        json!({ "id": "task-001", "title": "Auth" }),
    )
    .unwrap();
    let claimed = call(
        &codex,
        "task_claim",
        json!({ "id": "task-001", "session": c, "lease_seconds": 900, "expected_version": 1 }),
    )
    .unwrap();
    assert_eq!(claimed["ok"], true);
    let (lease, fence) = (claimed["lease"].clone(), claimed["fence"].clone());
    let refused = call(
        &agy,
        "task_claim",
        json!({ "id": "task-001", "session": a }),
    )
    .unwrap();
    assert_eq!(refused["error"], "unavailable");
    assert_eq!(refused["owner"], "codex");
    // Another agent cannot end codex's lease, even knowing it.
    let stolen = call(
        &agy,
        "task_end",
        json!({ "id": "task-001", "lease": lease, "fence": fence }),
    )
    .unwrap();
    assert_eq!(stolen["error"], "not_holder");
    let started = call(
        &codex,
        "task_renew",
        json!({ "id": "task-001", "lease": lease, "fence": fence, "start": true }),
    )
    .unwrap();
    assert_eq!(started["status"], "in_progress");
    let released = call(
        &codex,
        "task_end",
        json!({ "id": "task-001", "lease": lease, "fence": fence,
                "reason": "quota_exhausted", "checkpoint": "checkpoint-004" }),
    )
    .unwrap();
    assert_eq!(released["status"], "pending");
    let taken = call(
        &agy,
        "task_claim",
        json!({ "id": "task-001", "session": a }),
    )
    .unwrap();
    assert_eq!(taken["ok"], true);
    assert!(taken["fence"].as_u64() > fence.as_u64());
    for how in ["release", "complete", "fail"] {
        let stale = call(
            &codex,
            "task_end",
            json!({ "id": "task-001", "lease": lease, "fence": fence, "how": how }),
        )
        .unwrap();
        assert_eq!(stale["ok"], false, "{how}");
        assert_eq!(stale["error"], "stale", "{how}");
    }
    let got = call(&agy, "task_get", json!({ "id": "task-001", "history": 0 })).unwrap();
    assert_eq!(got["owner"], "agy");
    assert_eq!(got["checkpoint"], "checkpoint-004");
    assert_eq!(got["last"]["agent"], "codex");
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
    let listed = call(&agy, "task_list", json!({ "status": ["reserved"] })).unwrap();
    assert_eq!(listed["tasks"][0]["id"], "task-001");
    // Only the creator (or an administrator) cancels.
    let refused = call(&agy, "task_cancel", json!({ "id": "task-001" })).unwrap_err();
    assert!(refused.contains("creator"), "{refused}");
    let cancelled = call(&codex, "task_cancel", json!({ "id": "task-001" })).unwrap();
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
