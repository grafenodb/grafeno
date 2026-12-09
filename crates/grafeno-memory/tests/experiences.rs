//! Experience consolidation (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase 3).

use grafeno::{Grafeno, NewNode, NodeId, Timestamp};
use grafeno_memory::engram::{
    Dynamics, EXPERIENCE_STRENGTH, Origin, TASK_ROLE, consolidate_experience, engrams_of,
    forget_task, use_in_task,
};

const NS: &str = "experiences";

fn setup(count: usize) -> (Grafeno, Vec<NodeId>) {
    let db = Grafeno::in_memory().unwrap();
    let ids = db
        .write(|tx| {
            (0..count)
                .map(|i| tx.create_node(NS, NewNode::new("Memory").text(format!("memory {i}"))))
                .collect()
        })
        .unwrap();
    (db, ids)
}

#[test]
fn what_a_checked_task_used_becomes_an_experience() {
    let (db, ids) = setup(4);
    let checkpoint = db
        .write(|tx| tx.create_node(NS, NewNode::new("Checkpoint").text("done")))
        .unwrap();
    let now = Timestamp::now();
    db.write(|tx| {
        use_in_task(tx, NS, "Fix the  Orion outage", &[ids[0], ids[1]], now)?;
        use_in_task(tx, NS, "fix the orion outage", &[ids[1], ids[2]], now)?;
        // Another task's uses stay apart.
        use_in_task(tx, NS, "something else", &[ids[3], ids[0]], now)
    })
    .unwrap();
    let written = db
        .write(|tx| {
            consolidate_experience(
                tx,
                NS,
                "fix the orion outage",
                &[],
                Some(checkpoint),
                now,
                &Dynamics::default(),
            )
        })
        .unwrap()
        .expect("an experience");
    assert!(written.created);
    assert_eq!(written.engram.origin, Origin::Experience);
    assert_eq!(written.engram.members, vec![ids[0], ids[1], ids[2]]);
    assert_eq!(written.engram.strength, EXPERIENCE_STRENGTH);
    assert_eq!(
        written.engram.reason.as_deref(),
        Some("fix the orion outage")
    );
    let read = db.begin_read().unwrap();
    let edge = read.hyperedge(NS, written.engram.id).unwrap().unwrap();
    assert!(
        edge.participants
            .iter()
            .any(|p| p.node == checkpoint && p.role.as_deref() == Some(TASK_ROLE))
    );
    // The checkpoint is not a member: it has no engrams of its own.
    assert!(
        engrams_of(&read, NS, checkpoint, now, &Dynamics::default())
            .unwrap()
            .is_empty()
    );
    drop(read);
    // The task's uses were consumed; the other task's were not.
    let again = db
        .write(|tx| {
            consolidate_experience(
                tx,
                NS,
                "fix the orion outage",
                &[],
                None,
                now,
                &Dynamics::default(),
            )
        })
        .unwrap();
    assert!(again.is_none());
    assert_eq!(
        db.write(|tx| forget_task(tx, NS, "something else"))
            .unwrap(),
        2
    );
}

#[test]
fn a_task_with_fewer_than_two_memories_forms_nothing_and_members_can_be_given() {
    let (db, ids) = setup(3);
    let now = Timestamp::now();
    db.write(|tx| use_in_task(tx, NS, "small", &[ids[0]], now))
        .unwrap();
    let none = db
        .write(|tx| consolidate_experience(tx, NS, "small", &[], None, now, &Dynamics::default()))
        .unwrap();
    assert!(none.is_none());
    let given = db
        .write(|tx| {
            consolidate_experience(
                tx,
                NS,
                "given",
                &[ids[1], ids[2]],
                None,
                now,
                &Dynamics::default(),
            )
        })
        .unwrap()
        .expect("members given");
    assert_eq!(given.engram.members, vec![ids[1], ids[2]]);
}

#[test]
fn a_checked_task_with_the_members_of_a_stated_engram_makes_it_an_experience() {
    use grafeno_memory::engram::{FORMER_REASON, NewEngram, TASKS, create_engram};
    let (db, ids) = setup(3);
    let now = Timestamp::now();
    let stated = db
        .write(|tx| {
            create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[0], ids[1]]).reason("they go together"),
                now,
                &Dynamics::default(),
            )
        })
        .unwrap()
        .engram
        .id;
    db.write(|tx| use_in_task(tx, NS, "add replay guard", &[ids[0], ids[1]], now))
        .unwrap();
    let written = db
        .write(|tx| {
            consolidate_experience(
                tx,
                NS,
                "add replay guard",
                &[],
                None,
                now,
                &Dynamics::default(),
            )
        })
        .unwrap()
        .unwrap();
    assert!(!written.created);
    assert_eq!(written.engram.id, stated);
    assert_eq!(written.engram.origin, Origin::Experience);
    let read = db.begin_read().unwrap();
    let edge = read.hyperedge(NS, stated).unwrap().unwrap();
    assert_eq!(edge.props["origin"], "experience");
    assert_eq!(edge.props["reason"], "add replay guard");
    assert_eq!(edge.props[FORMER_REASON], "they go together");
    assert_eq!(edge.props[TASKS], serde_json::json!(["add replay guard"]));
    assert!(edge.props["strength"].as_f64().unwrap() >= f64::from(EXPERIENCE_STRENGTH) - 1e-6);
}
