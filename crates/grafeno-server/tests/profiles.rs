//! Collaborative memory, Phase 7: tool profiles, lean answers, brief
//! detail, the combined entry tool and batches.

use std::sync::Arc;

use grafeno::Grafeno;
use grafeno_server::collaboration::Collaboration;
use grafeno_server::mcp::{ADMIN, CORE, McpAccess, McpServer, Profiles, WORKER};
use serde_json::{Value, json};

const NS: &str = "team";

fn server(db: &Arc<Grafeno>, collab: &Arc<Collaboration>, profiles: &str) -> McpServer {
    McpServer::shared(db.clone(), NS.into())
        .with_access(McpAccess {
            actor: Some(grafeno::Actor {
                name: "builder".into(),
                own_only: false,
                view: None,
            }),
            ..McpAccess::default()
        })
        .with_profiles(Profiles::parse(&[profiles.into()]).unwrap().0)
        .with_collaboration(collab.clone())
}

fn names(server: &McpServer) -> Vec<String> {
    server
        .tool_list()
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

fn sorted(names: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    out.sort();
    out
}

/// The answer's JSON, from its text alone, as a client that reads only
/// the text sees it; or its error.
fn text_json(server: &McpServer, name: &str, arguments: Value) -> Result<Value, String> {
    let out = server.call(name, arguments).unwrap();
    let text = out["content"][0]["text"].as_str().unwrap().to_owned();
    if out["isError"] == json!(true) {
        return Err(text);
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

fn size(value: &Value) -> usize {
    serde_json::to_string(value).unwrap().len()
}

#[test]
fn profiles_combine_and_the_default_listing_is_unchanged() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let default = McpServer::shared(db.clone(), NS.into()).with_collaboration(collab.clone());
    let memory = names(&default);
    assert_eq!(memory.len(), 39, "the 39 memory tools, as before");
    assert!(
        !memory
            .iter()
            .any(|n| n == "batch" || n.starts_with("agent_"))
    );

    let mut core = names(&server(&db, &collab, "core"));
    core.sort();
    let mut expected = sorted(CORE);
    expected.push("batch".into());
    expected.sort();
    assert_eq!(core, expected);

    let mut worker = names(&server(&db, &collab, "worker"));
    worker.sort();
    let mut expected = sorted(WORKER);
    expected.push("batch".into());
    expected.sort();
    assert_eq!(worker, expected);
    // A worker records a contradiction it runs into; settling it is not a worker's call.
    assert!(worker.contains(&"knowledge_contradict".to_owned()));
    assert!(!worker.contains(&"knowledge_resolve".to_owned()));

    let mut both = names(&server(&db, &collab, "core,worker,admin"));
    both.sort();
    let mut expected = sorted(&[CORE, WORKER, ADMIN].concat());
    expected.push("batch".into());
    expected.sort();
    assert_eq!(both, expected);
    // Every name of a profile is a tool that exists.
    let all = names(&server(&db, &collab, "all"));
    for name in [CORE, WORKER, ADMIN].concat() {
        assert!(all.contains(&name.to_owned()), "{name}");
    }

    // A tool outside the profiles is refused, not run.
    let core = server(&db, &collab, "core");
    let out = core.call("maintain", json!({})).unwrap();
    assert_eq!(out["isError"], true);
    assert!(
        out["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("profiles (core)")
    );
    // `read-only` alone is the memory tools that read; `lean` alone the
    // memory tools.
    let (profiles, read_only) = Profiles::parse(&["read-only".into()]).unwrap();
    assert!(read_only && profiles.memory);
    let (profiles, _) = Profiles::parse(&["lean".into()]).unwrap();
    assert!(profiles.memory && profiles.lean);
    assert_eq!(profiles.names(), "memory,lean");

    // The smaller profiles cost a fraction of the default's exposure.
    let bytes = |s: &McpServer| size(&s.tool_list());
    let full = bytes(&default);
    let core_bytes = bytes(&core);
    let worker_bytes = bytes(&server(&db, &collab, "worker"));
    assert!(core_bytes * 2 < full, "core {core_bytes}, memory {full}");
    assert!(
        worker_bytes * 4 < full,
        "worker {worker_bytes}, memory {full}"
    );
}

#[test]
fn lean_answers_carry_their_json_once_and_text_only_clients_read_it() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let plain = server(&db, &collab, "core,worker");
    let lean = server(&db, &collab, "core,worker,lean");
    plain
        .call("remember", json!({ "text": "The parser keeps spans" }))
        .unwrap();
    for (name, arguments) in [
        ("recall", json!({ "query": "parser spans" })),
        ("agent_start", json!({ "agent_id": "builder" })),
        ("task_list", json!({})),
        ("changes", json!({})),
    ] {
        let full = plain.call(name, arguments.clone()).unwrap();
        let thin = lean.call(name, arguments).unwrap();
        assert_eq!(thin["isError"], false, "{thin}");
        assert!(thin.get("structuredContent").is_none(), "{name}: {thin}");
        let text = thin["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains('\n'), "compact: {text}");
        let parsed: Value = serde_json::from_str(text).unwrap();
        // The same keys as the full answer's structured content.
        let keys = |v: &Value| {
            let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        let structured = &full["structuredContent"];
        if name != "agent_start" {
            assert_eq!(keys(&parsed), keys(structured), "{name}");
        }
        assert!(size(&thin) < size(&full), "{name}: lean is smaller");
    }
}

#[test]
fn brief_detail_sends_ids_and_names() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let agent = server(&db, &collab, "all");
    agent
        .call("palace_create", json!({ "name": "Grafeno" }))
        .unwrap();
    let room = agent
        .call(
            "palace_create_room",
            json!({ "palace": "Grafeno", "name": "Parser" }),
        )
        .unwrap()["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for i in 0..6 {
        let id = agent
            .call(
                "remember",
                json!({ "text": format!("Parser decision {i}: spans are byte offsets into file {i}, kept as u32") }),
            )
            .unwrap()["structuredContent"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        text_json(
            &agent,
            "palace_anchor",
            json!({ "memory": id, "room": room }),
        )
        .unwrap();
    }
    for (name, arguments) in [
        ("recall", json!({ "query": "parser decision spans" })),
        ("palace_enter", json!({ "room": room })),
        ("changes", json!({})),
    ] {
        let full = text_json(&agent, name, arguments.clone()).unwrap();
        let mut brief_args = arguments.clone();
        brief_args["detail"] = json!("brief");
        let brief = text_json(&agent, name, brief_args).unwrap();
        assert!(
            size(&brief) * 3 < size(&full) * 2,
            "{name}: brief {} against full {}",
            size(&brief),
            size(&full)
        );
        let mut full_args = arguments.clone();
        full_args["detail"] = json!("full");
        assert_eq!(
            text_json(&agent, name, full_args)
                .unwrap()
                .as_object()
                .map(|o| o.len()),
            full.as_object().map(|o| o.len())
        );
    }
    let brief = text_json(
        &agent,
        "recall",
        json!({ "query": "parser decision spans", "detail": "brief" }),
    )
    .unwrap();
    let first = &brief["results"][0];
    assert!(
        first["id"].is_string() && first["name"].is_string(),
        "{brief}"
    );
    assert!(first.get("why").is_none());
    let entered = text_json(
        &agent,
        "palace_enter",
        json!({ "room": room, "detail": "brief" }),
    )
    .unwrap();
    assert_eq!(entered["room"]["memories"], 6);
    assert!(entered["memories"][0].is_string(), "{entered}");
    assert!(entered["context"].is_string());
    // Wrong values and tools without detail are refused.
    assert!(text_json(&agent, "recall", json!({ "query": "x", "detail": "tiny" })).is_err());
    assert!(text_json(&agent, "get_node", json!({ "id": room, "detail": "brief" })).is_err());
}

#[test]
fn agent_start_registers_and_says_what_is_held_ready_and_waiting() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let lead = server(&db, &collab, "collaboration");
    for (id, priority) in [("parse", 1), ("lint", 5), ("docs", 0)] {
        text_json(
            &lead,
            "task_create",
            json!({ "id": id, "title": format!("Do {id}"), "priority": priority }),
        )
        .unwrap();
    }
    let builder = server(&db, &collab, "worker");
    let start = text_json(
        &builder,
        "agent_start",
        json!({ "agent_id": "builder", "ready": 2 }),
    )
    .unwrap();
    let session = start["session"].as_str().unwrap().to_owned();
    assert_eq!(start["held"], json!([]));
    let ready: Vec<&str> = start["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ready, ["lint", "parse"], "best first, two asked");
    assert!(start["events"]["waiting"].as_u64().unwrap() >= 4, "{start}");

    let claimed = text_json(
        &builder,
        "task_claim",
        json!({ "id": "lint", "session": session }),
    )
    .unwrap();
    // Reads the events, keeping its cursor.
    let synced = text_json(&builder, "events_sync", json!({})).unwrap();
    text_json(
        &builder,
        "events_sync",
        json!({ "cursor": synced["cursor"] }),
    )
    .unwrap();
    text_json(
        &lead,
        "task_create",
        json!({ "id": "bench", "title": "Bench" }),
    )
    .unwrap();

    // Back with its session: taken up, nothing registered again.
    let again = text_json(
        &builder,
        "agent_start",
        json!({ "agent_id": "builder", "session": session }),
    )
    .unwrap();
    assert_eq!(again["resumed"], true, "{again}");
    let held = &again["held"][0];
    assert_eq!(held["id"], "lint");
    assert_eq!(held["lease"], claimed["lease"]);
    assert_eq!(held["fence"], claimed["fence"]);
    assert_eq!(again["events"]["waiting"], 1, "only task.created of bench");
    // Another agent holds nothing.
    let tester = server(&db, &collab, "worker");
    let other = text_json(
        &tester,
        "agent_start",
        json!({ "agent_id": "tester", "ready": 0 }),
    )
    .unwrap();
    assert_eq!(other["held"], json!([]));
    assert!(other.get("ready").is_none());
}

#[test]
fn a_batch_runs_each_call_as_if_alone() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let agent = server(&db, &collab, "core,lean");
    let out = text_json(
        &agent,
        "batch",
        json!({ "stop_on_error": false, "calls": [
            { "tool": "remember", "arguments": { "text": "Spans are byte offsets" } },
            { "tool": "maintain" },
            { "tool": "remember", "arguments": { "text": "Tokens carry their span" } },
            { "tool": "batch", "arguments": { "calls": [] } },
            { "tool": "recall", "arguments": { "query": "spans offsets tokens", "detail": "brief" } }
        ] }),
    )
    .unwrap();
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 5);
    assert_eq!(results[0]["ok"], true);
    assert!(results[0]["result"]["id"].is_string(), "{out}");
    assert_eq!(results[1]["ok"], false, "outside the profile");
    assert_eq!(results[2]["ok"], true);
    assert_eq!(results[3]["ok"], false, "no batch in a batch");
    assert_eq!(results[4]["ok"], true, "{out}");
    assert!(
        results[4]["result"]["results"][0]["id"].is_string(),
        "{out}"
    );

    let stopped = text_json(
        &agent,
        "batch",
        // By default a batch stops at the first error: what follows may depend on it.
        json!({ "calls": [
            { "tool": "forget", "arguments": { "id": "nonsense" } },
            { "tool": "remember", "arguments": { "text": "never written" } }
        ] }),
    )
    .unwrap();
    assert_eq!(stopped["results"][1]["skipped"], true);
    assert!(
        text_json(&agent, "recall", json!({ "query": "never written" })).unwrap()["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| !r["text"]
                .as_str()
                .unwrap_or_default()
                .contains("never written"))
    );
    assert!(text_json(&agent, "batch", json!({ "calls": [] })).is_err());
    let many: Vec<Value> = (0..51).map(|_| json!({ "tool": "changes" })).collect();
    assert!(text_json(&agent, "batch", json!({ "calls": many })).is_err());

    // A read-only server runs no write in a batch either.
    let reader = McpServer::shared(db.clone(), NS.into())
        .with_profiles(Profiles::parse(&["core".into()]).unwrap().0)
        .read_only();
    let out = text_json(
        &reader,
        "batch",
        json!({ "calls": [{ "tool": "remember", "arguments": { "text": "no" } }] }),
    )
    .unwrap();
    assert_eq!(out["results"][0]["ok"], false);
}

/// Every description a client is sent reads as one sentence: no run of
/// spaces left by a line broken inside a string, which costs tokens on
/// every `tools/list`.
#[test]
fn tool_descriptions_carry_no_runs_of_spaces() {
    fn walk(value: &Value, path: &str, found: &mut Vec<String>) {
        match value {
            Value::String(text) if text.contains("  ") => found.push(format!("{path}: {text}")),
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    walk(item, &format!("{path}[{i}]"), found);
                }
            }
            Value::Object(map) => {
                for (key, item) in map {
                    walk(item, &format!("{path}.{key}"), found);
                }
            }
            _ => {}
        }
    }
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let collab = Arc::new(Collaboration::default());
    let mut found = Vec::new();
    walk(
        &server(&db, &collab, "all").tool_list(),
        "tools",
        &mut found,
    );
    assert!(found.is_empty(), "{found:#?}");
}
