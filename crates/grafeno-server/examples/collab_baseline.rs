//! Baseline for collaborative memory (Phase 0 of
//! `docs/ADVANCED_MULTI_AGENT_COLLABORATIVE_MEMORY.md`): what agents pay
//! today, before any collaboration feature exists.
//!
//! `cargo run --release -p grafeno-server --example collab_baseline -- [max agents]`
//!
//! 1. MCP exposure: the bytes of `tools/list` and of each tool's
//!    definition, and an estimate of their tokens (bytes / 4: an estimate,
//!    not a tokenizer count).
//! 2. MCP answers: the bytes of `checkpoint`, `resume`, `changes` (empty and
//!    with 20 entries) and `palace_enter`, text and structured content
//!    apart (today both carry the same JSON).
//! 3. Claiming a task with what exists today, on a database file with
//!    immediate durability, through the group-commit writer, with 1 to
//!    `max agents` agents (threads) competing for 200 tasks:
//!    - `read-then-write`: read the task, and if it is pending write the
//!      owner (what a client does with REST `GET` then `PATCH`);
//!    - `one-transaction`: check and write in one write transaction (what a
//!      GQ `MATCH ... WHERE ... SET` does).
//!
//!    Reported: claims a second, attempt latency (p50, p95, p99), and
//!    duplicate claims (a task two agents both believe they own).
//! 4. Presence written as a graph update per heartbeat: heartbeats a second
//!    the writer sustains, the cost Phase 1 must avoid.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use grafeno::{Grafeno, NewNode, NodeId, Writer, WriterOptions};
use grafeno_server::mcp::McpServer;
use serde_json::{Value, json};

const NS: &str = "collab-baseline";
const TASKS: usize = 200;

fn temp_db(name: &str) -> (Arc<Grafeno>, std::path::PathBuf) {
    let path =
        std::env::temp_dir().join(format!("grafeno-collab-{name}-{}.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    (Arc::new(Grafeno::open(&path).unwrap()), path)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn mcp_sizes() {
    let server = McpServer::new(Grafeno::in_memory().unwrap(), NS.to_owned());
    let list = server.tool_list();
    let all = serde_json::to_string(&list).unwrap();
    let tools = list.as_array().unwrap();
    println!("## MCP exposure");
    println!(
        "tools/list: {} tools, {} bytes, ~{} tokens (bytes/4)",
        tools.len(),
        all.len(),
        all.len() / 4
    );
    let mut sizes: Vec<(usize, String)> = tools
        .iter()
        .map(|tool| {
            (
                serde_json::to_string(tool).unwrap().len(),
                tool["name"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    sizes.sort_by(|a, b| b.cmp(a));
    let names: Vec<String> = sizes
        .iter()
        .take(8)
        .map(|(bytes, name)| format!("{name} {bytes}"))
        .collect();
    println!("largest: {}", names.join(", "));
    let median = sizes[sizes.len() / 2].0;
    println!("median tool definition: {median} bytes");

    println!("\n## MCP answers (bytes: text content / structuredContent)");
    let call = |name: &str, args: Value| -> Value {
        let out = server.call(name, args).unwrap();
        assert_eq!(out["isError"], false, "{name}: {out}");
        out
    };
    let report = |name: &str, out: &Value| {
        let text = out["content"][0]["text"].as_str().unwrap_or("").len();
        let structured = out
            .get("structuredContent")
            .map(|v| serde_json::to_string(v).unwrap().len())
            .unwrap_or(0);
        println!("{name}: {text} / {structured}");
    };
    call("palace_create", json!({ "name": "Project" }));
    call(
        "palace_create_room",
        json!({ "palace": "Project", "name": "Storage", "topic": "storage layer" }),
    );
    for i in 0..30 {
        let made = call(
            "remember",
            json!({ "text": format!("Decision {i}: the storage layer keeps redb and compacts tables weekly"), "labels": ["Decision"] }),
        );
        let id = made["structuredContent"]["id"].as_str().unwrap().to_owned();
        call(
            "palace_anchor",
            json!({ "memory": id, "room": "Storage", "palace": "Project" }),
        );
    }
    let before = call("changes", json!({ "since": 0, "limit": 1 }));
    let last = before["structuredContent"]["last"].as_u64().unwrap();
    let saved = call(
        "checkpoint",
        json!({ "task": "task-001", "summary": "JWT auth implemented", "done": ["User model", "Access tokens"],
                "next": ["Refresh tokens"], "decisions": ["HS256"], "files": ["src/auth.rs"], "agent": "backend-agent" }),
    );
    report("checkpoint", &saved);
    report("resume", &call("resume", json!({ "task": "task-001" })));
    report(
        "changes (nothing new)",
        &call("changes", json!({ "since": last + 1_000_000 })),
    );
    report(
        "changes (20 entries)",
        &call("changes", json!({ "since": 0, "limit": 20 })),
    );
    report(
        "palace_enter (budget 1500)",
        &call(
            "palace_enter",
            json!({ "room": "Storage", "palace": "Project" }),
        ),
    );
}

struct Run {
    claims: usize,
    duplicates: usize,
    seconds: f64,
    latencies: Vec<f64>,
}

fn claim_round(agents: usize, atomic: bool) -> Run {
    let (db, path) = temp_db(if atomic { "tx" } else { "rw" });
    let tasks: Vec<NodeId> = db
        .write(|tx| {
            (0..TASKS)
                .map(|i| {
                    tx.create_node(
                        NS,
                        NewNode::new("Task")
                            .prop("name", format!("task-{i}"))
                            .prop("status", "pending"),
                    )
                })
                .collect()
        })
        .unwrap();
    let tasks = Arc::new(tasks);
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let owners: Arc<Vec<AtomicU32>> = Arc::new((0..TASKS).map(|_| AtomicU32::new(0)).collect());
    let start = Instant::now();
    let handles: Vec<_> = (0..agents)
        .map(|agent| {
            let (db, writer, tasks, owners) =
                (db.clone(), writer.clone(), tasks.clone(), owners.clone());
            std::thread::spawn(move || {
                let mut latencies = Vec::new();
                let me = format!("agent-{agent}");
                for step in 0..TASKS {
                    let index = (agent * 7 + step) % TASKS;
                    let task = tasks[index];
                    let begun = Instant::now();
                    let won = if atomic {
                        let me = me.clone();
                        let seen = db.begin_read().unwrap().node(NS, task).unwrap().unwrap();
                        if seen.props["status"] != "pending" {
                            continue;
                        }
                        writer
                            .write(move |tx| {
                                let node = tx.node(NS, task)?.unwrap();
                                if node.props["status"] != "pending" {
                                    return Ok(false);
                                }
                                let mut props = node.props.clone();
                                props.insert("status".into(), json!("reserved"));
                                props.insert("owner".into(), json!(me.clone()));
                                tx.set_node_props(NS, task, props)?;
                                Ok(true)
                            })
                            .unwrap()
                    } else {
                        let seen = db.begin_read().unwrap().node(NS, task).unwrap().unwrap();
                        if seen.props["status"] != "pending" {
                            continue;
                        }
                        let me = me.clone();
                        writer
                            .write(move |tx| {
                                let mut props = seen.props.clone();
                                props.insert("status".into(), json!("reserved"));
                                props.insert("owner".into(), json!(me.clone()));
                                tx.set_node_props(NS, task, props)?;
                                Ok(true)
                            })
                            .unwrap()
                    };
                    latencies.push(begun.elapsed().as_secs_f64() * 1e3);
                    if won {
                        owners[index].fetch_add(1, Ordering::Relaxed);
                    }
                }
                latencies
            })
        })
        .collect();
    let mut latencies: Vec<f64> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let seconds = start.elapsed().as_secs_f64();
    latencies.sort_by(f64::total_cmp);
    let claims = owners
        .iter()
        .map(|n| n.load(Ordering::Relaxed) as usize)
        .sum();
    let duplicates = owners
        .iter()
        .map(|n| (n.load(Ordering::Relaxed) as usize).saturating_sub(1))
        .sum();
    drop(writer);
    drop(db);
    let _ = std::fs::remove_file(path);
    Run {
        claims,
        duplicates,
        seconds,
        latencies,
    }
}

fn heartbeats_as_writes(agents: usize) -> f64 {
    let (db, path) = temp_db("presence");
    let ids: Vec<NodeId> = db
        .write(|tx| {
            (0..agents)
                .map(|i| tx.create_node(NS, NewNode::new("Agent").prop("name", format!("a{i}"))))
                .collect()
        })
        .unwrap();
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let handles: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let (writer, stop, done) = (writer.clone(), stop.clone(), done.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    writer
                        .write(move |tx| {
                            let mut props = tx.node(NS, id)?.unwrap().props;
                            props.insert("seen_at".into(), json!(grafeno::Timestamp::now().iso()));
                            tx.set_node_props(NS, id, props)
                        })
                        .unwrap();
                    done.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(3));
    stop.store(true, Ordering::Relaxed);
    handles.into_iter().for_each(|h| h.join().unwrap());
    let rate = done.load(Ordering::Relaxed) as f64 / 3.0;
    drop(writer);
    drop(db);
    let _ = std::fs::remove_file(path);
    rate
}

fn main() {
    let max: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000);
    mcp_sizes();

    println!("\n## Claiming {TASKS} tasks with today's primitives (file, immediate durability)");
    println!("| Agents | Way | Claims/s | p50 ms | p95 ms | p99 ms | Claims | Duplicates |");
    println!("| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    for agents in [1, 10, 50, 100, 500, 1_000]
        .into_iter()
        .filter(|n| *n <= max)
    {
        for atomic in [false, true] {
            let run = claim_round(agents, atomic);
            println!(
                "| {agents} | {} | {:.0} | {:.2} | {:.2} | {:.2} | {} | {} |",
                if atomic {
                    "one-transaction"
                } else {
                    "read-then-write"
                },
                run.claims as f64 / run.seconds,
                percentile(&run.latencies, 0.50),
                percentile(&run.latencies, 0.95),
                percentile(&run.latencies, 0.99),
                run.claims,
                run.duplicates
            );
        }
    }

    println!("\n## Presence as one graph write per heartbeat (file, immediate durability)");
    println!("| Agents | Heartbeats/s the writer sustains |");
    println!("| ---: | ---: |");
    for agents in [10, 100, 1_000].into_iter().filter(|n| *n <= max) {
        println!("| {agents} | {:.0} |", heartbeats_as_writes(agents));
    }
}
