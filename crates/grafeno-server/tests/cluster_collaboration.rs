//! Collaborative memory, Phase 8, end to end: three `grafeno serve`
//! processes with `[cluster]` settings. Agents claim and complete tasks
//! through different members while the leader's process is killed: every
//! tool call is run by the leader (followers send it on), so no task has
//! two owners, fencing tokens keep growing across the change of leader,
//! and the events every reader syncs are the same on the new leader. A
//! local process may not write to a member's file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use grafeno::NodeId;
use serde_json::{Value, json};

const TOKEN: &str = "cluster-collab-token";
const TASKS: usize = 40;
const AGENTS: usize = 6;

fn free_ports(count: usize) -> Vec<u16> {
    let listeners: Vec<TcpListener> = (0..count)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    listeners
        .iter()
        .map(|l| l.local_addr().unwrap().port())
        .collect()
}

struct Member {
    id: u64,
    api: u16,
    child: Option<Child>,
}

impl Drop for Member {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn call(port: u16, method: &str, path: &str, body: Option<Value>) -> Option<(u16, Value)> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let url = format!("http://127.0.0.1:{port}{path}");
    let auth = format!("Bearer {TOKEN}");
    let response = if method == "GET" {
        agent.get(&url).header("Authorization", &auth).call()
    } else {
        agent
            .post(&url)
            .header("Authorization", &auth)
            .send_json(body.unwrap_or(json!({})))
    };
    let mut response = response.ok()?;
    let status = response.status().as_u16();
    let text = response.body_mut().read_to_string().ok()?;
    Some((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

/// A tool run through the member at `port`: its structured answer, or why
/// not (`Err`: the member is down, busy, or the tool answered an error).
fn tool(port: u16, name: &str, arguments: Value) -> Result<Value, String> {
    let (status, body) = call(
        port,
        "POST",
        &format!("/v1/c/tools/{name}"),
        Some(arguments),
    )
    .ok_or_else(|| "no answer".to_owned())?;
    if status != 200 {
        return Err(format!("{status}: {body}"));
    }
    if body["isError"] == json!(true) {
        return Err(body["content"][0]["text"].as_str().unwrap_or("").to_owned());
    }
    Ok(body["structuredContent"].clone())
}

fn status(port: u16) -> Option<Value> {
    call(port, "GET", "/v1/cluster", None).map(|(_, body)| body)
}

fn leader(members: &[Member]) -> usize {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        for (at, member) in members.iter().enumerate() {
            if member.child.is_some() && status(member.api).is_some_and(|s| s["role"] == "leader") {
                return at;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("no leader");
}

fn start(dir: &Path, id: u64, cluster: &[(u64, u16, u16)]) -> Child {
    let peers: Vec<String> = cluster
        .iter()
        .map(|(id, port, api)| {
            format!("{{ id = {id}, addr = \"127.0.0.1:{port}\", api = \"127.0.0.1:{api}\" }}")
        })
        .collect();
    let (_, own, api) = *cluster.iter().find(|(peer, _, _)| *peer == id).unwrap();
    let config = format!(
        "db = \"{}\"\naddr = \"127.0.0.1:{api}\"\ntoken = \"{TOKEN}\"\n\n\
         [cluster]\nid = {id}\naddr = \"127.0.0.1:{own}\"\nsecret = \"s3cret\"\nvoters = [1, 2, 3]\n\
         tick_ms = 20\npeers = [{}]\n",
        dir.join(format!("member-{id}.redb"))
            .to_string_lossy()
            .replace('\\', "/"),
        peers.join(", ")
    );
    let path = dir.join(format!("member-{id}.toml"));
    std::fs::write(&path, config).unwrap();
    Command::new(env!("CARGO_BIN_EXE_grafeno"))
        .args(["serve", "--config"])
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("member-{id}.log")))
                .unwrap(),
        )
        .spawn()
        .unwrap()
}

/// What the agents saw succeed.
#[derive(Default)]
struct Seen {
    /// (task, fence) of each claim granted, in the order granted.
    claims: Vec<(String, u64)>,
    /// Tasks whose completion was answered ok.
    completed: Vec<String>,
}

/// An agent: registers, then claims the best ready task and completes it,
/// through `ports[first]`, moving on to the next member when one does not
/// answer or is busy, until every task is done.
fn work(
    ports: Vec<u16>,
    first: usize,
    name: String,
    seen: Arc<Mutex<Seen>>,
    done: Arc<AtomicBool>,
) {
    let mut at = first;
    let deadline = Instant::now() + Duration::from_secs(90);
    // Through whichever member answers.
    let mut run = |tool_name: &str, arguments: Value| -> Result<Value, String> {
        let mut last = String::new();
        for _ in 0..40 {
            match tool(ports[at], tool_name, arguments.clone()) {
                Ok(value) => return Ok(value),
                Err(error)
                    if error == "no answer"
                        || error.starts_with("busy")
                        || error.starts_with("503")
                        || error.starts_with("421")
                        || error.contains("not the cluster's leader")
                        || error.contains("lost to a change of leader")
                        || error.contains("did not commit") =>
                {
                    last = error;
                    at = (at + 1) % ports.len();
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) => return Err(error),
            }
        }
        Err(last)
    };
    let mut session = None;
    while Instant::now() < deadline && !done.load(Ordering::Relaxed) {
        let current = match &session {
            Some(session) => session,
            None => match run("agent_register", json!({ "agent_id": name })) {
                Ok(answer) => session.insert(answer["session"].as_str().unwrap().to_owned()),
                Err(_) => continue,
            },
        };
        let claimed = match run(
            "task_claim",
            json!({ "session": current, "lease_seconds": 5 }),
        ) {
            Ok(claimed) => claimed,
            Err(_) => continue,
        };
        if claimed["ok"] != json!(true) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let task = claimed["id"].as_str().unwrap().to_owned();
        let fence = claimed["fence"].as_u64().unwrap();
        seen.lock().unwrap().claims.push((task.clone(), fence));
        // Some work.
        std::thread::sleep(Duration::from_millis(30));
        if let Ok(ended) = run(
            "task_end",
            json!({ "id": task, "lease": claimed["lease"], "fence": fence, "how": "complete" }),
        ) && ended["ok"] == json!(true)
        {
            seen.lock().unwrap().completed.push(task);
        }
    }
}

/// `call` again while the cluster is busy (an election), for a while.
fn retried(call: impl Fn() -> Result<Value, String>) -> Result<Value, String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match call() {
            Err(error)
                if Instant::now() < deadline
                    && (error.starts_with("busy")
                        || error.starts_with("503")
                        || error.starts_with("421")
                        || error == "no answer") =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

#[test]
fn claims_through_any_member_survive_the_leader_dying() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("grafeno-cluster-collab-{}", NodeId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let ports = free_ports(6);
    let cluster: Vec<(u64, u16, u16)> = (1..=3)
        .map(|id| (id, ports[id as usize - 1], ports[id as usize + 2]))
        .collect();
    let mut members: Vec<Member> = cluster
        .iter()
        .map(|(id, _, api)| Member {
            id: *id,
            api: *api,
            child: Some(start(&dir, *id, &cluster)),
        })
        .collect();
    let first = leader(&members);
    // Tasks made through a follower: it sends the calls to the leader.
    let follower = (first + 1) % 3;
    for i in 0..TASKS {
        // A write lost to an election (just after the start) is sent again;
        // one that was committed after all is then found made.
        let made = retried(|| {
            tool(
                members[follower].api,
                "task_create",
                json!({ "id": format!("t{i:02}"), "title": format!("Task {i}"), "priority": i % 4 }),
            )
        });
        assert!(
            made.is_ok() || made.as_ref().unwrap_err().contains("exists"),
            "{made:?}"
        );
    }
    // A follower serves no tool itself: what it answers is the leader's.
    let listed =
        retried(|| tool(members[follower].api, "task_list", json!({ "limit": 200 }))).unwrap();
    assert_eq!(listed["tasks"].as_array().unwrap().len(), TASKS);

    // What sending a call on costs: a call through the leader and through
    // a follower (which forwards it), medians of 50.
    let median = |port: u16, name: &str, arguments: Value| {
        let mut ms: Vec<f64> = (0..50)
            .map(|_| {
                let at = Instant::now();
                retried(|| tool(port, name, arguments.clone())).unwrap();
                at.elapsed().as_secs_f64() * 1_000.0
            })
            .collect();
        ms.sort_by(f64::total_cmp);
        ms[25]
    };
    eprintln!(
        "task_get p50: leader {:.2} ms, follower {:.2} ms; task_list ready p50: leader {:.2} ms, follower {:.2} ms",
        median(members[first].api, "task_get", json!({ "id": "t00" })),
        median(members[follower].api, "task_get", json!({ "id": "t00" })),
        median(
            members[first].api,
            "task_list",
            json!({ "ready": true, "limit": 1 })
        ),
        median(
            members[follower].api,
            "task_list",
            json!({ "ready": true, "limit": 1 })
        ),
    );
    eprintln!(
        "agent_register (a durable write through the cluster's log) p50: leader {:.2} ms, follower {:.2} ms",
        median(
            members[first].api,
            "agent_register",
            json!({ "agent_id": "probe" })
        ),
        median(
            members[follower].api,
            "agent_register",
            json!({ "agent_id": "probe" })
        ),
    );

    // An agent present before the change of leader.
    let watcher = retried(|| {
        tool(
            members[follower].api,
            "agent_register",
            json!({ "agent_id": "watcher" }),
        )
    })
    .unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();

    let apis: Vec<u16> = members.iter().map(|m| m.api).collect();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let done = Arc::new(AtomicBool::new(false));
    let agents: Vec<_> = (0..AGENTS)
        .map(|i| {
            let (apis, seen, done) = (apis.clone(), seen.clone(), done.clone());
            std::thread::spawn(move || work(apis, i % 3, format!("agent-{i}"), seen, done))
        })
        .collect();

    // Once some work is done, the leader's process dies.
    let deadline = Instant::now() + Duration::from_secs(30);
    while seen.lock().unwrap().completed.len() < TASKS / 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let fence_before = seen
        .lock()
        .unwrap()
        .claims
        .iter()
        .map(|(_, fence)| *fence)
        .max()
        .unwrap();
    let killed = first;
    let killed_at = Instant::now();
    if let Some(mut child) = members[killed].child.take() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let second = leader(&members);
    let elected = killed_at.elapsed();
    // Presence is kept by the leader that serves the tools: the new one
    // knows nobody yet, and the watcher's next heartbeat, through any
    // member, finds its session in the replicated records.
    let survivor = (0..3).find(|at| *at != killed && *at != second).unwrap();
    let beat = retried(|| {
        tool(
            members[survivor].api,
            "agent_heartbeat",
            json!({ "session": watcher }),
        )
    })
    .unwrap();
    assert_eq!(beat["ok"], true, "{beat}");
    let present = retried(|| {
        tool(
            members[survivor].api,
            "agent_list",
            json!({ "agent": "watcher" }),
        )
    })
    .unwrap();
    assert_eq!(
        present["present"][0]["session"],
        json!(watcher),
        "{present}"
    );
    assert_ne!(second, killed);

    // The agents go on through the members left, until every task is done.
    let finished = Arc::new(AtomicUsize::new(0));
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let completed = tool(
            members[second].api,
            "task_list",
            json!({ "status": ["completed"], "limit": 200 }),
        )
        .map(|answer| answer["tasks"].as_array().unwrap().len())
        .unwrap_or(0);
        finished.store(completed, Ordering::Relaxed);
        if completed == TASKS {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    done.store(true, Ordering::Relaxed);
    for agent in agents {
        agent.join().unwrap();
    }
    assert_eq!(finished.load(Ordering::Relaxed), TASKS, "every task done");
    let all_done = killed_at.elapsed();

    let seen = seen.lock().unwrap();
    // Fencing tokens are never given twice, and grow across the change of
    // leader.
    let fences: HashSet<u64> = seen.claims.iter().map(|(_, fence)| *fence).collect();
    assert_eq!(
        fences.len(),
        seen.claims.len(),
        "a fencing token given twice"
    );
    let after: Vec<u64> = seen
        .claims
        .iter()
        .map(|(_, fence)| *fence)
        .filter(|fence| *fence > fence_before)
        .collect();
    assert!(!after.is_empty(), "claims after the change of leader");
    eprintln!(
        "claims {} (after the change of leader {}), completions answered {},          fence before {fence_before}, new leader in {} ms, all done {} ms after the kill",
        seen.claims.len(),
        after.len(),
        seen.completed.len(),
        elected.as_millis(),
        all_done.as_millis()
    );
    // No task completed twice.
    let unique: HashSet<&String> = seen.completed.iter().collect();
    assert_eq!(unique.len(), seen.completed.len(), "a task completed twice");

    // The change log of the new leader, read as an agent syncs it: each
    // task claimed by one agent at a time, completed once.
    let mut cursor = 0;
    let mut by_task: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seqs = Vec::new();
    loop {
        let page = retried(|| {
            tool(
                members[second].api,
                "events_sync",
                json!({ "cursor": cursor, "types": ["task"], "limit": 1000 }),
            )
        })
        .unwrap();
        for item in page["changes"].as_array().unwrap() {
            seqs.push((
                item["seq"].as_u64().unwrap(),
                item["type"].as_str().unwrap().to_owned(),
                item["key"].as_str().unwrap().to_owned(),
            ));
            by_task
                .entry(item["key"].as_str().unwrap().to_owned())
                .or_default()
                .push(item["type"].as_str().unwrap().to_owned());
        }
        cursor = page["cursor"].as_u64().unwrap();
        if page["more"] != json!(true) {
            break;
        }
    }
    // One entry may carry several events (a lease expired and the task
    // claimed again in one write): the same sequence number, never the
    // same event twice.
    let unique: HashSet<&(u64, String, String)> = seqs.iter().collect();
    assert_eq!(unique.len(), seqs.len(), "an event twice");
    assert!(
        seqs.windows(2).all(|w| w[0].0 <= w[1].0),
        "events out of order"
    );
    assert_eq!(by_task.len(), TASKS);
    for (task, events) in &by_task {
        let mut held = false;
        let mut completed = 0;
        for event in events {
            match event.as_str() {
                "task.claimed" => {
                    assert!(!held, "{task} claimed while held: {events:?}");
                    held = true;
                }
                "task.released" | "task.expired" | "task.failed" => held = false,
                "task.completed" => {
                    assert!(held, "{task} completed unheld: {events:?}");
                    held = false;
                    completed += 1;
                }
                _ => {}
            }
        }
        assert_eq!(completed, 1, "{task}: {events:?}");
    }

    // The killed member comes back and catches up: the same tasks done,
    // read on it alone.
    members[killed].child = Some(start(&dir, members[killed].id, &cluster));
    let query = json!({ "query": "MATCH (t:Task) WHERE t.status = 'completed' RETURN count(t)" });
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut count = -1;
    while Instant::now() < deadline {
        if let Some((200, body)) = call(
            members[killed].api,
            "POST",
            "/v1/c/query",
            Some(query.clone()),
        ) {
            count = body["rows"][0][0].as_i64().unwrap_or(-1);
            if count == TASKS as i64 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(count, TASKS as i64, "the restarted member caught up");
    // Its change log holds the same events (the leader's entries, copied).
    let read = |port: u16| -> HashMap<u64, String> {
        let (code, body) = call(
            port,
            "GET",
            "/v1/c/changes?since=0&limit=1000&events=task",
            None,
        )
        .expect("an answer");
        assert_eq!(code, 200, "{body}");
        body["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["seq"].as_u64().unwrap(), c["events"].to_string()))
            .collect()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let leader_log = read(members[second].api);
    let mut restarted = read(members[killed].api);
    while restarted != leader_log && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        restarted = read(members[killed].api);
    }
    assert_eq!(restarted, leader_log);
    drop(members);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_local_process_does_not_write_to_a_members_file() {
    let dir = std::env::temp_dir().join(format!("grafeno-member-file-{}", NodeId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("member.redb");
    std::fs::write(dir.join("member.redb.raft"), b"").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_grafeno"))
        .args(["mcp", "--db"])
        .arg(&file)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("cluster member"), "{text}");
    assert!(!file.exists(), "nothing opened");
    // Reading it is allowed.
    let out = Command::new(env!("CARGO_BIN_EXE_grafeno"))
        .args(["mcp", "--read-only", "--db"])
        .arg(&file)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
