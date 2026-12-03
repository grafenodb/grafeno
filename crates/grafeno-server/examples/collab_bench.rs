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
//!
//! Phase 2 (task leasing), through `collab::tasks` and the group-commit
//! writer, database file with immediate durability, 200 tasks, the same
//! walk as the baseline's `one-transaction` (each agent tries the tasks it
//! reads as pending, from its own offset):
//! - claims a second, latency per attempt (p50, p95, p99), owners
//!   recorded and duplicate owners (must be 0);
//! - renewals a second by the holders, and releases.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use grafeno::{Grafeno, Timestamp, Writer, WriterOptions};
use grafeno_memory::collab::{self, tasks};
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

const TASKS: usize = 200;

fn leasing(agents: usize) {
    let path = std::env::temp_dir().join(format!(
        "grafeno-collab-leases-{agents}-{}.redb",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let db = Arc::new(Grafeno::open(&path).unwrap());
    let sessions: Vec<(String, String)> = (0..agents)
        .map(|i| {
            let account = format!("account-{i}");
            let registered = db
                .write(|tx| {
                    collab::register(
                        tx,
                        NS,
                        &account,
                        None,
                        &collab::AgentSpec {
                            agent_id: format!("agent-{i}"),
                            ..collab::AgentSpec::default()
                        },
                        16,
                    )
                })
                .unwrap();
            (account, registered.session.id)
        })
        .collect();
    db.write(|tx| {
        for i in 0..TASKS {
            tasks::create(
                tx,
                NS,
                "lead",
                &tasks::NewTask {
                    key: format!("task-{i:04}"),
                    title: format!("Task {i}"),
                    ..tasks::NewTask::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let policy = tasks::LeasePolicy::default();
    let owners: Arc<Vec<AtomicU64>> = Arc::new((0..TASKS).map(|_| AtomicU64::new(0)).collect());
    let start = Instant::now();
    let handles: Vec<_> = sessions
        .iter()
        .cloned()
        .enumerate()
        .map(|(agent, (account, session))| {
            let (db, writer, owners) = (db.clone(), writer.clone(), owners.clone());
            std::thread::spawn(move || {
                let mut latencies = Vec::new();
                let mut held = Vec::new();
                for step in 0..TASKS {
                    let index = (agent * 7 + step) % TASKS;
                    let key = format!("task-{index:04}");
                    let read = db.begin_read().unwrap();
                    let seen = tasks::get(&read, NS, &key).unwrap().unwrap();
                    drop(read);
                    if seen.status_at(Timestamp::now()) != tasks::Status::Pending {
                        continue;
                    }
                    let begun = Instant::now();
                    let (account2, session2, key2) =
                        (account.clone(), session.clone(), key.clone());
                    let outcome = writer
                        .write(move |tx| {
                            tasks::claim(
                                tx,
                                NS,
                                &account2,
                                &key2,
                                &tasks::ClaimRequest {
                                    session: &session2,
                                    lease_secs: Some(600),
                                    expected_version: None,
                                },
                                &policy,
                                Timestamp::now(),
                            )
                        })
                        .unwrap();
                    latencies.push(begun.elapsed().as_secs_f64() * 1e3);
                    if let Ok(done) = outcome
                        && !done.again
                    {
                        owners[index].fetch_add(1, Ordering::Relaxed);
                        let lease = done.task.lease.unwrap();
                        held.push((key, lease.id, lease.fence));
                    }
                }
                (latencies, held, account)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let seconds = start.elapsed().as_secs_f64();
    let mut latencies: Vec<f64> = results.iter().flat_map(|(l, _, _)| l.clone()).collect();
    latencies.sort_by(f64::total_cmp);
    let claims: u64 = owners.iter().map(|n| n.load(Ordering::Relaxed)).sum();
    let duplicates: u64 = owners
        .iter()
        .map(|n| n.load(Ordering::Relaxed).saturating_sub(1))
        .sum();
    println!(
        "| {agents} | {:.0} | {:.2} | {:.2} | {:.2} | {claims} | {duplicates} |",
        claims as f64 / seconds,
        percentile(&latencies, 0.50),
        percentile(&latencies, 0.95),
        percentile(&latencies, 0.99),
    );

    // Renewals by every holder for 2 s, then releases.
    let holders: Vec<(String, Vec<(String, String, u64)>)> = results
        .into_iter()
        .filter(|(_, held, _)| !held.is_empty())
        .map(|(_, held, account)| (account, held))
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let renewed = Arc::new(AtomicU64::new(0));
    let handles: Vec<_> = holders
        .iter()
        .cloned()
        .map(|(account, held)| {
            let (writer, stop, renewed) = (writer.clone(), stop.clone(), renewed.clone());
            std::thread::spawn(move || {
                let mut latencies = Vec::new();
                'outer: loop {
                    for (key, lease, fence) in &held {
                        if stop.load(Ordering::Relaxed) {
                            break 'outer;
                        }
                        let (account, key, lease, fence) =
                            (account.clone(), key.clone(), lease.clone(), *fence);
                        let begun = Instant::now();
                        writer
                            .write(move |tx| {
                                tasks::renew(
                                    tx,
                                    NS,
                                    &key,
                                    &tasks::Holder {
                                        account: &account,
                                        lease: &lease,
                                        fence,
                                    },
                                    Some(600),
                                    false,
                                    &policy,
                                    Timestamp::now(),
                                )
                            })
                            .unwrap()
                            .unwrap();
                        latencies.push(begun.elapsed().as_secs_f64() * 1e3);
                        renewed.fetch_add(1, Ordering::Relaxed);
                    }
                }
                latencies
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(2));
    stop.store(true, Ordering::Relaxed);
    let mut renewals: Vec<f64> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    renewals.sort_by(f64::total_cmp);
    let begun = Instant::now();
    let handles: Vec<_> = holders
        .into_iter()
        .map(|(account, held)| {
            let writer = writer.clone();
            std::thread::spawn(move || {
                for (key, lease, fence) in held {
                    let account = account.clone();
                    writer
                        .write(move |tx| {
                            tasks::end(
                                tx,
                                NS,
                                &key,
                                &tasks::Holder {
                                    account: &account,
                                    lease: &lease,
                                    fence,
                                },
                                tasks::End::Release,
                                Some("done"),
                                None,
                                Timestamp::now(),
                            )
                        })
                        .unwrap()
                        .unwrap();
                }
            })
        })
        .collect();
    handles.into_iter().for_each(|h| h.join().unwrap());
    let release_secs = begun.elapsed().as_secs_f64();
    println!(
        "|   | renewals {:.0}/s (p50 {:.2} ms, p99 {:.2} ms); releases {:.0}/s |  |  |  |  |  |",
        renewed.load(Ordering::Relaxed) as f64 / 2.0,
        percentile(&renewals, 0.50),
        percentile(&renewals, 0.99),
        claims as f64 / release_secs
    );
    drop(writer);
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
    println!("\n## Task leases ({TASKS} tasks, file, immediate durability)");
    println!("| Agents | Claims/s | p50 ms | p95 ms | p99 ms | Owners | Duplicates |");
    println!("| ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for agents in [1, 10, 50, 100, 500, 1_000]
        .into_iter()
        .filter(|n| *n <= max)
    {
        leasing(agents);
    }
}
