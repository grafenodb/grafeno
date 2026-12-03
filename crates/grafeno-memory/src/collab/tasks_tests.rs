use std::sync::Arc;

use grafeno::{Error, Grafeno, Timestamp, Writer, WriterOptions};
use serde_json::json;

use super::*;
use crate::collab::identity::{AgentSpec, register};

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
    let a = agent(&db, "ana", "codex", &[]);
    let b = agent(&db, "bob", "grok", &[]);
    let created = task(&db, "task-001", &[]);
    assert_eq!((created.status, created.version), (Status::Pending, 1));

    let won = claim_at(&db, "ana", &a, "task-001", 900, at(0)).unwrap();
    let lease = won.task.lease.clone().unwrap();
    assert_eq!(lease.fence, 1);
    assert_eq!(lease.agent, "codex");
    assert_eq!(won.task.status, Status::Reserved);
    assert_eq!(won.task.version, 2);
    assert_eq!(lease.expires_at, at(900));

    // The same session again: the same lease, nothing written.
    let again = claim_at(&db, "ana", &a, "task-001", 900, at(1)).unwrap();
    assert!(again.again);
    assert_eq!(again.task.lease.unwrap().id, lease.id);

    let lost = claim_at(&db, "bob", &b, "task-001", 900, at(2)).unwrap_err();
    assert_eq!(lost.code, "unavailable");
    assert_eq!(lost.owner.as_deref(), Some("codex"));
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
    let codex = agent(&db, "ana", "codex", &[]);
    let agy = agent(&db, "bob", "agy", &[]);
    task(&db, "task-001", &[]);
    let first = claim_at(&db, "ana", &codex, "task-001", 900, at(0)).unwrap();
    assert_eq!(
        claim_at(&db, "bob", &agy, "task-001", 900, at(1))
            .unwrap_err()
            .code,
        "unavailable"
    );
    let old = holder("ana", &first);
    let released = end_at(&db, "task-001", &old, End::Release, at(2)).unwrap();
    assert_eq!(released.task.status, Status::Pending);
    assert_eq!(released.task.checkpoint.as_deref(), Some("cp-4"));
    assert_eq!(released.task.last.as_ref().unwrap().agent, "codex");
    // The same release again: nothing more happens.
    assert!(
        end_at(&db, "task-001", &old, End::Release, at(3))
            .unwrap()
            .again
    );

    let second = claim_at(&db, "bob", &agy, "task-001", 900, at(4)).unwrap();
    let fence = second.task.lease.as_ref().unwrap().fence;
    assert!(fence > old.fence, "the token went up");
    // Codex's old lease: every operation refused as stale.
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
    assert_eq!(held.lease.unwrap().agent, "agy");
}

#[test]
fn an_expired_lease_is_worth_nothing_and_the_task_can_be_claimed() {
    let db = Grafeno::in_memory().unwrap();
    let grok = agent(&db, "ana", "grok", &[]);
    let codex = agent(&db, "bob", "codex", &[]);
    task(&db, "task-001", &[]);
    let first = claim_at(&db, "ana", &grok, "task-001", 10, at(0)).unwrap();
    let old = holder("ana", &first);
    // Still held one second before.
    assert_eq!(
        claim_at(&db, "bob", &codex, "task-001", 60, at(9))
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
    let taken = claim_at(&db, "bob", &codex, "task-001", 60, at(10)).unwrap();
    assert_eq!(taken.task.lease.as_ref().unwrap().agent, "codex");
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
    let s = agent(&db, "ana", "codex", &[]);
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
    let s = agent(&db, "ana", "codex", &[]);
    let other = agent(&db, "bob", "grok", &[]);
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
    let s = agent(&db, "ana", "codex", &[]);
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
        s = agent(&db, "ana", "codex", &[]);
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
    let s = agent(&db, "ana", "codex", &[]);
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
    assert_eq!(node.props["owner"], "codex");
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
