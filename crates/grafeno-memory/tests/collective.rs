//! Collective working memory (collaborative memory, Phase 6): checkpoints
//! found through their indexes, a task taken up by another agent from its
//! checkpoint alone, differential context, a room's open work, and
//! maintenance that leaves coordination state alone.

use std::collections::HashMap;

use grafeno::{Grafeno, NewEdge, NewNode, NodeId, Timestamp};
use grafeno_memory::checkpoint::{self, NewCheckpoint, ResumeQuery};
use grafeno_memory::collab::tasks::{self, ClaimRequest, End, Holder, LeasePolicy, NewTask};
use grafeno_memory::collab::{AgentSpec, register};
use grafeno_memory::palace::{self, NewRoom};
use grafeno_memory::{ContextOptions, DecayOptions, context_of, weak_memories};

const NS: &str = "team";
const POLICY: LeasePolicy = LeasePolicy {
    default_secs: 60,
    min_secs: 1,
    max_secs: 3_600,
};

fn session(db: &Grafeno, account: &str, agent: &str) -> String {
    db.write(|tx| {
        register(
            tx,
            NS,
            account,
            None,
            &AgentSpec {
                agent_id: agent.into(),
                ..AgentSpec::default()
            },
            16,
        )
    })
    .unwrap()
    .session
    .id
}

fn save(db: &Grafeno, task: &str, summary: &str, about: Option<NodeId>) -> NodeId {
    db.write(|tx| {
        checkpoint::save_checkpoint(
            tx,
            NS,
            NewCheckpoint {
                task: task.into(),
                summary: summary.into(),
                about,
                ..NewCheckpoint::default()
            },
        )
    })
    .unwrap()
}

fn query(task: &str) -> ResumeQuery {
    ResumeQuery {
        task: Some(task.into()),
        ..ResumeQuery::default()
    }
}

#[test]
fn checkpoints_are_found_through_the_index_old_ones_included() {
    let db = Grafeno::in_memory().unwrap();
    // A checkpoint written before the indexes existed: a bare node.
    let old = db
        .write(|tx| {
            tx.create_node(
                NS,
                NewNode::new(checkpoint::CHECKPOINT)
                    .prop("task", "Old work")
                    .prop("task_key", "old work")
                    .prop("summary", "From before"),
            )
        })
        .unwrap();
    // Not indexed yet: found by reading them all, as before.
    let read = db.begin_read().unwrap();
    assert_eq!(
        checkpoint::resume(&read, NS, &query("Old  WORK"))
            .unwrap()
            .unwrap()
            .id,
        old
    );
    assert!(
        read.state_entries(NS, "checkpoint.task", "", 10)
            .unwrap()
            .is_empty()
    );
    drop(read);
    // The first save indexes them all.
    let first = save(&db, "Billing", "Started", None);
    let second = save(&db, "billing", "Halfway", None);
    for i in 0..50 {
        save(&db, &format!("Other {i}"), "Noise", None);
    }
    let read = db.begin_read().unwrap();
    assert_eq!(
        read.state_entries(NS, "checkpoint.task", "", 100)
            .unwrap()
            .len(),
        53
    );
    let latest = checkpoint::resume(&read, NS, &query("BILLING"))
        .unwrap()
        .unwrap();
    assert_eq!((latest.id, latest.previous), (second, Some(first)));
    assert_eq!(
        checkpoint::resume(&read, NS, &query("old work"))
            .unwrap()
            .unwrap()
            .id,
        old
    );
    let all = checkpoint::checkpoints(&read, NS, &query("billing")).unwrap();
    assert_eq!(
        all.iter().map(|c| c.id).collect::<Vec<_>>(),
        [second, first]
    );
    drop(read);
    // A checkpoint deleted since is passed over.
    db.write(|tx| tx.delete_node(NS, second)).unwrap();
    let read = db.begin_read().unwrap();
    assert_eq!(
        checkpoint::resume(&read, NS, &query("billing"))
            .unwrap()
            .unwrap()
            .id,
        first
    );
}

#[test]
fn another_agent_goes_on_from_a_checkpoint_alone() {
    let db = Grafeno::in_memory().unwrap();
    let room = db
        .write(|tx| {
            let palace = palace::create_palace(tx, NS, "Grafeno", None)?.id;
            Ok(palace::create_room(tx, NS, palace, NewRoom::new("Parser"))?.id)
        })
        .unwrap();
    db.write(|tx| {
        tasks::create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: "parser".into(),
                title: "Rewrite the parser".into(),
                room: Some(room),
                ..NewTask::default()
            },
        )
    })
    .unwrap();
    let builder = session(&db, "account:builder", "builder");
    let tester = session(&db, "account:tester", "tester");
    let claim = |account: &str, session: &str| {
        db.write(|tx| {
            tasks::claim(
                tx,
                NS,
                account,
                "parser",
                &ClaimRequest {
                    session,
                    lease_secs: Some(60),
                    expected_version: None,
                },
                &POLICY,
                Timestamp::now(),
            )
        })
        .unwrap()
        .unwrap()
        .task
        .lease
        .unwrap()
    };
    let lease = claim("account:builder", &builder);
    let holder = Holder {
        account: "account:builder",
        lease: &lease.id,
        fence: lease.fence,
    };
    let note = NewCheckpoint {
        summary: "Tokenizer done, grammar half".into(),
        done: vec!["tokenizer".into()],
        next: vec!["finish the grammar".into(), "run the fuzz tests".into()],
        commit: Some("abc123".into()),
        tests: vec!["unit: 41 passed".into()],
        blockers: vec!["none".into()],
        ..NewCheckpoint::default()
    };
    // Only the holder saves one.
    let stranger = Holder {
        account: "account:tester",
        lease: &lease.id,
        fence: lease.fence,
    };
    let refused = db
        .write(|tx| tasks::checkpoint(tx, NS, "parser", &stranger, note.clone(), Timestamp::now()))
        .unwrap();
    assert!(refused.is_err());
    let (saved, id) = db
        .write(|tx| tasks::checkpoint(tx, NS, "parser", &holder, note.clone(), Timestamp::now()))
        .unwrap()
        .unwrap();
    assert_eq!(saved.task.checkpoint, Some(id.to_string()));
    db.write(|tx| {
        tasks::end(
            tx,
            NS,
            "parser",
            &holder,
            End::Release,
            Some("quota"),
            None,
            Timestamp::now(),
        )
    })
    .unwrap()
    .unwrap();
    // The tester knows nothing but the task's key.
    let resumed = tasks::resume(&db.begin_read().unwrap(), NS, "parser", 5).unwrap();
    let checkpoint = resumed.checkpoint.unwrap();
    assert_eq!(checkpoint.id, id);
    assert_eq!(
        checkpoint.next,
        ["finish the grammar", "run the fuzz tests"]
    );
    assert_eq!(
        (
            checkpoint.work.as_deref(),
            checkpoint.lease.as_deref(),
            checkpoint.agent.as_deref(),
            checkpoint.commit.as_deref(),
            checkpoint.room
        ),
        (
            Some("parser"),
            Some(lease.id.as_str()),
            Some("builder"),
            Some("abc123"),
            Some(room)
        )
    );
    let events: Vec<&str> = resumed.history.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(events, ["created", "claimed", "checkpointed", "released"]);
    // It goes on and finishes.
    let lease = claim("account:tester", &tester);
    db.write(|tx| {
        tasks::end(
            tx,
            NS,
            "parser",
            &Holder {
                account: "account:tester",
                lease: &lease.id,
                fence: lease.fence,
            },
            End::Complete,
            None,
            None,
            Timestamp::now(),
        )
    })
    .unwrap()
    .unwrap();
    // The room shows its open work, then none.
    let read = db.begin_read().unwrap();
    let entered = palace::enter(&read, NS, room, &palace::EnterOptions::default()).unwrap();
    assert!(entered.tasks.is_empty(), "completed: not open");
    assert_eq!(entered.checkpoint.unwrap().id, id, "about the room");
}

#[test]
fn a_room_lists_its_open_tasks_and_contradictions() {
    let db = Grafeno::in_memory().unwrap();
    let (room, a, b) = db
        .write(|tx| {
            let palace = palace::create_palace(tx, NS, "Grafeno", None)?.id;
            let room = palace::create_room(tx, NS, palace, NewRoom::new("Cache"))?.id;
            let locus = palace::create_locus(tx, NS, room, "design")?.id;
            let a = tx.create_node(NS, NewNode::new("Decision").text("The cache is per user"))?;
            let b = tx.create_node(NS, NewNode::new("Decision").text("The cache is shared"))?;
            palace::anchor(tx, NS, a, locus, None)?;
            palace::anchor(tx, NS, b, locus, None)?;
            tx.create_edge(NS, NewEdge::new(a, "contradicts", b))?;
            tasks::create(
                tx,
                NS,
                "lead",
                &NewTask {
                    key: "cache".into(),
                    title: "Settle the cache".into(),
                    room: Some(room),
                    ..NewTask::default()
                },
            )?;
            Ok((room, a, b))
        })
        .unwrap();
    let entered = palace::enter(
        &db.begin_read().unwrap(),
        NS,
        room,
        &palace::EnterOptions::default(),
    )
    .unwrap();
    assert_eq!(entered.tasks.len(), 1);
    assert_eq!(entered.conflicts.len(), 1);
    let (_, one, other) = entered.conflicts[0];
    assert_eq!(
        [one, other]
            .into_iter()
            .collect::<std::collections::HashSet<_>>(),
        [a, b].into_iter().collect()
    );
    // A task's room must be a room.
    assert!(
        db.write(|tx| tasks::create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: "x".into(),
                title: "x".into(),
                room: Some(a),
                ..NewTask::default()
            },
        ))
        .is_err()
    );
}

#[test]
fn known_versions_are_not_sent_again() {
    let db = Grafeno::in_memory().unwrap();
    let ids: Vec<NodeId> = (0..5)
        .map(|i| {
            db.write(|tx| {
                tx.create_node(
                    NS,
                    NewNode::new("Decision").text(format!("Decision number {i} about the release")),
                )
            })
            .unwrap()
        })
        .collect();
    let pack = |options: &ContextOptions| {
        let read = db.begin_read().unwrap();
        let nodes = ids
            .iter()
            .map(|id| (read.node(NS, *id).unwrap().unwrap(), 1.0))
            .collect();
        context_of(&read, NS, nodes, options).unwrap()
    };
    let mut options = ContextOptions::with_budget(2_000);
    options.versions = true;
    let first = pack(&options);
    assert_eq!(first.items.len(), 5);
    assert!(first.items.iter().all(|item| item.v == Some(1)));
    let cursor = db.begin_read().unwrap().changes(NS, 0, 0).unwrap().last;
    // Holding all five: nothing sent, all named as known.
    options.known = ids.iter().map(|id| (*id, 1)).collect::<HashMap<_, _>>();
    options.known_cursor = Some(cursor);
    // Without the cursor nothing is taken as held.
    let mut blind = options.clone();
    blind.known_cursor = None;
    assert_eq!(pack(&blind).items.len(), 5);
    let again = pack(&options);
    assert!(again.items.is_empty());
    assert_eq!(again.known.len(), 5);
    assert!(again.tokens < first.tokens);
    // One replaced by a new version, one changed in place: both sent.
    let newer = db
        .write(|tx| {
            grafeno_memory::collab::knowledge::supersede(
                tx,
                NS,
                "a",
                ids[0],
                Some(1),
                grafeno_memory::collab::knowledge::Change::Supersession,
                &grafeno_memory::collab::knowledge::Replacement {
                    text: "Decision number 0, revised".into(),
                    ..Default::default()
                },
                None,
                &[],
                Timestamp::now(),
            )
        })
        .unwrap()
        .unwrap()
        .new;
    db.write(|tx| tx.set_text(NS, ids[1], "Decision number 1, edited in place"))
        .unwrap();
    let after = pack(&options);
    let sent: Vec<NodeId> = after.items.iter().map(|item| item.node).collect();
    assert_eq!(
        sent,
        [ids[0], ids[1]],
        "the replaced one says what replaced it"
    );
    assert_eq!(after.items[0].superseded_by, [newer]);
    assert_eq!(after.known.len(), 3);
}

#[test]
fn maintenance_leaves_coordination_state_alone() {
    let db = Grafeno::in_memory().unwrap();
    let (plain, a, b) = db
        .write(|tx| {
            let plain = tx.create_node(NS, NewNode::new("Note").text("An old note"))?;
            let a = tx.create_node(NS, NewNode::new("Decision").text("Use A"))?;
            let b = tx.create_node(NS, NewNode::new("Decision").text("Use B"))?;
            tx.create_edge(NS, NewEdge::new(a, "contradicts", b))?;
            tasks::create(
                tx,
                NS,
                "lead",
                &NewTask {
                    key: "t".into(),
                    title: "Do t".into(),
                    ..NewTask::default()
                },
            )?;
            Ok((plain, a, b))
        })
        .unwrap();
    let older = save(&db, "Work", "First", None);
    let latest = save(&db, "Work", "Second", None);
    let read = db.begin_read().unwrap();
    // Everything is weak at this threshold: only what is not coordination
    // state is proposed.
    let weak: Vec<NodeId> = weak_memories(
        &read,
        NS,
        &DecayOptions {
            threshold: 10.0,
            limit: 1_000,
            ..DecayOptions::default()
        },
    )
    .unwrap()
    .into_iter()
    .map(|weak| weak.node.id)
    .collect();
    assert!(weak.contains(&plain));
    assert!(weak.contains(&older), "an older checkpoint is not in use");
    for kept in [latest, a, b] {
        assert!(!weak.contains(&kept), "{kept} is coordination state");
    }
    let task = tasks::get(&read, NS, "t").unwrap().unwrap();
    assert!(!weak.contains(&task.node), "the task's record");
}
