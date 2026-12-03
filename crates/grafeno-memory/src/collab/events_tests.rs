use grafeno::{Grafeno, NewNode, Retention, Timestamp};

use super::*;
use crate::collab::identity::{AgentSpec, register};
use crate::collab::knowledge::{self, Change as Kind, Replacement};
use crate::collab::tasks::{ClaimRequest, End, Holder, LeasePolicy, NewTask, claim, create, end};
use crate::palace::{self, NewRoom};

const NS: &str = "team";
const POLICY: LeasePolicy = LeasePolicy {
    default_secs: 60,
    min_secs: 1,
    max_secs: 3_600,
};

fn now() -> Timestamp {
    Timestamp::now()
}

fn session(db: &Grafeno, account: &str, id: &str) -> String {
    db.write(|tx| {
        register(
            tx,
            NS,
            account,
            None,
            &AgentSpec {
                agent_id: id.into(),
                ..AgentSpec::default()
            },
            16,
        )
    })
    .unwrap()
    .session
    .id
}

fn new_task(db: &Grafeno, key: &str) {
    db.write(|tx| {
        create(
            tx,
            NS,
            "lead",
            &NewTask {
                key: key.into(),
                title: format!("Do {key}"),
                ..NewTask::default()
            },
        )
    })
    .unwrap();
}

/// Claims and completes `key` as `account`.
fn work(db: &Grafeno, account: &str, session: &str, key: &str) {
    let done = db
        .write(|tx| {
            claim(
                tx,
                NS,
                account,
                key,
                &ClaimRequest {
                    session,
                    lease_secs: Some(60),
                    expected_version: None,
                },
                &POLICY,
                now(),
            )
        })
        .unwrap()
        .unwrap();
    let lease = done.task.lease.clone().unwrap();
    db.write(|tx| {
        end(
            tx,
            NS,
            key,
            &Holder {
                account,
                lease: &lease.id,
                fence: lease.fence,
            },
            End::Complete,
            None,
            None,
            now(),
        )
    })
    .unwrap()
    .unwrap();
}

fn kinds_of(synced: &Synced) -> Vec<&str> {
    synced.items.iter().map(|item| item.kind.as_str()).collect()
}

fn sync_from(db: &Grafeno, since: u64, filter: &Filter) -> Synced {
    sync(&db.begin_read().unwrap(), NS, since, filter, 100, now()).unwrap()
}

#[test]
fn transitions_put_their_events_on_the_change_log_in_order() {
    let db = Grafeno::in_memory().unwrap();
    let builder = session(&db, "account:builder", "builder");
    new_task(&db, "parse");
    work(&db, "account:builder", &builder, "parse");
    let all = sync_from(&db, 0, &Filter::default());
    assert_eq!(
        kinds_of(&all),
        [
            "agent.registered",
            "task.created",
            "task.claimed",
            "task.completed"
        ]
    );
    let claimed = &all.items[2];
    assert_eq!(
        (claimed.key.as_deref(), claimed.agent.as_deref(), claimed.v),
        (Some("parse"), Some("builder"), Some(2))
    );
    assert!(!all.more && !all.gap);
    // Nothing new: the same cursor and nothing.
    let again = sync_from(&db, all.cursor, &Filter::default());
    assert_eq!((again.cursor, again.items.len()), (all.cursor, 0));
    // Ordinary writes carry no event: left out unless asked for.
    db.write(|tx| tx.create_node(NS, NewNode::new("Note").text("hello")))
        .unwrap();
    let after = sync_from(&db, all.cursor, &Filter::default());
    assert!(after.items.is_empty());
    assert!(after.cursor > all.cursor, "the cursor moves past them");
    let with_changes = sync_from(
        &db,
        all.cursor,
        &Filter {
            changes: true,
            ..Filter::default()
        },
    );
    assert_eq!(kinds_of(&with_changes), ["change"]);
    assert_eq!(with_changes.items[0].op, Some(ChangeOp::Created));
}

#[test]
fn a_reconnecting_reader_gets_exactly_what_it_missed() {
    let db = Grafeno::in_memory().unwrap();
    let builder = session(&db, "account:builder", "builder");
    let tester = session(&db, "account:tester", "tester");
    for key in ["a", "b", "c"] {
        new_task(&db, key);
    }
    // The tester reads, keeps its cursor, and goes away.
    let seen = sync_from(&db, 0, &Filter::default());
    db.write(|tx| set_cursor(tx, NS, "account:tester", "main", seen.cursor, now()))
        .unwrap();
    work(&db, "account:builder", &builder, "a");
    work(&db, "account:builder", &builder, "b");
    // Back, with the cursor kept on the server, a page at a time.
    let kept = cursor(&db.begin_read().unwrap(), NS, "account:tester", "main").unwrap();
    assert_eq!(kept, seen.cursor);
    let mut got = Vec::new();
    let mut at = kept;
    loop {
        let page = sync(
            &db.begin_read().unwrap(),
            NS,
            at,
            &Filter::default(),
            1,
            now(),
        )
        .unwrap();
        got.extend(page.items.iter().map(|i| (i.kind.clone(), i.key.clone())));
        at = page.cursor;
        if !page.more {
            break;
        }
    }
    let expected: Vec<(String, Option<String>)> = [
        ("task.claimed", "a"),
        ("task.completed", "a"),
        ("task.claimed", "b"),
        ("task.completed", "b"),
    ]
    .iter()
    .map(|(k, t)| (k.to_string(), Some(t.to_string())))
    .collect();
    assert_eq!(got, expected, "exactly what it missed, in order, once");
    let _ = tester;
}

#[test]
fn filters_by_type_task_entity_and_room() {
    let db = Grafeno::in_memory().unwrap();
    let builder = session(&db, "account:builder", "builder");
    new_task(&db, "a");
    new_task(&db, "b");
    work(&db, "account:builder", &builder, "b");
    let (old, locus, room) = db
        .write(|tx| {
            let old = tx.create_node(NS, NewNode::new("Decision").text("Port 80"))?;
            let palace = palace::create_palace(tx, NS, "Grafeno", None)?.id;
            let room = palace::create_room(tx, NS, palace, NewRoom::new("Net"))?.id;
            let locus = palace::create_locus(tx, NS, room, "ports")?.id;
            palace::anchor(tx, NS, old, locus, None)?;
            Ok((old, locus, room))
        })
        .unwrap();
    let elsewhere = db
        .write(|tx| tx.create_node(NS, NewNode::new("Decision").text("Use TLS")))
        .unwrap();
    let new = db
        .write(|tx| {
            knowledge::supersede(
                tx,
                NS,
                "account:builder",
                old,
                Some(1),
                Kind::Correction,
                &Replacement {
                    text: "Port 443".into(),
                    ..Replacement::default()
                },
                None,
                &[],
                now(),
            )
        })
        .unwrap()
        .unwrap()
        .new;
    db.write(|tx| knowledge::contradict(tx, NS, "x", elsewhere, new, None, &[], now()))
        .unwrap();
    let _ = locus;

    let types = |types: &[&str]| Filter {
        types: types.iter().map(|t| t.to_string()).collect(),
        ..Filter::default()
    };
    assert_eq!(
        kinds_of(&sync_from(&db, 0, &types(&["knowledge"]))),
        ["knowledge.corrected", "knowledge.contradicted"]
    );
    assert_eq!(
        kinds_of(&sync_from(&db, 0, &types(&["task.completed", "agent."]))),
        ["agent.registered", "task.completed"]
    );
    let of_b = sync_from(
        &db,
        0,
        &Filter {
            task: Some("b".into()),
            ..Filter::default()
        },
    );
    assert_eq!(
        kinds_of(&of_b),
        ["task.created", "task.claimed", "task.completed"]
    );
    // The version replaced is named by the new one's event.
    let of_old = sync_from(
        &db,
        0,
        &Filter {
            entity: Some(old.as_u128()),
            ..Filter::default()
        },
    );
    assert_eq!(kinds_of(&of_old), ["knowledge.corrected"]);
    assert_eq!(of_old.items[0].id, new.to_string());
    // In the room: the new version (anchored where the old one was) and
    // the contradiction (one end is there).
    let in_room = sync_from(
        &db,
        0,
        &Filter {
            room: Some(room),
            ..Filter::default()
        },
    );
    assert_eq!(
        kinds_of(&in_room),
        ["knowledge.corrected", "knowledge.contradicted"]
    );
}

#[test]
fn a_reader_behind_the_window_gets_a_snapshot_instead() {
    let db = Grafeno::in_memory().unwrap();
    db.set_change_retention(Retention {
        enabled: true,
        max_entries: 4,
        max_age_secs: 0,
    });
    let builder = session(&db, "account:builder", "builder");
    for key in ["a", "b", "c", "d"] {
        new_task(&db, key);
    }
    work(&db, "account:builder", &builder, "a");
    let synced = sync_from(&db, 1, &Filter::default());
    assert!(synced.gap);
    let read = db.begin_read().unwrap();
    assert_eq!(synced.cursor, read.changes(NS, 0, 1).unwrap().last);
    let open: Vec<&str> = synced
        .snapshot
        .as_ref()
        .unwrap()
        .tasks
        .iter()
        .map(|t| t.key.as_str())
        .collect();
    assert_eq!(open, ["b", "c", "d"], "what is open now; a is done");
    // From the new cursor, the log again.
    assert!(!sync_from(&db, synced.cursor, &Filter::default()).gap);
}

#[test]
fn several_events_on_one_entry_are_not_split_across_pages() {
    let db = Grafeno::in_memory().unwrap();
    new_task(&db, "a");
    new_task(&db, "b");
    // One transaction, two transitions of one record: one entry, two events.
    let node = db
        .write(|tx| tx.create_node(NS, NewNode::new("Note").text("x")))
        .unwrap();
    db.write(|tx| {
        tx.annotate_node(NS, node, grafeno::ChangeEvent::new("note.one"))?;
        tx.annotate_node(NS, node, grafeno::ChangeEvent::new("note.two"))
    })
    .unwrap();
    let first = sync(
        &db.begin_read().unwrap(),
        NS,
        0,
        &Filter::default(),
        2,
        now(),
    )
    .unwrap();
    assert_eq!(kinds_of(&first), ["task.created", "task.created"]);
    assert!(first.more);
    let rest = sync(
        &db.begin_read().unwrap(),
        NS,
        first.cursor,
        &Filter::default(),
        1,
        now(),
    )
    .unwrap();
    assert_eq!(kinds_of(&rest), ["note.one", "note.two"]);
}
