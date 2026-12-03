//! Collaborative memory benchmarks, phase by phase (compare with
//! `collab_baseline.rs` and `docs/ADVANCED_MULTI_AGENT_COLLABORATIVE_MEMORY.md`).
//!
//! `cargo run --release -p grafeno-server --example collab_bench -- [max agents]`
//!
//! Phase 1 (identity and presence), through the MCP tools in process, on a
//! database file with immediate durability:
//! - `tools/list` per profile: bytes and estimated tokens (bytes / 4);
//! - registrations a second (one durable write each);
//! - heartbeats a second and their latency with 1 to `max agents` agents
//!   beating at once, and the commits they caused (must be 0).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use grafeno::Grafeno;
use grafeno_server::collaboration::Collaboration;
use grafeno_server::mcp::{McpAccess, McpServer, Profiles};
use serde_json::json;

const NS: &str = "collab-bench";

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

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

fn exposure() {
    println!("## tools/list per profile");
    println!("| Profile | Tools | Bytes | ~Tokens (bytes/4) |");
    println!("| --- | ---: | ---: | ---: |");
    for profile in ["memory", "collaboration", "all"] {
        let (profiles, _) = Profiles::parse(&[profile.to_owned()]).unwrap();
        let server =
            McpServer::new(Grafeno::in_memory().unwrap(), NS.into()).with_profiles(profiles);
        let list = server.tool_list();
        let bytes = serde_json::to_string(&list).unwrap().len();
        println!(
            "| {profile} | {} | {bytes} | {} |",
            list.as_array().unwrap().len(),
            bytes / 4
        );
    }
}

fn presence(max: usize) {
    let path =
        std::env::temp_dir().join(format!("grafeno-collab-bench-{}.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = Arc::new(Grafeno::open(&path).unwrap());
    let commits = Arc::new(AtomicU64::new(0));
    let counter = commits.clone();
    db.on_commit(move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
    });
    let collab = Arc::new(Collaboration::default());

    // Registrations: one agent per future beating agent.
    let agents = max;
    let start = Instant::now();
    let sessions: Vec<(McpServer, String)> = (0..agents)
        .map(|i| {
            let server = server(&db, &collab, &format!("account-{i}"));
            let out = server
                .call(
                    "agent_register",
                    json!({ "agent_id": format!("agent-{i}"), "capabilities": ["rust"] }),
                )
                .unwrap();
            let session = out["structuredContent"]["session"]
                .as_str()
                .unwrap()
                .to_owned();
            (server, session)
        })
        .collect();
    let seconds = start.elapsed().as_secs_f64();
    println!("\n## Registrations (one durable write each)");
    println!(
        "{agents} agents in {seconds:.2} s: {:.0} a second, one after the other",
        agents as f64 / seconds
    );
    let sessions = Arc::new(sessions);

    println!("\n## Heartbeats (in memory)");
    println!("| Agents | Heartbeats/s | p50 µs | p95 µs | p99 µs | Commits |");
    println!("| ---: | ---: | ---: | ---: | ---: | ---: |");
    for n in [1, 10, 50, 100, 500, 1_000]
        .into_iter()
        .filter(|n| *n <= max)
    {
        let before = commits.load(Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (sessions, stop) = (sessions.clone(), stop.clone());
                std::thread::spawn(move || {
                    let (server, session) = &sessions[i];
                    let mut latencies = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let begun = Instant::now();
                        let out = server
                            .call(
                                "agent_heartbeat",
                                json!({ "session": session, "status": "working" }),
                            )
                            .unwrap();
                        latencies.push(begun.elapsed().as_secs_f64() * 1e6);
                        assert_eq!(out["isError"], false, "{out}");
                    }
                    latencies
                })
            })
            .collect();
        std::thread::sleep(Duration::from_secs(3));
        stop.store(true, Ordering::Relaxed);
        let mut latencies: Vec<f64> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        latencies.sort_by(f64::total_cmp);
        println!(
            "| {n} | {:.0} | {:.1} | {:.1} | {:.1} | {} |",
            latencies.len() as f64 / 3.0,
            percentile(&latencies, 0.50),
            percentile(&latencies, 0.95),
            percentile(&latencies, 0.99),
            commits.load(Ordering::Relaxed) - before
        );
    }
    drop(sessions);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn main() {
    let max: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000);
    exposure();
    presence(max);
}
