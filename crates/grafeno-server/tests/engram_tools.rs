//! The engram tools over MCP: `used_together`, `engram_create`, `engrams`,
//! `engram_dissolve`, `engrams` on `recall`, and `maintain`'s section.

use std::sync::Arc;

use grafeno::{Grafeno, NewNode, NodeId};
use grafeno_memory::engram::LearnOptions;
use grafeno_server::engrams::Settings;
use grafeno_server::mcp::{McpAccess, McpServer};
use serde_json::{Value, json};

fn setup(settings: Settings) -> (McpServer, Vec<NodeId>) {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let ids = db
        .write(|tx| {
            Ok(vec![
                tx.create_node("agent", NewNode::new("Experience").text("Orion outage"))?,
                tx.create_node(
                    "agent",
                    NewNode::new("Document").text("Runbook basalt: drain the queue"),
                )?,
                tx.create_node("agent", NewNode::new("Person").text("Ask heron"))?,
            ])
        })
        .unwrap();
    let server = McpServer::shared(db, "agent".into()).with_engrams(settings);
    (server, ids)
}

fn call(server: &McpServer, tool: &str, arguments: Value) -> Value {
    server.call(tool, arguments).expect("a result")
}

fn ok(result: &Value) -> &Value {
    assert_eq!(result["isError"], false, "{result}");
    &result["structuredContent"]
}

#[test]
fn memories_used_together_become_an_engram_recall_follows() {
    let settings = Settings {
        learn: true,
        learning: LearnOptions {
            form_after: 2,
            ..LearnOptions::default()
        },
        min_strength: 0.3,
    };
    let (server, ids) = setup(settings);
    let used = json!({ "ids": [ids[0], ids[1], ids[2]] });
    let first = call(&server, "used_together", used.clone());
    assert_eq!(ok(&first)["learning"], true);
    assert!(ok(&first)["formed"].as_array().unwrap().is_empty());
    let second = call(&server, "used_together", used);
    assert_eq!(
        ok(&second)["formed"].as_array().unwrap().len(),
        1,
        "{second}"
    );

    let found = call(&server, "engrams", json!({ "id": ids[0] }));
    let engrams = ok(&found)["engrams"].as_array().unwrap();
    assert_eq!(engrams.len(), 1);
    assert_eq!(engrams[0]["members"].as_array().unwrap().len(), 3);
    assert_eq!(engrams[0]["origin"], "coactivation");

    let recalled = call(
        &server,
        "recall",
        json!({ "query": "orion", "engrams": true }),
    );
    let results = ok(&recalled)["results"].as_array().unwrap();
    assert_eq!(results.len(), 3, "{recalled}");
    assert_eq!(results[0]["id"], ids[0].to_string());
    let why = results[1]["why"].to_string();
    assert!(why.contains("used together"), "{why}");
    let plain = call(&server, "recall", json!({ "query": "orion" }));
    assert_eq!(ok(&plain)["results"].as_array().unwrap().len(), 1);
}

#[test]
fn engrams_are_stated_completed_reported_and_dissolved() {
    let (server, ids) = setup(Settings::default());
    // Without learning, used_together only records accesses.
    let used = call(&server, "used_together", json!({ "ids": [ids[0], ids[1]] }));
    assert_eq!(ok(&used)["learning"], false);
    let one = call(&server, "used_together", json!({ "ids": [ids[0]] }));
    assert_eq!(one["isError"], true);

    let stated = call(
        &server,
        "engram_create",
        json!({ "members": [ids[0], ids[1]], "reason": "fixed together" }),
    );
    assert_eq!(ok(&stated)["created"], true);
    let engram = ok(&stated)["engram"]["id"].as_str().unwrap().to_owned();
    assert_eq!(ok(&stated)["engram"]["reason"], "fixed together");
    let near = call(
        &server,
        "engram_create",
        json!({ "members": [ids[0], ids[1], ids[2]] }),
    );
    assert_eq!(ok(&near)["created"], true);

    let completed = call(&server, "engrams", json!({ "nodes": [ids[0]] }));
    let completed = ok(&completed)["completed"].as_array().unwrap();
    assert_eq!(completed[0]["id"], ids[1].to_string());
    assert_eq!(completed.len(), 2);
    let both = call(
        &server,
        "engrams",
        json!({ "id": ids[0], "nodes": [ids[1]] }),
    );
    assert_eq!(both["isError"], true);

    let report = call(&server, "maintain", json!({}));
    let overlapping = ok(&report)["engrams"]["overlapping"].as_array().unwrap();
    assert_eq!(overlapping.len(), 1, "{report}");

    let dissolved = call(&server, "engram_dissolve", json!({ "ids": [engram] }));
    assert_eq!(ok(&dissolved)["dissolved"], 1);
    let report = call(&server, "maintain", json!({}));
    assert!(
        ok(&report)["engrams"]["overlapping"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_read_only_agent_cannot_write_engrams() {
    let (server, ids) = setup(Settings::default());
    let server = server.with_access(McpAccess {
        read_only: true,
        ..McpAccess::default()
    });
    for (tool, arguments) in [
        ("used_together", json!({ "ids": [ids[0], ids[1]] })),
        ("engram_create", json!({ "members": [ids[0], ids[1]] })),
        ("engram_dissolve", json!({ "ids": [ids[0]] })),
    ] {
        let refused = call(&server, tool, arguments);
        assert_eq!(refused["isError"], true, "{tool}: {refused}");
    }
    let read = call(&server, "engrams", json!({ "id": ids[0] }));
    assert_eq!(read["isError"], false);
}

#[test]
fn forgetting_a_member_is_never_blocked_by_its_engrams() {
    let (server, ids) = setup(Settings::default());
    let stated = call(
        &server,
        "engram_create",
        json!({ "members": [ids[0], ids[1], ids[2]] }),
    );
    let engram = ok(&stated)["engram"]["id"].as_str().unwrap().to_owned();
    let pair = call(
        &server,
        "engram_create",
        json!({ "members": [ids[1], ids[2]] }),
    );
    assert_eq!(ok(&pair)["created"], true);
    let forgot = call(&server, "forget", json!({ "id": ids[2], "mode": "delete" }));
    assert_eq!(forgot["isError"], false, "{forgot}");
    // The engram of three keeps two members; the pair is gone.
    let found = call(&server, "engrams", json!({ "id": ids[1] }));
    let engrams = ok(&found)["engrams"].as_array().unwrap();
    assert_eq!(engrams.len(), 1, "{found}");
    assert_eq!(engrams[0]["id"], engram);
    assert_eq!(engrams[0]["members"].as_array().unwrap().len(), 2);
}

#[test]
fn a_member_an_engram_brought_back_counts_once_it_is_marked_useful() {
    let settings = Settings {
        learn: true,
        ..Settings::default()
    };
    let (server, ids) = setup(settings);
    let stated = call(
        &server,
        "engram_create",
        json!({ "members": [ids[0], ids[1]] }),
    );
    let engram = ok(&stated)["engram"]["id"].as_str().unwrap().to_owned();
    let recalled = call(
        &server,
        "recall",
        json!({ "query": "orion", "engrams": true }),
    );
    let results = ok(&recalled)["results"].as_array().unwrap();
    assert_eq!(results[1]["id"], ids[1].to_string(), "{recalled}");

    // The runbook came back only through the engram: using it with the
    // incident does not strengthen the engram.
    let used = call(&server, "used_together", json!({ "ids": [ids[0], ids[1]] }));
    assert!(
        ok(&used)["activated"].as_array().unwrap().is_empty(),
        "{used}"
    );
    assert_eq!(ok(&used)["held_back"], json!([ids[1].to_string()]));

    // Said to be useful, it does.
    let useful = call(
        &server,
        "feedback",
        json!({ "id": ids[1], "verdict": "useful" }),
    );
    assert_eq!(useful["isError"], false, "{useful}");
    let used = call(&server, "used_together", json!({ "ids": [ids[0], ids[1]] }));
    assert_eq!(ok(&used)["activated"], json!([engram]), "{used}");
}

#[test]
fn feedback_and_supersedes_reconsolidate_engrams_as_they_go() {
    let (server, ids) = setup(Settings::default());
    let newer = call(
        &server,
        "remember",
        json!({ "text": "Runbook basalt v2: drain, then restart twice" }),
    );
    let newer = ok(&newer)["id"].as_str().unwrap().to_owned();
    call(
        &server,
        "engram_create",
        json!({ "members": [ids[0], ids[1], ids[2]] }),
    );
    // The newer runbook replaces the old one in the engram.
    let related = call(
        &server,
        "relate",
        json!({ "from": newer, "label": "supersedes", "to": ids[1] }),
    );
    assert_eq!(related["isError"], false, "{related}");
    let found = call(&server, "engrams", json!({ "id": newer }));
    let members: Vec<String> = ok(&found)["engrams"][0]["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(members.contains(&newer) && !members.contains(&ids[1].to_string()));
    // A wrong member leaves.
    let wrong = call(
        &server,
        "feedback",
        json!({ "id": ids[2], "verdict": "wrong" }),
    );
    assert_eq!(wrong["isError"], false, "{wrong}");
    let found = call(&server, "engrams", json!({ "id": ids[0] }));
    assert_eq!(
        ok(&found)["engrams"][0]["members"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let report = call(&server, "maintain", json!({}));
    assert!(
        ok(&report)["engrams"]["stale"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let swept = call(&server, "engram_reconsolidate", json!({}));
    assert_eq!(ok(&swept)["reconsolidated"], json!([]));
}

#[test]
fn a_validated_checkpoint_turns_what_its_task_used_into_an_experience() {
    let (server, ids) = setup(Settings::default());
    let task = "Fix the orion outage";
    call(
        &server,
        "used_together",
        json!({ "ids": [ids[0], ids[1]], "task": task }),
    );
    call(
        &server,
        "used_together",
        json!({ "ids": [ids[1], ids[2]], "task": task }),
    );
    let saved = call(
        &server,
        "checkpoint",
        json!({ "task": task, "summary": "Fixed; tests pass.", "validated": true }),
    );
    let experience = &ok(&saved)["experience"];
    assert_eq!(experience["created"], true, "{saved}");
    assert_eq!(experience["members"].as_array().unwrap().len(), 3);
    let found = call(&server, "engrams", json!({ "id": ids[2] }));
    let engram = &ok(&found)["engrams"][0];
    assert_eq!(engram["origin"], "experience");
    assert_eq!(engram["reason"], task);
    // A checkpoint not validated forms nothing.
    let plain = call(
        &server,
        "checkpoint",
        json!({ "task": "other", "summary": "Halfway." }),
    );
    assert!(ok(&plain).get("experience").is_none());
}

#[test]
fn palace_associate_leads_from_a_room_to_the_rooms_used_with_it() {
    let (server, ids) = setup(Settings::default());
    call(&server, "palace_create", json!({ "name": "Work" }));
    for room in ["Operations", "Team"] {
        let made = call(
            &server,
            "palace_create_room",
            json!({ "palace": "Work", "name": room }),
        );
        assert_eq!(made["isError"], false, "{made}");
    }
    for (memory, room) in [(ids[0], "Operations"), (ids[2], "Team")] {
        let anchored = call(
            &server,
            "palace_anchor",
            json!({ "memory": memory, "palace": "Work", "room": room }),
        );
        assert_eq!(anchored["isError"], false, "{anchored}");
    }
    let stated = call(
        &server,
        "engram_create",
        json!({ "members": [ids[0], ids[2]] }),
    );
    assert_eq!(stated["isError"], false);
    let found = call(
        &server,
        "palace_associate",
        json!({ "room": "Operations", "palace": "Work" }),
    );
    let rooms = ok(&found)["rooms"].as_array().unwrap();
    assert_eq!(rooms.len(), 1, "{found}");
    assert_eq!(rooms[0]["name"], "Team");
    assert_eq!(rooms[0]["bridges"][0]["there"], ids[2].to_string());
    let walked = call(
        &server,
        "palace_walk",
        json!({ "from": ids[0], "hops": 1, "engrams": true }),
    );
    let memories = ok(&walked)["memories"].as_array().unwrap();
    assert!(
        memories
            .iter()
            .any(|m| m["id"] == ids[2].to_string() && m["via"][0]["label"] == "engram"),
        "{walked}"
    );
}

#[test]
fn engrams_by_an_engram_id_give_that_engram() {
    let (server, ids) = setup(Settings::default());
    let created = call(
        &server,
        "engram_create",
        json!({ "members": [ids[0], ids[1]], "reason": "together" }),
    );
    let engram = ok(&created)["engram"]["id"].as_str().unwrap().to_owned();
    let found = call(&server, "engrams", json!({ "id": engram }));
    let list = ok(&found)["engrams"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{found}");
    assert_eq!(list[0]["id"], engram);
}
