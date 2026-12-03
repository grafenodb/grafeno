//! Collaborative memory benchmarks, phase by phase (compare with
//! `collab_baseline.rs` and `docs/ADVANCED_MULTI_AGENT_COLLABORATIVE_MEMORY.md`).
//!
//! `cargo run --release -p grafeno-server --example collab_bench -- [max agents] [3]`
//! (a second argument `3` to `6` runs only that phase's measurements)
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
//!
//! Phase 3 (task graph and resources), same setup:
//! - `claim_next` against the number of tasks (90 % waiting on one of 100
//!   gates, a third of the rest needing a capability the agent lacks):
//!   latency and tasks examined, beside listing the pending tasks and
//!   filtering them (what an agent does without the index);
//! - completing a gate (its dependents become ready in the same write);
//! - a dependency added at the end of a chain (the cycle check walks it);
//! - concurrent `claim_next` with exclusive resources: claims a second,
//!   duplicate owners and resources held twice (both must be 0).
//!
//! Phase 4 (knowledge versions), same setup:
//! - `supersede` against the length of the line (the version is read from
//!   the graph in the writing transaction);
//! - rounds where every agent replaces the same version at once: new
//!   versions written per round (must be 1) and branches (must be 0).
//!
//! Phase 5 (events), same setup:
//! - `events::sync` against the length of the change log: the last 100
//!   events, and one task's events filtered out of the last 10 000;
//! - the expiry sweep's check of a namespace (`next_expiry`);
//! - agents completing tasks while a reader pages through the events,
//!   going away and coming back with the cursor kept on the server: what
//!   it received against the log (missing, duplicated, out of order: all
//!   must be 0).
//!
//! Phase 6 (collective working memory), same setup:
//! - finding a task's latest checkpoint against the number of checkpoints,
//!   through the index and by reading them all (as before), and saving one;
//! - tokens (bytes / 4) of `palace_enter`, `context` and `task_resume`
//!   answers, first and again with what the agent holds (`known`).

#![allow(clippy::type_complexity)]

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
    for profile in [
        "memory",
        "core",
        "admin",
        "collaboration",
        "worker",
        "core,worker",
        "all",
    ] {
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

fn make_agent(db: &Grafeno, i: usize, capabilities: &[&str]) -> (String, String) {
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
                    capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
                    ..collab::AgentSpec::default()
                },
                16,
            )
        })
        .unwrap();
    (account, registered.session.id)
}

fn temp_db(name: &str) -> (Arc<Grafeno>, std::path::PathBuf) {
    let path =
        std::env::temp_dir().join(format!("grafeno-collab-{name}-{}.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    (Arc::new(Grafeno::open(&path).unwrap()), path)
}

fn graph(total: usize) {
    let (db, path) = temp_db(&format!("graph-{total}"));
    let gates = 100;
    db.write(|tx| {
        for g in 0..gates {
            tasks::create(
                tx,
                NS,
                "lead",
                &tasks::NewTask {
                    key: format!("gate-{g:03}"),
                    title: format!("Gate {g}"),
                    priority: -1,
                    ..tasks::NewTask::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    let mut created = gates;
    while created < total {
        db.write(|tx| {
            for i in created..(created + 1_000).min(total) {
                let waits = i % 10 != 0;
                tasks::create(
                    tx,
                    NS,
                    "lead",
                    &tasks::NewTask {
                        key: format!("task-{i:06}"),
                        title: format!("Task {i}"),
                        priority: (i % 5) as i64,
                        requires: if !waits && i % 3 == 0 {
                            vec!["gpu".into()]
                        } else {
                            vec![]
                        },
                        depends_on: if waits {
                            vec![tasks::Dependency {
                                task: format!("gate-{:03}", i % gates),
                                optional: false,
                            }]
                        } else {
                            vec![]
                        },
                        ..tasks::NewTask::default()
                    },
                )?;
            }
            Ok(())
        })
        .unwrap();
        created = (created + 1_000).min(total);
    }
    let (account, session) = make_agent(&db, 0, &[]);
    let policy = tasks::LeasePolicy::default();
    let request = tasks::ClaimRequest {
        session: &session,
        lease_secs: Some(600),
        expected_version: None,
    };
    let mut latencies = Vec::new();
    let mut examined = 0;
    let rounds = 100;
    for _ in 0..rounds {
        let begun = Instant::now();
        let next = db
            .write(|tx| {
                tasks::claim_next(tx, NS, &account, &request, 64, &policy, Timestamp::now())
            })
            .unwrap();
        latencies.push(begun.elapsed().as_secs_f64() * 1e3);
        examined += next.examined;
        assert!(next.done.is_some());
    }
    latencies.sort_by(f64::total_cmp);
    // Without the index: list the pending tasks and pick one.
    let mut scans = Vec::new();
    for _ in 0..5 {
        let begun = Instant::now();
        let read = db.begin_read().unwrap();
        let pending = tasks::list(
            &read,
            NS,
            &[tasks::Status::Pending],
            None,
            usize::MAX,
            Timestamp::now(),
        )
        .unwrap();
        let best = pending
            .iter()
            .filter(|t| t.waiting == 0 && t.requires.is_empty())
            .max_by_key(|t| t.priority);
        assert!(best.is_some());
        scans.push(begun.elapsed().as_secs_f64() * 1e3);
    }
    scans.sort_by(f64::total_cmp);
    // A gate completed: its dependents become ready.
    let gate = db
        .write(|tx| {
            tasks::claim(
                tx,
                NS,
                &account,
                "gate-001",
                &request,
                &policy,
                Timestamp::now(),
            )
        })
        .unwrap()
        .unwrap();
    let lease = gate.task.lease.unwrap();
    let begun = Instant::now();
    db.write(|tx| {
        tasks::end(
            tx,
            NS,
            "gate-001",
            &tasks::Holder {
                account: &account,
                lease: &lease.id,
                fence: lease.fence,
            },
            tasks::End::Complete,
            None,
            None,
            Timestamp::now(),
        )
    })
    .unwrap()
    .unwrap();
    let gate_ms = begun.elapsed().as_secs_f64() * 1e3;
    println!(
        "| {total} | {:.2} | {:.2} | {:.1} | {:.1} | {} | {gate_ms:.1} |",
        percentile(&latencies, 0.50),
        percentile(&latencies, 0.99),
        examined as f64 / rounds as f64,
        percentile(&scans, 0.50),
        total * 9 / 10 / gates,
    );
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn chain(depth: usize) {
    let (db, path) = temp_db(&format!("chain-{depth}"));
    db.write(|tx| {
        for i in 0..depth {
            tasks::create(
                tx,
                NS,
                "lead",
                &tasks::NewTask {
                    key: format!("c-{i:05}"),
                    title: format!("Step {i}"),
                    depends_on: if i == 0 {
                        vec![]
                    } else {
                        vec![tasks::Dependency {
                            task: format!("c-{:05}", i - 1),
                            optional: false,
                        }]
                    },
                    ..tasks::NewTask::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    // The cycle check walks the whole chain: c-00000 cannot wait for the last.
    let begun = Instant::now();
    let refused = db.write(|tx| {
        tasks::depend(
            tx,
            NS,
            "lead",
            false,
            "c-00000",
            &format!("c-{:05}", depth - 1),
            false,
            Timestamp::now(),
        )
    });
    let cycle_ms = begun.elapsed().as_secs_f64() * 1e3;
    assert!(matches!(refused, Err(grafeno::Error::Conflict(_))));
    println!("| {depth} | {cycle_ms:.2} |");
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn contended(agents: usize) {
    let (db, path) = temp_db(&format!("contended-{agents}"));
    let (count, files) = (2_000, 500);
    db.write(|tx| {
        for i in 0..count {
            tasks::create(
                tx,
                NS,
                "lead",
                &tasks::NewTask {
                    key: format!("t-{i:05}"),
                    title: format!("Edit {i}"),
                    priority: (i % 7) as i64,
                    resources: vec![collab::Need {
                        key: format!("file-{:03}", i % files),
                        mode: collab::Mode::Exclusive,
                    }],
                    ..tasks::NewTask::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    let sessions: Vec<(String, String)> = (0..agents).map(|i| make_agent(&db, i, &[])).collect();
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let policy = tasks::LeasePolicy::default();
    let start = Instant::now();
    let handles: Vec<_> = sessions
        .into_iter()
        .map(|(account, session)| {
            let writer = writer.clone();
            std::thread::spawn(move || {
                let mut latencies = Vec::new();
                let mut won = Vec::new();
                for _ in 0..(files * 2 / agents).max(1) {
                    let (account, session) = (account.clone(), session.clone());
                    let begun = Instant::now();
                    let next = writer
                        .write(move |tx| {
                            tasks::claim_next(
                                tx,
                                NS,
                                &account,
                                &tasks::ClaimRequest {
                                    session: &session,
                                    lease_secs: Some(600),
                                    expected_version: None,
                                },
                                256,
                                &policy,
                                Timestamp::now(),
                            )
                        })
                        .unwrap();
                    latencies.push(begun.elapsed().as_secs_f64() * 1e3);
                    match next.done {
                        Some(done) => won.push(done.task.key),
                        None => break,
                    }
                }
                (latencies, won)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let seconds = start.elapsed().as_secs_f64();
    let mut latencies: Vec<f64> = results.iter().flat_map(|(l, _)| l.clone()).collect();
    latencies.sort_by(f64::total_cmp);
    let mut won: Vec<String> = results.into_iter().flat_map(|(_, w)| w).collect();
    let claims = won.len();
    won.sort();
    won.dedup();
    let duplicates = claims - won.len();
    // Every file held by one task at most.
    let read = db.begin_read().unwrap();
    let mut twice = 0;
    for f in 0..files {
        if let Some(resource) =
            collab::resources::get(&read, NS, &format!("file-{f:03}"), Timestamp::now()).unwrap()
            && resource.holds.len() > 1
        {
            twice += 1;
        }
    }
    println!(
        "| {agents} | {:.0} | {:.2} | {:.2} | {claims} | {duplicates} | {twice} |",
        claims as f64 / seconds,
        percentile(&latencies, 0.50),
        percentile(&latencies, 0.99),
    );
    drop(read);
    drop(writer);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn main() {
    let max: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000);
    // A second argument, 3 or 4: only that phase's measurements.
    let only = std::env::args().nth(2);
    exposure();
    if only.is_none() {
        phase_one_and_two(max);
    }
    if only.is_none() || only.as_deref() == Some("3") {
        phase_three(max);
    }
    if only.is_none() || only.as_deref() == Some("4") {
        phase_four(max);
    }
    if only.is_none() || only.as_deref() == Some("5") {
        phase_five(max);
    }
    if only.is_none() || only.as_deref() == Some("6") {
        phase_six();
    }
    if only.is_none() || only.as_deref() == Some("7") {
        phase_seven();
    }
}

fn checkpoint_lookup(total: usize) {
    use grafeno_memory::checkpoint::{self, NewCheckpoint, ResumeQuery};
    let (db, path) = temp_db(&format!("checkpoints-{total}"));
    // Ten checkpoints a task.
    for batch in 0..total.div_ceil(1_000) {
        db.write(|tx| {
            for i in batch * 1_000..((batch + 1) * 1_000).min(total) {
                checkpoint::save_checkpoint(
                    tx,
                    NS,
                    NewCheckpoint {
                        task: format!("task {}", i % (total / 10)),
                        summary: format!("Step {i}"),
                        ..NewCheckpoint::default()
                    },
                )?;
            }
            Ok(())
        })
        .unwrap();
    }
    let query = |i: usize| ResumeQuery {
        task: Some(format!("task {}", i % (total / 10))),
        ..ResumeQuery::default()
    };
    let mut indexed = Vec::new();
    {
        let read = db.begin_read().unwrap();
        for i in 0..200 {
            let (found, ms) = timed(|| checkpoint::resume(&read, NS, &query(i * 7)).unwrap());
            assert!(found.is_some());
            indexed.push(ms);
        }
    }
    let mut saving = Vec::new();
    for i in 0..50 {
        let (_, ms) = timed(|| {
            db.write(|tx| {
                checkpoint::save_checkpoint(
                    tx,
                    NS,
                    NewCheckpoint {
                        task: format!("task {}", i * 3),
                        summary: "More".into(),
                        ..NewCheckpoint::default()
                    },
                )
            })
            .unwrap()
        });
        saving.push(ms);
    }
    // As before the index: every checkpoint read.
    db.write(|tx| tx.delete_state(NS, "checkpoint.indexed", ""))
        .unwrap();
    let mut scanned = Vec::new();
    {
        let read = db.begin_read().unwrap();
        for i in 0..10 {
            let (found, ms) = timed(|| checkpoint::resume(&read, NS, &query(i * 7)).unwrap());
            assert!(found.is_some());
            scanned.push(ms);
        }
    }
    for list in [&mut indexed, &mut saving, &mut scanned] {
        list.sort_by(f64::total_cmp);
    }
    println!(
        "| {total} | {:.3} | {:.2} | {:.2} |",
        percentile(&indexed, 0.50),
        percentile(&scanned, 0.50),
        percentile(&saving, 0.50),
    );
    drop(db);
    let _ = std::fs::remove_file(path);
}

/// The text a tool answers, and its tokens (bytes / 4).
fn answered(
    server: &McpServer,
    tool: &str,
    arguments: serde_json::Value,
) -> (serde_json::Value, usize) {
    let out = server.call(tool, arguments).unwrap();
    assert_ne!(out["isError"], json!(true), "{tool}: {out}");
    let text = out["content"][0]["text"].as_str().unwrap().to_owned();
    (out["structuredContent"].clone(), text.len() / 4)
}

/// A memory of its own words, so that none repeats another.
fn varied(i: usize) -> String {
    const WORDS: [&str; 40] = [
        "parser",
        "cache",
        "billing",
        "tokens",
        "deploy",
        "schema",
        "index",
        "replica",
        "backup",
        "quota",
        "latency",
        "session",
        "webhook",
        "export",
        "import",
        "search",
        "vector",
        "ledger",
        "invoice",
        "refund",
        "audit",
        "metrics",
        "alerts",
        "storage",
        "network",
        "proxy",
        "router",
        "queue",
        "worker",
        "scheduler",
        "timeout",
        "retry",
        "budget",
        "release",
        "rollback",
        "flag",
        "review",
        "license",
        "cluster",
        "leader",
    ];
    let pick = |k: usize| WORDS[(i * 7 + k * 13 + i / 3) % WORDS.len()];
    format!(
        "Decision {i} on the {} and the {}: keep the {} apart from the {}, measure the {} weekly, owner team {}.",
        pick(0),
        pick(1),
        pick(2),
        pick(3),
        pick(4),
        i % 5
    )
}

fn differential() {
    let (db, path) = temp_db("differential");
    let collab = Arc::new(Collaboration::default());
    let agent = server(&db, &collab, "builder");
    answered(&agent, "palace_create", json!({ "name": "Grafeno" }));
    let (room, _) = answered(
        &agent,
        "palace_create_room",
        json!({ "palace": "Grafeno", "name": "Release", "loci": ["decisions"] }),
    );
    let room = room["id"].as_str().unwrap().to_owned();
    for i in 0..30 {
        let (memory, _) = answered(&agent, "remember", json!({ "text": varied(i) }));
        answered(
            &agent,
            "palace_anchor",
            json!({ "memory": memory["id"], "room": room, "locus": "decisions" }),
        );
    }
    println!("\n## Tokens of answers, first and again with what is held (bytes / 4)");
    println!("| Answer | First | Again, nothing changed | Again, one memory changed |");
    println!("| --- | ---: | ---: | ---: |");
    // Sent and held: memories in the answer, memories left out as held.
    let counted = |value: &serde_json::Value, tokens: usize, list: &str| {
        let sent = match list {
            "memories" => value["memories"].as_array().map_or(0, Vec::len),
            _ => value["v"].as_object().map_or(0, |v| v.len()),
        };
        format!(
            "{tokens} ({sent} sent, {} held)",
            value["known"].as_u64().unwrap_or(0)
        )
    };
    let (first, first_tokens) = answered(
        &agent,
        "palace_enter",
        json!({ "room": room, "versions": true, "budget": 6_000 }),
    );
    let held: serde_json::Map<String, serde_json::Value> = first["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["id"].as_str().unwrap().to_owned(), m["v"].clone()))
        .collect();
    let (again_value, again) = answered(
        &agent,
        "palace_enter",
        json!({ "room": room, "known": held, "known_cursor": first["cursor"], "budget": 6_000 }),
    );
    let one = held.keys().next().unwrap().clone();
    answered(
        &agent,
        "update",
        json!({ "id": one, "text": "Release decision changed: the parser ships now" }),
    );
    let (changed_value, changed) = answered(
        &agent,
        "palace_enter",
        json!({ "room": room, "known": held, "known_cursor": first["cursor"], "budget": 6_000 }),
    );
    println!(
        "| palace_enter (30 memories, budget 6 000) | {} | {} | {} |",
        counted(&first, first_tokens, "memories"),
        counted(&again_value, again, "memories"),
        counted(&changed_value, changed, "memories"),
    );

    let query = "which decision keeps what apart and who owns it";
    let (first, first_tokens) = answered(
        &agent,
        "context",
        json!({ "query": query, "versions": true }),
    );
    let held = first["v"].clone();
    let (again_value, again) = answered(
        &agent,
        "context",
        json!({ "query": query, "known": held, "known_cursor": first["cursor"] }),
    );
    let some = held.as_object().unwrap().keys().next().unwrap().clone();
    answered(
        &agent,
        "update",
        json!({ "id": some, "text": "Release decision changed again: the parser flag stays" }),
    );
    let (changed_value, changed) = answered(
        &agent,
        "context",
        json!({ "query": query, "known": held, "known_cursor": first["cursor"] }),
    );
    println!(
        "| context (budget 1 500) | {} | {} | {} |",
        counted(&first, first_tokens, "v"),
        counted(&again_value, again, "v"),
        counted(&changed_value, changed, "v"),
    );

    let session =
        answered(&agent, "agent_register", json!({ "agent_id": "builder" })).0["session"].clone();
    answered(
        &agent,
        "task_create",
        json!({ "id": "parser", "title": "Rewrite the parser", "room": room }),
    );
    let (claimed, _) = answered(
        &agent,
        "task_claim",
        json!({ "id": "parser", "session": session }),
    );
    let (saved, _) = answered(
        &agent,
        "task_checkpoint",
        json!({
        "id": "parser", "lease": claimed["lease"], "fence": claimed["fence"],
        "summary": "Tokenizer done, grammar half way, fuzzing not started",
        "done": ["tokenizer", "error recovery"], "next": ["finish the grammar", "fuzz for an hour", "measure"],
        "decisions": ["keep the old AST", "no new dependency"], "files": ["src/parser.rs", "src/lexer.rs"],
        "commit": "abc1234", "tests": ["unit: 41 passed"], "blockers": [] }),
    );
    let (_, first_tokens) = answered(&agent, "task_resume", json!({ "id": "parser" }));
    let (_, again) = answered(
        &agent,
        "task_resume",
        json!({ "id": "parser", "known_checkpoint": saved["checkpoint"], "history": 0 }),
    );
    println!("| task_resume | {first_tokens} | {again} | - |");
    drop(agent);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn phase_six() {
    println!("\n## A task's latest checkpoint against the number of checkpoints (10 a task)");
    println!("| Checkpoints | Indexed p50 ms | Reading them all p50 ms | Saving one p50 ms |");
    println!("| ---: | ---: | ---: | ---: |");
    for total in [1_000, 10_000, 50_000] {
        checkpoint_lookup(total);
    }
    differential();
}

fn timed<T>(work: impl FnOnce() -> T) -> (T, f64) {
    let begun = Instant::now();
    let out = work();
    (out, begun.elapsed().as_secs_f64() * 1e3)
}

fn log_length(entries: usize) {
    use collab::events::{Filter, sync};
    let (db, path) = temp_db(&format!("log-{entries}"));
    // One entry (and one task.created event) per task.
    for batch in 0..entries.div_ceil(1_000) {
        db.write(|tx| {
            for i in batch * 1_000..((batch + 1) * 1_000).min(entries) {
                tasks::create(
                    tx,
                    NS,
                    "lead",
                    &tasks::NewTask {
                        key: format!("t-{i:07}"),
                        title: format!("Task {i}"),
                        ..tasks::NewTask::default()
                    },
                )?;
            }
            Ok(())
        })
        .unwrap();
    }
    let read = db.begin_read().unwrap();
    let last = read.changes(NS, 0, 0).unwrap().last;
    let now = Timestamp::now();
    let mut tail = Vec::new();
    let mut filtered = Vec::new();
    let mut scanned = 0;
    for _ in 0..20 {
        let (got, ms) =
            timed(|| sync(&read, NS, last - 100, &Filter::default(), 100, now).unwrap());
        assert_eq!(got.items.len(), 100);
        tail.push(ms);
        let one = Filter {
            task: Some(format!("t-{:07}", entries - 5_000)),
            ..Filter::default()
        };
        let (got, ms) = timed(|| sync(&read, NS, last - 10_000, &one, 100, now).unwrap());
        assert_eq!(got.items.len(), 1);
        scanned = got.scanned;
        filtered.push(ms);
    }
    tail.sort_by(f64::total_cmp);
    filtered.sort_by(f64::total_cmp);
    println!(
        "| {entries} | {:.2} | {:.2} | {scanned} | {:.0} |",
        percentile(&tail, 0.50),
        percentile(&filtered, 0.50),
        scanned as f64 / percentile(&filtered, 0.50) * 1e3,
    );
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn expiry_check(leases: usize) {
    let (db, path) = temp_db(&format!("expiry-{leases}"));
    if leases > 0 {
        let (account, session) = make_agent(&db, 0, &[]);
        db.write(|tx| {
            for i in 0..leases {
                let key = format!("t-{i:05}");
                tasks::create(
                    tx,
                    NS,
                    "lead",
                    &tasks::NewTask {
                        key: key.clone(),
                        title: key.clone(),
                        ..tasks::NewTask::default()
                    },
                )?;
                tasks::claim(
                    tx,
                    NS,
                    &account,
                    &key,
                    &tasks::ClaimRequest {
                        session: &session,
                        lease_secs: Some(3_600),
                        expected_version: None,
                    },
                    &tasks::LeasePolicy::default(),
                    Timestamp::now(),
                )?
                .unwrap();
            }
            Ok(())
        })
        .unwrap();
    }
    let read = db.begin_read().unwrap();
    let mut times = Vec::new();
    for _ in 0..10_000 {
        let (_, ms) = timed(|| tasks::next_expiry(&read, NS).unwrap());
        times.push(ms * 1e3);
    }
    times.sort_by(f64::total_cmp);
    println!(
        "| {leases} | {:.1} | {:.1} |",
        percentile(&times, 0.50),
        percentile(&times, 0.99)
    );
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn reconnecting(agents: usize) {
    use collab::events::{Filter, cursor, set_cursor, sync};
    let (db, path) = temp_db(&format!("reconnect-{agents}"));
    let count = 1_000;
    db.write(|tx| {
        for i in 0..count {
            tasks::create(
                tx,
                NS,
                "lead",
                &tasks::NewTask {
                    key: format!("t-{i:05}"),
                    title: format!("Task {i}"),
                    ..tasks::NewTask::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    let start_at = db.begin_read().unwrap().changes(NS, 0, 0).unwrap().last;
    let sessions: Vec<(String, String)> = (0..agents).map(|i| make_agent(&db, i, &[])).collect();
    let after_agents = db.begin_read().unwrap().changes(NS, 0, 0).unwrap().last;
    db.write(|tx| set_cursor(tx, NS, "reader", "main", after_agents, Timestamp::now()))
        .unwrap();
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let working = Arc::new(AtomicBool::new(true));
    // The reader: pages of 50, acknowledged; away for 20 ms every 5 pages.
    let reader = {
        let (db, writer, working) = (db.clone(), writer.clone(), working.clone());
        std::thread::spawn(move || {
            let mut got: Vec<(u64, String, Option<String>)> = Vec::new();
            let mut pages = Vec::new();
            let mut absences = 0;
            loop {
                let finished = !working.load(Ordering::SeqCst);
                let read = db.begin_read().unwrap();
                let since = cursor(&read, NS, "reader", "main").unwrap();
                let (page, ms) = timed(|| {
                    sync(&read, NS, since, &Filter::default(), 50, Timestamp::now()).unwrap()
                });
                drop(read);
                pages.push(ms);
                got.extend(
                    page.items
                        .iter()
                        .map(|i| (i.seq, i.kind.clone(), i.key.clone())),
                );
                let next = page.cursor;
                writer
                    .write(move |tx| set_cursor(tx, NS, "reader", "main", next, Timestamp::now()))
                    .unwrap();
                if page.items.is_empty() && !page.more && finished {
                    break;
                }
                if pages.len() % 5 == 0 {
                    absences += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            (got, pages, absences)
        })
    };
    let policy = tasks::LeasePolicy::default();
    let start = Instant::now();
    let handles: Vec<_> = sessions
        .into_iter()
        .map(|(account, session)| {
            let writer = writer.clone();
            std::thread::spawn(move || {
                let mut done = 0;
                loop {
                    let (a, s) = (account.clone(), session.clone());
                    let next = writer
                        .write(move |tx| {
                            tasks::claim_next(
                                tx,
                                NS,
                                &a,
                                &tasks::ClaimRequest {
                                    session: &s,
                                    lease_secs: Some(600),
                                    expected_version: None,
                                },
                                64,
                                &policy,
                                Timestamp::now(),
                            )
                        })
                        .unwrap();
                    let Some(claimed) = next.done else { break };
                    let lease = claimed.task.lease.clone().unwrap();
                    let (a, key) = (account.clone(), claimed.task.key.clone());
                    writer
                        .write(move |tx| {
                            tasks::end(
                                tx,
                                NS,
                                &key,
                                &tasks::Holder {
                                    account: &a,
                                    lease: &lease.id,
                                    fence: lease.fence,
                                },
                                tasks::End::Complete,
                                None,
                                None,
                                Timestamp::now(),
                            )
                        })
                        .unwrap()
                        .unwrap();
                    done += 1;
                }
                done
            })
        })
        .collect();
    let completed: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    let seconds = start.elapsed().as_secs_f64();
    working.store(false, Ordering::SeqCst);
    let (got, mut pages, absences) = reader.join().unwrap();
    // The log, read whole, is the reference.
    let read = db.begin_read().unwrap();
    let mut expected = Vec::new();
    let mut at = after_agents;
    loop {
        let page = sync(&read, NS, at, &Filter::default(), 1_000, Timestamp::now()).unwrap();
        expected.extend(
            page.items
                .iter()
                .map(|i| (i.seq, i.kind.clone(), i.key.clone())),
        );
        at = page.cursor;
        if !page.more {
            break;
        }
    }
    let _ = start_at;
    let mut seen = std::collections::HashSet::new();
    let duplicates = got.iter().filter(|e| !seen.insert((*e).clone())).count();
    let wanted: std::collections::HashSet<_> = expected.iter().cloned().collect();
    let missing = wanted.iter().filter(|e| !seen.contains(*e)).count();
    let out_of_order = got.windows(2).filter(|w| w[0].0 > w[1].0).count();
    pages.sort_by(f64::total_cmp);
    println!(
        "| {agents} | {completed} | {:.0} | {} | {} | {absences} | {:.2} | {:.2} | {missing} | {duplicates} | {out_of_order} |",
        completed as f64 / seconds,
        expected.len(),
        got.len(),
        percentile(&pages, 0.50),
        percentile(&pages, 0.99),
    );
    drop(read);
    drop(writer);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn phase_five(max: usize) {
    println!("\n## events::sync against the length of the change log");
    println!(
        "| Entries | Last 100 p50 ms | One task in the last 10 000 p50 ms | Entries read | Entries read/s |"
    );
    println!("| ---: | ---: | ---: | ---: | ---: |");
    for entries in [10_000, 100_000, 500_000] {
        log_length(entries);
    }
    println!("\n## The expiry sweep's check of a namespace (next_expiry, 10 000 times)");
    println!("| Leases held | p50 µs | p99 µs |");
    println!("| ---: | ---: | ---: |");
    for leases in [0, 1_000] {
        expiry_check(leases);
    }
    println!("\n## Agents complete 1 000 tasks while a reader comes and goes");
    println!(
        "| Agents | Completed | Completions/s | Events in the log | Events received | Absences | Page p50 ms | Page p99 ms | Missing | Duplicates | Out of order |"
    );
    println!("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for agents in [1, 10, 50, 100].into_iter().filter(|n| *n <= max) {
        reconnecting(agents);
    }
}

fn replacement(text: String) -> collab::knowledge::Replacement {
    collab::knowledge::Replacement {
        text,
        ..collab::knowledge::Replacement::default()
    }
}

fn line_length(length: usize) {
    use collab::knowledge::{Change, supersede};
    let (db, path) = temp_db(&format!("line-{length}"));
    let mut current = db
        .write(|tx| tx.create_node(NS, grafeno::NewNode::new("Decision").text("Version 1")))
        .unwrap();
    let mut latencies = Vec::new();
    for v in 2..=length {
        let begun = Instant::now();
        let done = db
            .write(|tx| {
                supersede(
                    tx,
                    NS,
                    "bench",
                    current,
                    Some(v as u64 - 1),
                    Change::Supersession,
                    &replacement(format!("Version {v}")),
                    None,
                    &[],
                    Timestamp::now(),
                )
            })
            .unwrap()
            .unwrap();
        latencies.push(begun.elapsed().as_secs_f64() * 1e3);
        current = done.new;
    }
    let tail: Vec<f64> = latencies.iter().rev().take(20).copied().collect();
    let mut tail = tail;
    tail.sort_by(f64::total_cmp);
    let read = db.begin_read().unwrap();
    let begun = Instant::now();
    let at = collab::knowledge::version(&read, NS, current, Timestamp::now()).unwrap();
    let read_ms = begun.elapsed().as_secs_f64() * 1e3;
    assert_eq!(at.current_version, length as u64);
    println!(
        "| {length} | {:.2} | {read_ms:.2} |",
        percentile(&tail, 0.50)
    );
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn racing(agents: usize) {
    use collab::knowledge::{Change, supersede};
    let (db, path) = temp_db(&format!("race-{agents}"));
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let rounds = 20;
    let mut current = db
        .write(|tx| tx.create_node(NS, grafeno::NewNode::new("Decision").text("Version 1")))
        .unwrap();
    let mut written = Vec::new();
    let mut latencies = Vec::new();
    let start = Instant::now();
    for round in 0..rounds {
        let barrier = Arc::new(std::sync::Barrier::new(agents));
        let handles: Vec<_> = (0..agents)
            .map(|agent| {
                let (writer, barrier) = (writer.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    let begun = Instant::now();
                    let outcome = writer
                        .write(move |tx| {
                            supersede(
                                tx,
                                NS,
                                &format!("account-{agent}"),
                                current,
                                Some(round as u64 + 1),
                                Change::Supersession,
                                &replacement(format!("Round {round} by {agent}")),
                                None,
                                &[],
                                Timestamp::now(),
                            )
                        })
                        .unwrap();
                    (
                        begun.elapsed().as_secs_f64() * 1e3,
                        outcome.ok().map(|done| done.new),
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        latencies.extend(results.iter().map(|(ms, _)| *ms));
        let winners: Vec<grafeno::NodeId> = results.iter().filter_map(|(_, new)| *new).collect();
        written.push(winners.len());
        current = winners[0];
    }
    let seconds = start.elapsed().as_secs_f64();
    latencies.sort_by(f64::total_cmp);
    let read = db.begin_read().unwrap();
    let at = collab::knowledge::version(&read, NS, current, Timestamp::now()).unwrap();
    let total: usize = written.iter().sum();
    println!(
        "| {agents} | {:.0} | {:.2} | {:.2} | {} | {} | {} |",
        (rounds * agents) as f64 / seconds,
        percentile(&latencies, 0.50),
        percentile(&latencies, 0.99),
        written.iter().max().unwrap(),
        total,
        at.branches.len(),
    );
    drop(read);
    drop(writer);
    drop(db);
    let _ = std::fs::remove_file(path);
}

fn phase_four(max: usize) {
    println!("\n## supersede against the length of the line");
    println!("| Versions | supersede p50 ms (last 20) | version read ms |");
    println!("| ---: | ---: | ---: |");
    for length in [10, 100, 1_000] {
        line_length(length);
    }
    println!("\n## Every agent replaces the same version at once (20 rounds)");
    println!(
        "| Agents | Attempts/s | p50 ms | p99 ms | Most new versions in a round | New versions | Branches |"
    );
    println!("| ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for agents in [1, 10, 50, 100].into_iter().filter(|n| *n <= max) {
        racing(agents);
    }
}

fn phase_one_and_two(max: usize) {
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

fn phase_three(max: usize) {
    println!("\n## claim_next against the number of tasks (one agent, 100 claims)");
    println!(
        "| Tasks | p50 ms | p99 ms | Examined/claim | List-and-filter p50 ms | Dependents per gate | Gate completed ms |"
    );
    println!("| ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for total in [1_000, 10_000, 50_000] {
        graph(total);
    }
    println!("\n## Cycle check (a dependency at the end of a chain)");
    println!("| Chain | ms |");
    println!("| ---: | ---: |");
    for depth in [10, 100, 1_000, 5_000] {
        chain(depth);
    }
    println!("\n## Concurrent claim_next, 2 000 tasks on 500 files (exclusive)");
    println!("| Agents | Claims/s | p50 ms | p99 ms | Claims | Duplicates | Files held twice |");
    println!("| ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for agents in [1, 10, 50, 100].into_iter().filter(|n| *n <= max) {
        contended(agents);
    }
}

/// A server of these profiles, as `builder`.
fn profiled(db: &Arc<Grafeno>, collab: &Arc<Collaboration>, profiles: &str) -> McpServer {
    let (profiles, _) = Profiles::parse(&[profiles.to_owned()]).unwrap();
    server(db, collab, "builder").with_profiles(profiles)
}

/// Bytes of a whole `tools/call` result (text, structured content and
/// flags), as the client receives it.
fn envelope(server: &McpServer, tool: &str, arguments: serde_json::Value) -> usize {
    let out = server.call(tool, arguments).unwrap();
    assert_ne!(out["isError"], json!(true), "{tool}: {out}");
    serde_json::to_string(&out).unwrap().len()
}

fn phase_seven() {
    let (db, path) = temp_db("tokens");
    let collab = Arc::new(Collaboration::default());
    let full = profiled(&db, &collab, "all");
    let lean = profiled(&db, &collab, "all,lean");
    full.call("palace_create", json!({ "name": "Grafeno" }))
        .unwrap();
    let room = full
        .call(
            "palace_create_room",
            json!({ "palace": "Grafeno", "name": "Release" }),
        )
        .unwrap()["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for i in 0..30 {
        let memory = full.call("remember", json!({ "text": varied(i) })).unwrap();
        full.call(
            "palace_anchor",
            json!({ "memory": memory["structuredContent"]["id"], "room": room }),
        )
        .unwrap();
    }
    for i in 0..20 {
        full.call(
            "task_create",
            json!({ "id": format!("task-{i:02}"), "title": format!("Task number {i}"), "priority": i % 3 }),
        )
        .unwrap();
    }
    let since = full.call("changes", json!({})).unwrap()["structuredContent"]["last"]
        .as_u64()
        .unwrap()
        - 20;
    println!("\n## Answers: whole tools/call results, ~tokens (bytes / 4)");
    println!("| Answer | Full | Lean | Brief | Brief and lean |");
    println!("| --- | ---: | ---: | ---: | ---: |");
    let cases = [
        (
            "recall (10 results)",
            "recall",
            json!({ "query": "decision keep measure owner" }),
            true,
        ),
        (
            "context (budget 1 500)",
            "context",
            json!({ "query": "decision keep measure owner" }),
            false,
        ),
        (
            "palace_enter (30 memories, budget 1 500)",
            "palace_enter",
            json!({ "room": room }),
            true,
        ),
        (
            "changes (20 entries)",
            "changes",
            json!({ "since": since, "limit": 20 }),
            true,
        ),
        ("resume", "resume", json!({}), false),
        ("task_list (20 tasks)", "task_list", json!({}), false),
        (
            "events_sync (20 events)",
            "events_sync",
            json!({ "cursor": since }),
            false,
        ),
    ];
    for (label, tool, arguments, detailed) in cases {
        let a = envelope(&full, tool, arguments.clone());
        let b = envelope(&lean, tool, arguments.clone());
        let (c, d) = if detailed {
            let mut brief = arguments.clone();
            brief["detail"] = json!("brief");
            (
                (envelope(&full, tool, brief.clone()) / 4).to_string(),
                (envelope(&lean, tool, brief) / 4).to_string(),
            )
        } else {
            ("-".into(), "-".into())
        };
        println!("| {label} | {} | {} | {c} | {d} |", a / 4, b / 4);
    }

    // Starting work: four calls, or agent_start.
    let rounds = 50;
    let mut separate = (0usize, 0.0f64);
    let mut combined = (0usize, 0.0f64);
    for i in 0..rounds {
        let agent = format!("agent-{i}");
        let worker = profiled(&db, &collab, "all,lean");
        let start = Instant::now();
        let mut bytes = envelope(&worker, "agent_register", json!({ "agent_id": agent }));
        bytes += envelope(
            &worker,
            "task_list",
            json!({ "status": ["reserved", "in_progress"] }),
        );
        bytes += envelope(&worker, "task_list", json!({ "ready": true, "limit": 5 }));
        bytes += envelope(&worker, "events_sync", json!({ "limit": 1 }));
        separate.0 += bytes;
        separate.1 += start.elapsed().as_secs_f64() * 1_000.0;
        let start = Instant::now();
        combined.0 += envelope(
            &worker,
            "agent_start",
            json!({ "agent_id": format!("{agent}-b") }),
        );
        combined.1 += start.elapsed().as_secs_f64() * 1_000.0;
    }
    println!("\n## Starting work ({rounds} agents, lean answers)");
    println!("| Way | Calls | ~Tokens of answers | ms |");
    println!("| --- | ---: | ---: | ---: |");
    println!(
        "| agent_register, task_list ×2, events_sync | 4 | {} | {:.2} |",
        separate.0 / rounds / 4,
        separate.1 / rounds as f64
    );
    println!(
        "| agent_start | 1 | {} | {:.2} |",
        combined.0 / rounds / 4,
        combined.1 / rounds as f64
    );

    // Twenty memories: twenty calls, or one batch.
    let calls: Vec<serde_json::Value> = (0..20)
        .map(|i| json!({ "tool": "remember", "arguments": { "text": format!("Batch memory {i}: {}", varied(100 + i)) } }))
        .collect();
    let start = Instant::now();
    let mut bytes = 0;
    let mut sent = 0;
    for call in &calls {
        sent += serde_json::to_string(&call["arguments"]).unwrap().len();
        bytes += envelope(&lean, "remember", call["arguments"].clone());
    }
    let one_by_one = start.elapsed().as_secs_f64() * 1_000.0;
    let arguments = json!({ "calls": calls });
    let start = Instant::now();
    let batched = envelope(&lean, "batch", arguments.clone());
    let batch_ms = start.elapsed().as_secs_f64() * 1_000.0;
    println!("\n## Twenty memories (lean answers)");
    println!("| Way | Calls | ~Tokens sent | ~Tokens of answers | ms |");
    println!("| --- | ---: | ---: | ---: | ---: |");
    println!(
        "| remember ×20 | 20 | {} | {} | {one_by_one:.2} |",
        sent / 4,
        bytes / 4
    );
    println!(
        "| batch | 1 | {} | {batched} | {batch_ms:.2} |",
        serde_json::to_string(&arguments).unwrap().len() / 4,
        batched = batched / 4
    );
    drop(full);
    drop(lean);
    drop(db);
    let _ = std::fs::remove_file(path);
}
