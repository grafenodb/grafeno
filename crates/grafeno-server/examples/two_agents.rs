//! Two agents on one memory, as in docs/collaboration.md: both claim one
//! task at once and only one gets it; the holder checkpoints and hands it
//! off; the other takes it up from the checkpoint and completes it; a
//! third reader catches up on what happened from its cursor.
//!
//! In process, on an in-memory database, the way two `grafeno mcp`
//! processes would call the tools through one server. Checks what it
//! prints, so a run that ends is a run that held.
//!
//! ```bash
//! cargo run -p grafeno-server --example two_agents
//! ```

use std::sync::Arc;

use grafeno::Grafeno;
use grafeno_server::collaboration::Collaboration;
use grafeno_server::mcp::{McpAccess, McpServer, Profiles};
use serde_json::{Value, json};

const NS: &str = "team";

/// An agent's MCP server: its own name, the `worker` and `core` tools.
fn agent(db: &Arc<Grafeno>, collab: &Arc<Collaboration>, name: &str, profiles: &str) -> McpServer {
    McpServer::shared(db.clone(), NS.into())
        .with_access(McpAccess {
            actor: Some(grafeno::Actor {
                name: name.into(),
                own_only: false,
                view: None,
            }),
            ..McpAccess::default()
        })
        .with_profiles(Profiles::parse(&[profiles.into()]).unwrap().0)
        .with_collaboration(collab.clone())
}

/// A tool's answer as data (lean or not), or its error.
fn call(server: &McpServer, tool: &str, arguments: Value) -> Value {
    let out = server.call(tool, arguments).unwrap();
    let text = out["content"][0]["text"].as_str().unwrap_or_default();
    assert_ne!(out["isError"], json!(true), "{tool}: {text}");
    out.get("structuredContent")
        .cloned()
        .unwrap_or_else(|| serde_json::from_str(text).unwrap())
}

fn main() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let planner = agent(&db, &collab, "planner", "collaboration");
    let backend = agent(&db, &collab, "backend", "worker,core,lean");
    let frontend = agent(&db, &collab, "frontend", "worker,core,lean");

    call(
        &planner,
        "task_create",
        json!({ "id": "task-001", "title": "Add the orders endpoint",
                "resources": ["src/api/orders.rs"] }),
    );

    // Both start and claim the same task at once: one holds it.
    let b = call(&backend, "agent_start", json!({ "agent_id": "backend" }));
    let f = call(&frontend, "agent_start", json!({ "agent_id": "frontend" }));
    println!("ready for backend: {}", b["ready"]);
    let (b_claim, f_claim) = std::thread::scope(|scope| {
        let one = scope.spawn(|| {
            call(
                &backend,
                "task_claim",
                json!({ "id": "task-001", "session": b["session"] }),
            )
        });
        let two = scope.spawn(|| {
            call(
                &frontend,
                "task_claim",
                json!({ "id": "task-001", "session": f["session"] }),
            )
        });
        (one.join().unwrap(), two.join().unwrap())
    });
    println!("backend's claim: {b_claim}\nfrontend's claim: {f_claim}");
    let (holder, holder_name, other, other_session, lease) = if b_claim.get("lease").is_some() {
        (
            &backend,
            "backend",
            &frontend,
            f["session"].clone(),
            b_claim,
        )
    } else {
        (
            &frontend,
            "frontend",
            &backend,
            b["session"].clone(),
            f_claim,
        )
    };
    let other_name = if holder_name == "backend" {
        "frontend"
    } else {
        "backend"
    };
    let held = json!({ "id": "task-001", "lease": lease["lease"], "fence": lease["fence"] });

    // The holder saves where it stands and hands the task off.
    let mut checkpoint = held.clone();
    checkpoint["summary"] = json!("Route and handler written; tests left");
    checkpoint["next"] = json!(["write the endpoint's tests"]);
    call(holder, "task_checkpoint", checkpoint);
    let mut end = held.clone();
    end["how"] = json!("handoff");
    end["to"] = json!(other_name);
    call(holder, "task_end", end);

    // The other takes it up from the checkpoint alone, and completes it.
    let claim = call(
        other,
        "task_claim",
        json!({ "id": "task-001", "session": other_session }),
    );
    let resumed = call(other, "task_resume", json!({ "id": "task-001" }));
    println!(
        "{other_name} resumes from: {}",
        resumed["checkpoint"]["summary"]
    );
    assert_eq!(
        resumed["checkpoint"]["summary"],
        "Route and handler written; tests left"
    );
    assert!(
        claim["fence"].as_u64() > lease["fence"].as_u64(),
        "fences only grow"
    );
    call(
        other,
        "task_end",
        json!({ "id": "task-001", "lease": claim["lease"], "fence": claim["fence"], "how": "complete" }),
    );

    // The old lease is refused: the first holder can no longer write.
    let mut late = held;
    late["how"] = json!("release");
    let refused = call(holder, "task_end", late);
    println!("{holder_name}'s old lease: {refused}");
    assert_eq!(refused["ok"], false);

    // A reader catches up from its cursor on the task's events.
    let events = call(
        &planner,
        "events_sync",
        json!({ "name": "planner", "task": "task-001" }),
    );
    let types: Vec<&str> = events["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["type"].as_str().unwrap())
        .collect();
    println!("events: {types:?}");
    assert_eq!(
        types,
        [
            "task.created",
            "task.claimed",
            "task.checkpointed",
            "task.handed_off",
            "task.claimed",
            "task.completed"
        ]
    );
    println!("ok");
}
