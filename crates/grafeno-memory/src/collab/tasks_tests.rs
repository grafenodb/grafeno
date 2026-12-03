#![allow(clippy::result_large_err)] // Refusals carry what the caller needs to act; tests return them.

use std::sync::Arc;

use grafeno::{Error, Grafeno, Timestamp, Writer, WriterOptions};
use serde_json::json;

use super::*;
use crate::collab::identity::{AgentSpec, register};
use crate::collab::resources::{self, Mode, Need};

const NS: &str = "team";
const POLICY: LeasePolicy = LeasePolicy {
    default_secs: 60,
    min_secs: 1,
    max_secs: 3_600,
};

fn at(secs: i64) -> Timestamp {
    Timestamp::from_secs(1_800_000_000 + secs)
}

fn agent(db: &Grafeno, account: &str, id: &str, caps: &[&str]) -> String {
    db.write(|tx| {
        register(
            tx,
            NS,
            account,
            None,
            &AgentSpec {
                agent_id: id.into(),
                capabilities: caps.iter().map(|c| c.to_string()).collect(),
                ..AgentSpec::default()
            },
            16,
        )
    })
    .unwrap()
    .session
    .id
}

fn task(db: &Grafeno, key: &str, requires: &[&str]) -> Task {
    db.write(|tx| {
        create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: key.into(),
                title: format!("Do {key}"),
                requires: requires.iter().map(|c| c.to_string()).collect(),
                ..NewTask::default()
            },
        )
    })
    .unwrap()
}

fn claim_at(
    db: &Grafeno,
    account: &str,
    session: &str,
    key: &str,
    secs: u64,
    now: Timestamp,
) -> Outcome {
    db.write(|tx| {
        claim(
            tx,
            NS,
            account,
            key,
            &ClaimRequest {
                session,
                lease_secs: Some(secs),
                expected_version: None,
            },
            &POLICY,
            now,
        )
    })
    .unwrap()
}

fn holder<'a>(account: &'a str, done: &'a Done) -> Holder<'a> {
    let lease = done.task.lease.as_ref().unwrap();
    Holder {
        account,
        lease: &lease.id,
        fence: lease.fence,
    }
}

fn end_at(db: &Grafeno, key: &str, holder: &Holder, how: End, now: Timestamp) -> Outcome {
    db.write(|tx| {
        end(
            tx,
            NS,
            key,
            holder,
            how,
            Some("quota_exhausted"),
            Some("cp-4"),
            now,
        )
    })
    .unwrap()
}

#[test]
fn a_claim_is_granted_once_and_others_are_told_who_holds_it() {
    let db = Grafeno::in_memory().unwrap();
    let a = agent(&db, "ana", "builder", &[]);
    let b = agent(&db, "bob", "reviewer", &[]);
    let created = task(&db, "task-001", &[]);
    assert_eq!((created.status, created.version), (Status::Pending, 1));

    let won = claim_at(&db, "ana", &a, "task-001", 900, at(0)).unwrap();
    let lease = won.task.lease.clone().unwrap();
    assert_eq!(lease.fence, 1);
    assert_eq!(lease.agent, "builder");
    assert_eq!(won.task.status, Status::Reserved);
    assert_eq!(won.task.version, 2);
    assert_eq!(lease.expires_at, at(900));

    // The same session again: the same lease, nothing written.
    let again = claim_at(&db, "ana", &a, "task-001", 900, at(1)).unwrap();
    assert!(again.again);
    assert_eq!(again.task.lease.unwrap().id, lease.id);

    let lost = claim_at(&db, "bob", &b, "task-001", 900, at(2)).unwrap_err();
    assert_eq!(lost.code, "unavailable");
    assert_eq!(lost.owner.as_deref(), Some("builder"));
    assert_eq!(lost.expires_at, Some(at(900)));

    // Another principal's session cannot be used to claim.
    let stolen = db.write(|tx| {
        claim(
            tx,
            NS,
            "bob",
            "task-001",
            &ClaimRequest {
                session: &a,
                ..ClaimRequest::default()
            },
            &POLICY,
            at(3),
        )
    });
    assert!(matches!(stolen, Err(Error::Forbidden(_))));
}

#[test]
fn concurrent_claims_through_the_group_commit_writer_have_one_winner() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let sessions: Vec<(String, String)> = (0..64)
        .map(|i| {
            let account = format!("acct-{i}");
            let session = agent(&db, &account, &format!("agent-{i}"), &[]);
            (account, session)
        })
        .collect();
    for round in 0..20 {
        task(&db, &format!("t-{round}"), &[]);
    }
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let handles: Vec<_> = sessions
        .into_iter()
        .map(|(account, session)| {
            let writer = writer.clone();
            std::thread::spawn(move || {
                let mut won = Vec::new();
                for round in 0..20 {
                    let key = format!("t-{round}");
                    let (account, session, key2) = (account.clone(), session.clone(), key.clone());
                    let outcome = writer
                        .write(move |tx| {
                            claim(
                                tx,
                                NS,
                                &account,
                                &key2,
                                &ClaimRequest {
                                    session: &session,
                                    lease_secs: Some(600),
                                    expected_version: None,
                                },
                                &POLICY,
                                Timestamp::now(),
                            )
                        })
                        .unwrap();
                    if let Ok(done) = outcome {
                        won.push((key, done.task.lease.unwrap().fence));
                    }
                }
                won
            })
        })
        .collect();
    let mut wins: Vec<(String, u64)> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    wins.sort();
    assert_eq!(wins.len(), 20, "one winner per task: {wins:?}");
    let mut fences: Vec<u64> = wins.iter().map(|(_, fence)| *fence).collect();
    fences.sort();
    fences.dedup();
    assert_eq!(fences.len(), 20, "a fencing token per lease");
    assert_eq!(last_fence(&db.begin_read().unwrap(), NS).unwrap(), 20);
}

#[test]
fn release_hands_the_task_on_and_the_old_lease_counts_for_nothing() {
    let db = Grafeno::in_memory().unwrap();
    let builder = agent(&db, "ana", "builder", &[]);
    let tester = agent(&db, "bob", "tester", &[]);
    task(&db, "task-001", &[]);
    let first = claim_at(&db, "ana", &builder, "task-001", 900, at(0)).unwrap();
    assert_eq!(
        claim_at(&db, "bob", &tester, "task-001", 900, at(1))
            .unwrap_err()
            .code,
        "unavailable"
    );
    let old = holder("ana", &first);
    let released = end_at(&db, "task-001", &old, End::Release, at(2)).unwrap();
    assert_eq!(released.task.status, Status::Pending);
    assert_eq!(released.task.checkpoint.as_deref(), Some("cp-4"));
    assert_eq!(released.task.last.as_ref().unwrap().agent, "builder");
    // The same release again: nothing more happens.
    assert!(
        end_at(&db, "task-001", &old, End::Release, at(3))
            .unwrap()
            .again
    );

    let second = claim_at(&db, "bob", &tester, "task-001", 900, at(4)).unwrap();
    let fence = second.task.lease.as_ref().unwrap().fence;
    assert!(fence > old.fence, "the token went up");
    // Builder's old lease: every operation refused as stale.
    for how in [End::Release, End::Complete, End::Fail] {
        let refused = end_at(&db, "task-001", &old, how, at(5)).unwrap_err();
        assert_eq!(refused.code, "stale", "{how:?}");
        assert_eq!(refused.fence, Some(fence));
    }
    let refused = db
        .write(|tx| renew(tx, NS, "task-001", &old, Some(900), false, &POLICY, at(5)))
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, "stale");
    let current = db.begin_read().unwrap();
    let held = get(&current, NS, "task-001").unwrap().unwrap();
    assert_eq!(held.lease.unwrap().agent, "tester");
}

#[test]
fn an_expired_lease_is_worth_nothing_and_the_task_can_be_claimed() {
    let db = Grafeno::in_memory().unwrap();
    let reviewer = agent(&db, "ana", "reviewer", &[]);
    let builder = agent(&db, "bob", "builder", &[]);
    task(&db, "task-001", &[]);
    let first = claim_at(&db, "ana", &reviewer, "task-001", 10, at(0)).unwrap();
    let old = holder("ana", &first);
    // Still held one second before.
    assert_eq!(
        claim_at(&db, "bob", &builder, "task-001", 60, at(9))
            .unwrap_err()
            .code,
        "unavailable"
    );
    // At its expiry: renewal refused, claim granted; one owner.
    let renewal = db
        .write(|tx| renew(tx, NS, "task-001", &old, Some(10), false, &POLICY, at(10)))
        .unwrap()
        .unwrap_err();
    assert_eq!(renewal.code, "expired");
    let taken = claim_at(&db, "bob", &builder, "task-001", 60, at(10)).unwrap();
    assert_eq!(taken.task.lease.as_ref().unwrap().agent, "builder");
    assert_eq!(taken.task.lease.as_ref().unwrap().fence, 2);
    // The late release of the expired lease does not touch the new one.
    let late = end_at(&db, "task-001", &old, End::Release, at(11)).unwrap_err();
    assert_eq!(late.code, "stale");
    let read = db.begin_read().unwrap();
    let events: Vec<Event> = history(&read, NS, "task-001", 0, 100)
        .unwrap()
        .into_iter()
        .map(|entry| entry.event)
        .collect();
    assert_eq!(
        events,
        [
            Event::Created,
            Event::Claimed,
            Event::Expired,
            Event::Claimed
        ]
    );
    // The last checkpoint survives.
    assert_eq!(
        get(&read, NS, "task-001").unwrap().unwrap().status,
        Status::Reserved
    );
}

#[test]
fn renewal_extends_and_can_start_the_work_without_a_new_version() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &[]);
    task(&db, "t", &[]);
    let claimed = claim_at(&db, "ana", &s, "t", 30, at(0)).unwrap();
    let h = holder("ana", &claimed);
    let renewed = db
        .write(|tx| renew(tx, NS, "t", &h, Some(30), false, &POLICY, at(20)))
        .unwrap()
        .unwrap();
    assert_eq!(renewed.task.version, claimed.task.version);
    assert_eq!(renewed.task.lease.as_ref().unwrap().expires_at, at(50));
    assert_eq!(renewed.task.events, claimed.task.events, "no history entry");
    // Asking beyond the policy gets the policy's maximum.
    let long = db
        .write(|tx| renew(tx, NS, "t", &h, Some(1_000_000), true, &POLICY, at(40)))
        .unwrap()
        .unwrap();
    assert_eq!(long.task.lease.as_ref().unwrap().expires_at, at(40 + 3_600));
    assert_eq!(long.task.status, Status::InProgress);
    assert_eq!(long.task.version, claimed.task.version + 1);
    let read = db.begin_read().unwrap();
    assert_eq!(next_expiry(&read, NS).unwrap(), Some(at(40 + 3_600)));
}

#[test]
fn complete_fail_and_cancel_end_the_task_as_they_should() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &[]);
    let other = agent(&db, "bob", "reviewer", &[]);
    for key in ["done", "broken", "dropped"] {
        task(&db, key, &[]);
    }
    let claimed = claim_at(&db, "ana", &s, "done", 60, at(0)).unwrap();
    let h = holder("ana", &claimed);
    let completed = end_at(&db, "done", &h, End::Complete, at(1)).unwrap();
    assert_eq!(completed.task.status, Status::Completed);
    assert!(end_at(&db, "done", &h, End::Complete, at(2)).unwrap().again);
    // A completed task is not claimed again, and a different ending of the
    // same lease is refused.
    assert_eq!(
        claim_at(&db, "bob", &other, "done", 60, at(3))
            .unwrap_err()
            .code,
        "unavailable"
    );
    assert_eq!(
        end_at(&db, "done", &h, End::Release, at(3))
            .unwrap_err()
            .code,
        "stale"
    );

    let claimed = claim_at(&db, "ana", &s, "broken", 60, at(0)).unwrap();
    let failed = end_at(&db, "broken", &holder("ana", &claimed), End::Fail, at(1)).unwrap();
    assert_eq!(failed.task.status, Status::Failed);

    let claimed = claim_at(&db, "ana", &s, "dropped", 60, at(0)).unwrap();
    let not_allowed = db.write(|tx| cancel(tx, NS, "bob", false, "dropped", None, at(1)));
    assert!(matches!(not_allowed, Err(Error::Forbidden(_))));
    let cancelled = db
        .write(|tx| {
            cancel(
                tx,
                NS,
                "lead",
                false,
                "dropped",
                Some("out of scope"),
                at(1),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.task.status, Status::Cancelled);
    assert!(cancelled.task.lease.is_none());
    assert_eq!(
        end_at(
            &db,
            "dropped",
            &holder("ana", &claimed),
            End::Complete,
            at(2)
        )
        .unwrap_err()
        .code,
        "stale"
    );
    assert!(
        db.write(|tx| cancel(tx, NS, "x", true, "dropped", None, at(3)))
            .unwrap()
            .unwrap()
            .again
    );
}

#[test]
fn a_claim_checks_the_expected_version_and_the_capabilities() {
    let db = Grafeno::in_memory().unwrap();
    let rust = agent(&db, "ana", "backend", &["rust", "testing"]);
    let docs = agent(&db, "bob", "writer", &["docs"]);
    task(&db, "t", &["Rust"]);
    let refused = claim_at(&db, "bob", &docs, "t", 60, at(0)).unwrap_err();
    assert_eq!(refused.code, "capabilities");
    assert_eq!(refused.missing, ["rust"]);
    let stale = db
        .write(|tx| {
            claim(
                tx,
                NS,
                "ana",
                "t",
                &ClaimRequest {
                    session: &rust,
                    lease_secs: None,
                    expected_version: Some(7),
                },
                &POLICY,
                at(0),
            )
        })
        .unwrap()
        .unwrap_err();
    assert_eq!((stale.code, stale.version), ("version", 1));
    let granted = db
        .write(|tx| {
            claim(
                tx,
                NS,
                "ana",
                "t",
                &ClaimRequest {
                    session: &rust,
                    lease_secs: None,
                    expected_version: Some(1),
                },
                &POLICY,
                at(0),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        granted.task.lease.unwrap().expires_at,
        at(POLICY.default_secs as i64)
    );
}

#[test]
fn expire_due_records_what_ran_out_and_leaves_the_rest() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &[]);
    for key in ["a", "b", "c"] {
        task(&db, key, &[]);
    }
    claim_at(&db, "ana", &s, "a", 10, at(0)).unwrap();
    claim_at(&db, "ana", &s, "b", 20, at(0)).unwrap();
    let c = claim_at(&db, "ana", &s, "c", 30, at(0)).unwrap();
    // c is released before it runs out: its entry goes with the release.
    end_at(&db, "c", &holder("ana", &c), End::Release, at(1)).unwrap();
    let expired = db.write(|tx| expire_due(tx, NS, at(20), 100)).unwrap();
    assert_eq!(expired, ["a", "b"]);
    let read = db.begin_read().unwrap();
    assert_eq!(next_expiry(&read, NS).unwrap(), None);
    let a = get(&read, NS, "a").unwrap().unwrap();
    assert_eq!(a.status, Status::Pending);
    assert_eq!(a.last.unwrap().how, Event::Expired);
    drop(read);
    assert!(
        db.write(|tx| expire_due(tx, NS, at(100), 100))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn fencing_tokens_keep_going_up_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fence.redb");
    let s;
    {
        let db = Grafeno::open(&path).unwrap();
        s = agent(&db, "ana", "builder", &[]);
        task(&db, "a", &[]);
        task(&db, "b", &[]);
        let a = claim_at(&db, "ana", &s, "a", 60, at(0)).unwrap();
        assert_eq!(a.task.lease.unwrap().fence, 1);
    }
    let db = Grafeno::open(&path).unwrap();
    let b = claim_at(&db, "ana", &s, "b", 60, at(1)).unwrap();
    assert_eq!(b.task.lease.unwrap().fence, 2);
}

#[test]
fn generic_writes_cannot_change_a_task_and_the_projection_follows_it() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &[]);
    let created = task(&db, "t", &[]);
    let mut props = serde_json::Map::new();
    props.insert("status".into(), json!("completed"));
    assert!(matches!(
        db.write(|tx| tx.set_node_props(NS, created.node, props.clone())),
        Err(Error::Forbidden(_))
    ));
    assert!(matches!(
        db.write(|tx| tx.delete_node(NS, created.node)),
        Err(Error::Forbidden(_))
    ));
    claim_at(&db, "ana", &s, "t", 60, at(0)).unwrap();
    let read = db.begin_read().unwrap();
    let node = read.node(NS, created.node).unwrap().unwrap();
    assert!(node.has_label(TASK));
    assert_eq!(node.props["status"], "reserved");
    assert_eq!(node.props["owner"], "builder");
    assert_eq!(node.props["fence"], 1);
    assert_eq!(node.props["version"], 2);
    // Found by its title.
    let hits = read.search_text(NS, "Do t", 5).unwrap();
    assert!(hits.iter().any(|hit| hit.node == created.node));
    // Listing by status, at a time.
    assert_eq!(
        list(&read, NS, &[Status::Reserved], None, 10, at(1))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        list(&read, NS, &[Status::Pending], None, 10, at(100))
            .unwrap()
            .len(),
        1
    );
}

// Phase 3: the task graph and resources.

fn task_with(
    db: &Grafeno,
    key: &str,
    priority: i64,
    depends_on: &[Dependency],
    resources: &[Need],
) -> Task {
    db.write(|tx| {
        create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: key.into(),
                title: format!("Do {key}"),
                priority,
                depends_on: depends_on.to_vec(),
                resources: resources.to_vec(),
                ..NewTask::default()
            },
        )
    })
    .unwrap()
}

fn on(task: &str) -> Dependency {
    Dependency {
        task: task.into(),
        optional: false,
    }
}

fn need(key: &str, mode: Mode) -> Need {
    Need {
        key: key.into(),
        mode,
    }
}

fn next_at(db: &Grafeno, account: &str, session: &str, scan: usize, now: Timestamp) -> Next {
    db.write(|tx| {
        claim_next(
            tx,
            NS,
            account,
            &ClaimRequest {
                session,
                lease_secs: Some(60),
                expected_version: None,
            },
            scan,
            &POLICY,
            now,
        )
    })
    .unwrap()
}

fn depend_on(
    db: &Grafeno,
    account: &str,
    key: &str,
    target: &str,
    optional: bool,
) -> grafeno::Result<Outcome> {
    db.write(|tx| depend(tx, NS, account, false, key, target, optional, at(0)))
}

#[test]
fn required_dependencies_gate_a_claim_until_they_are_completed() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &[]);
    task(&db, "a", &[]);
    task(&db, "b", &[]);
    let c = task_with(
        &db,
        "c",
        0,
        &[
            on("a"),
            Dependency {
                task: "b".into(),
                optional: true,
            },
        ],
        &[],
    );
    assert_eq!(c.waiting, 1, "only the required one counts");
    assert!(!c.is_ready());
    let refused = claim_at(&db, "ana", &s, "c", 60, at(0)).unwrap_err();
    assert_eq!(refused.code, "waiting");
    assert_eq!(refused.waiting_on, vec!["a".to_string()]);

    // Released, the dependency does not count as done; completed, it does.
    let a = claim_at(&db, "ana", &s, "a", 60, at(1)).unwrap();
    end_at(&db, "a", &holder("ana", &a), End::Release, at(2)).unwrap();
    assert_eq!(
        claim_at(&db, "ana", &s, "c", 60, at(3)).unwrap_err().code,
        "waiting"
    );
    let a = claim_at(&db, "ana", &s, "a", 60, at(4)).unwrap();
    end_at(&db, "a", &holder("ana", &a), End::Complete, at(5)).unwrap();
    let read = db.begin_read().unwrap();
    let c = get(&read, NS, "c").unwrap().unwrap();
    assert_eq!((c.waiting, c.is_ready()), (0, true));
    let last = history(&read, NS, "c", 0, 10).unwrap().pop().unwrap();
    assert_eq!(
        (last.event, last.other.as_deref()),
        (Event::DependencyMet, Some("a"))
    );
    // The projection has an edge per dependency, kept like the tasks.
    let edges: Vec<_> = read
        .edges(NS)
        .unwrap()
        .into_iter()
        .filter(|edge| edge.label == DEPENDS_ON && edge.from == c.node)
        .collect();
    assert_eq!(edges.len(), 2);
    drop(read);
    assert!(matches!(
        db.write(|tx| tx.delete_edge(NS, edges[0].id)),
        Err(Error::Forbidden(_))
    ));
    let won = claim_at(&db, "ana", &s, "c", 60, at(6)).unwrap();
    assert_eq!(won.task.status, Status::Reserved);

    // A dependency that does not exist is refused, and nothing is written.
    let missing = db.write(|tx| {
        create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: "d".into(),
                title: "Do d".into(),
                depends_on: vec![on("nowhere")],
                ..NewTask::default()
            },
        )
    });
    assert!(missing.is_err());
    assert!(get(&db.begin_read().unwrap(), NS, "d").unwrap().is_none());
}

#[test]
fn a_dependency_that_would_close_a_cycle_is_refused() {
    let db = Grafeno::in_memory().unwrap();
    task(&db, "a", &[]);
    task_with(&db, "b", 0, &[on("a")], &[]);
    task_with(&db, "c", 0, &[on("b")], &[]);
    let Err(Error::Conflict(message)) = depend_on(&db, "lead", "a", "c", false) else {
        panic!("a cycle was let through");
    };
    assert!(message.contains("a → c → b → a"), "{message}");
    assert!(matches!(
        depend_on(&db, "lead", "a", "a", false),
        Err(Error::Invalid(_))
    ));
    // Optional dependencies close cycles too: they order the work.
    assert!(matches!(
        depend_on(&db, "lead", "a", "b", true),
        Err(Error::Conflict(_))
    ));
    // Only the creator (or an administrator) changes what a task needs.
    assert!(matches!(
        depend_on(&db, "mallory", "c", "a", false),
        Err(Error::Forbidden(_))
    ));
    // A new dependency, then the same again, then made optional.
    let added = depend_on(&db, "lead", "c", "a", false).unwrap().unwrap();
    assert_eq!(added.task.waiting, 2);
    assert!(
        depend_on(&db, "lead", "c", "a", false)
            .unwrap()
            .unwrap()
            .again
    );
    let optional = depend_on(&db, "lead", "c", "a", true).unwrap().unwrap();
    assert_eq!(optional.task.waiting, 1);
    // A held task's dependencies do not change under its holder.
    let s = agent(&db, "ana", "builder", &[]);
    claim_at(&db, "ana", &s, "a", 60, at(0)).unwrap();
    task(&db, "e", &[]);
    assert_eq!(
        depend_on(&db, "lead", "a", "e", false)
            .unwrap()
            .unwrap_err()
            .code,
        "unavailable"
    );
}

#[test]
fn claim_next_takes_the_best_ready_task_without_scanning_the_rest() {
    let db = Grafeno::in_memory().unwrap();
    let plain = agent(&db, "ana", "builder", &[]);
    let rusty = agent(&db, "bob", "reviewer", &["rust"]);
    task(&db, "gate", &[]);
    // A thousand tasks waiting for the gate: never looked at.
    for i in 0..1_000 {
        task_with(&db, &format!("w-{i:04}"), 100, &[on("gate")], &[]);
    }
    task_with(&db, "low", 1, &[], &[]);
    task_with(&db, "high", 5, &[], &[]);
    task_with(&db, "high-later", 5, &[], &[]);
    db.write(|tx| {
        create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: "rust-only".into(),
                title: "Port it".into(),
                priority: 9,
                requires: vec!["rust".into()],
                ..NewTask::default()
            },
        )
    })
    .unwrap();

    let read = db.begin_read().unwrap();
    let order: Vec<String> = ready(&read, NS, 10)
        .unwrap()
        .into_iter()
        .map(|t| t.key)
        .collect();
    assert_eq!(order, ["rust-only", "high", "high-later", "low", "gate"]);
    drop(read);

    // A bounded look: one task examined, none it can take.
    let bounded = next_at(&db, "ana", &plain, 1, at(0));
    assert_eq!((bounded.done.is_none(), bounded.examined), (true, 1));
    // Skips what it lacks capabilities for; takes the highest, then oldest.
    let first = next_at(&db, "ana", &plain, 64, at(0));
    assert_eq!(first.done.unwrap().task.key, "high");
    assert_eq!(first.examined, 2);
    let second = next_at(&db, "ana", &plain, 64, at(0));
    assert_eq!(second.done.unwrap().task.key, "high-later");
    let rust = next_at(&db, "bob", &rusty, 64, at(0)).done.unwrap();
    assert_eq!(rust.task.key, "rust-only");
    assert_eq!(
        next_at(&db, "ana", &plain, 64, at(0))
            .done
            .unwrap()
            .task
            .key,
        "low"
    );
    let gate = next_at(&db, "ana", &plain, 64, at(0)).done.unwrap();
    assert_eq!(gate.task.key, "gate");
    let none = next_at(&db, "ana", &plain, 64, at(0));
    assert_eq!((none.done.is_none(), none.examined), (true, 0));

    // Completing the gate makes the thousand ready, best first.
    end_at(&db, "gate", &holder("ana", &gate), End::Complete, at(1)).unwrap();
    let after = next_at(&db, "ana", &plain, 64, at(2));
    assert_eq!(after.done.unwrap().task.key, "w-0000");
    assert_eq!(after.examined, 1);

    // Leases run out: claim_next records the expiries, so they are ready
    // again.
    let late = next_at(&db, "bob", &rusty, 64, at(61)).done.unwrap();
    assert_eq!(late.task.key, "w-0001");
    let read = db.begin_read().unwrap();
    let again: Vec<String> = ready(&read, NS, 2_000)
        .unwrap()
        .into_iter()
        .map(|t| t.key)
        .collect();
    for key in ["rust-only", "high", "high-later", "low"] {
        assert!(again.contains(&key.to_string()), "{key} is ready again");
    }
    assert!(!again.contains(&"w-0000".to_string()), "held until 62");
}

#[test]
fn resources_are_taken_all_or_none_and_conflicts_say_who_holds_them() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &[]);
    let r = agent(&db, "bob", "reviewer", &[]);
    task_with(
        &db,
        "t1",
        0,
        &[],
        &[
            need("src/db.rs", Mode::Exclusive),
            need("schema", Mode::Shared),
        ],
    );
    task_with(&db, "t2", 0, &[], &[need("schema", Mode::Shared)]);
    task_with(
        &db,
        "t3",
        0,
        &[],
        &[
            need("docs", Mode::Exclusive),
            need("src/db.rs", Mode::Exclusive),
        ],
    );

    let t1 = claim_at(&db, "ana", &s, "t1", 60, at(0)).unwrap();
    assert_eq!(t1.task.held.len(), 2);
    let t2 = claim_at(&db, "bob", &r, "t2", 60, at(0)).unwrap();
    let refused = claim_at(&db, "bob", &r, "t3", 60, at(1)).unwrap_err();
    assert_eq!(refused.code, "resources");
    assert_eq!(refused.conflicts.len(), 1);
    let conflict = &refused.conflicts[0];
    assert_eq!(
        (
            conflict.resource.as_str(),
            conflict.task.as_str(),
            conflict.agent.as_str(),
            conflict.mode
        ),
        ("src/db.rs", "t1", "builder", Mode::Exclusive)
    );
    // None taken: "docs" is free.
    let read = db.begin_read().unwrap();
    assert!(resources::get(&read, NS, "docs", at(1)).unwrap().is_none());
    assert_eq!(
        resources::get(&read, NS, "schema", at(1))
            .unwrap()
            .unwrap()
            .holds
            .len(),
        2
    );
    drop(read);
    // claim_next does not offer what it could not take.
    assert!(next_at(&db, "bob", &r, 64, at(1)).done.is_none());

    // An upgrade from shared to exclusive waits for the other sharer.
    let t2h = holder("bob", &t2);
    let upgrade = db
        .write(|tx| {
            reserve(
                tx,
                NS,
                "t2",
                &t2h,
                &[need("schema", Mode::Exclusive)],
                at(2),
            )
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(upgrade.conflicts[0].task, "t1");
    end_at(&db, "t1", &holder("ana", &t1), End::Complete, at(3)).unwrap();
    let upgraded = db
        .write(|tx| {
            reserve(
                tx,
                NS,
                "t2",
                &t2h,
                &[need("schema", Mode::Exclusive)],
                at(4),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(upgraded.task.held, vec![need("schema", Mode::Exclusive)]);

    // Released with the lease: t3 can be claimed now.
    let t3 = claim_at(&db, "ana", &s, "t3", 10, at(5)).unwrap();
    // A reservation lasts no longer than its lease, recorded or not.
    task_with(&db, "t4", 0, &[], &[need("docs", Mode::Shared)]);
    assert_eq!(
        claim_at(&db, "bob", &r, "t4", 60, at(14)).unwrap_err().code,
        "resources"
    );
    let t4 = claim_at(&db, "bob", &r, "t4", 60, at(15)).unwrap();
    assert_eq!(t4.task.status, Status::Reserved);
    // The old holder's lease (and so its reservation) counts for nothing.
    let stale = db
        .write(|tx| {
            reserve(
                tx,
                NS,
                "t3",
                &holder("ana", &t3),
                &[need("docs", Mode::Exclusive)],
                at(16),
            )
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(stale.code, "expired");

    // Given back by hand.
    let freed = db
        .write(|tx| free(tx, NS, "t2", &t2h, &[], at(17)))
        .unwrap()
        .unwrap();
    assert!(freed.task.held.is_empty());
    assert!(
        resources::get(&db.begin_read().unwrap(), NS, "schema", at(17))
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_holder_blocks_hands_off_and_the_task_is_kept_for_the_new_agent() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &["rust"]);
    let r = agent(&db, "bob", "reviewer", &["rust"]);
    let t = agent(&db, "carl", "tester", &[]);
    db.write(|tx| {
        create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: "port".into(),
                title: "Port it".into(),
                requires: vec!["rust".into()],
                ..NewTask::default()
            },
        )
    })
    .unwrap();

    // Blocked: out of the ready tasks until unblocked.
    let first = claim_at(&db, "ana", &s, "port", 60, at(0)).unwrap();
    let blocked = db
        .write(|tx| {
            end(
                tx,
                NS,
                "port",
                &holder("ana", &first),
                End::Block,
                Some("needs a decision"),
                None,
                at(1),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(blocked.task.status, Status::Blocked);
    assert!(ready(&db.begin_read().unwrap(), NS, 10).unwrap().is_empty());
    assert_eq!(
        claim_at(&db, "bob", &r, "port", 60, at(2))
            .unwrap_err()
            .code,
        "unavailable"
    );
    assert!(matches!(
        db.write(|tx| unblock(tx, NS, "carl", false, "port", None, at(2))),
        Err(Error::Forbidden(_))
    ));
    // Its last holder may unblock it.
    let open = db
        .write(|tx| unblock(tx, NS, "ana", false, "port", Some("decided"), at(3)))
        .unwrap()
        .unwrap();
    assert_eq!(open.task.status, Status::Pending);
    assert!(
        db.write(|tx| unblock(tx, NS, "ana", false, "port", None, at(3)))
            .unwrap()
            .unwrap()
            .again
    );

    // Handed off to the reviewer, with the checkpoint to take it up from.
    let second = claim_at(&db, "ana", &s, "port", 60, at(4)).unwrap();
    let h = holder("ana", &second);
    assert!(matches!(
        db.write(|tx| hand_off(tx, NS, "port", &h, "nobody", None, None, 300, at(5))),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        db.write(|tx| hand_off(tx, NS, "port", &h, "tester", None, None, 300, at(5)))
            .unwrap()
            .unwrap_err()
            .missing,
        vec!["rust".to_string()]
    );
    let handed = db
        .write(|tx| {
            hand_off(
                tx,
                NS,
                "port",
                &h,
                "reviewer",
                Some("my quota ran out"),
                Some("cp-9"),
                300,
                at(5),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(handed.task.offer.as_ref().unwrap().agent, "reviewer");
    assert_eq!(handed.task.checkpoint.as_deref(), Some("cp-9"));
    assert!(
        db.write(|tx| hand_off(tx, NS, "port", &h, "reviewer", None, None, 300, at(6)))
            .unwrap()
            .unwrap()
            .again
    );
    // Kept for the reviewer: refused to others, skipped by claim_next.
    let kept = claim_at(&db, "ana", &s, "port", 60, at(6)).unwrap_err();
    assert_eq!(
        (kept.code, kept.owner.as_deref()),
        ("unavailable", Some("reviewer"))
    );
    assert!(next_at(&db, "ana", &s, 64, at(6)).done.is_none());
    let taken = next_at(&db, "bob", &r, 64, at(7)).done.unwrap();
    assert_eq!(taken.task.key, "port");
    assert!(taken.task.offer.is_none());
    let kinds: Vec<Event> = history(&db.begin_read().unwrap(), NS, "port", 0, 20)
        .unwrap()
        .into_iter()
        .map(|entry| entry.event)
        .collect();
    assert_eq!(
        kinds,
        [
            Event::Created,
            Event::Claimed,
            Event::Blocked,
            Event::Unblocked,
            Event::Claimed,
            Event::HandedOff,
            Event::Claimed
        ]
    );
    let _ = t;
}

#[test]
fn an_offer_that_runs_out_is_open_to_anyone() {
    let db = Grafeno::in_memory().unwrap();
    let s = agent(&db, "ana", "builder", &[]);
    agent(&db, "bob", "reviewer", &[]);
    task(&db, "t", &[]);
    let held = claim_at(&db, "ana", &s, "t", 60, at(0)).unwrap();
    db.write(|tx| {
        hand_off(
            tx,
            NS,
            "t",
            &holder("ana", &held),
            "reviewer",
            None,
            None,
            30,
            at(1),
        )
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        claim_at(&db, "ana", &s, "t", 60, at(30)).unwrap_err().code,
        "unavailable"
    );
    assert!(claim_at(&db, "ana", &s, "t", 60, at(31)).is_ok());
}

#[test]
fn concurrent_claim_next_gives_each_task_to_one_agent() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let sessions: Vec<(String, String)> = (0..32)
        .map(|i| {
            let account = format!("acct-{i}");
            let session = agent(&db, &account, &format!("agent-{i}"), &[]);
            (account, session)
        })
        .collect();
    for i in 0..20 {
        task_with(
            &db,
            &format!("t-{i:02}"),
            i % 3,
            &[],
            &[need(&format!("file-{}", i % 7), Mode::Exclusive)],
        );
    }
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let handles: Vec<_> = sessions
        .into_iter()
        .map(|(account, session)| {
            let writer = writer.clone();
            std::thread::spawn(move || {
                let mut won = Vec::new();
                for _ in 0..5 {
                    let (account, session) = (account.clone(), session.clone());
                    let next = writer
                        .write(move |tx| {
                            claim_next(
                                tx,
                                NS,
                                &account,
                                &ClaimRequest {
                                    session: &session,
                                    lease_secs: Some(600),
                                    expected_version: None,
                                },
                                64,
                                &POLICY,
                                Timestamp::now(),
                            )
                        })
                        .unwrap();
                    if let Some(done) = next.done {
                        won.push(done.task.key);
                    }
                }
                won
            })
        })
        .collect();
    let mut wins: Vec<String> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    wins.sort();
    let all = wins.len();
    wins.dedup();
    assert_eq!(wins.len(), all, "no task given twice: {wins:?}");
    // One task per file at a time: seven files, seven holders.
    assert_eq!(all, 7);
}
