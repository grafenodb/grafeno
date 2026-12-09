//! Reconsolidation (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase 1).

use grafeno::{Grafeno, NewEdge, NewNode, NodeId, Timestamp};
use grafeno_memory::archive;
use grafeno_memory::engram::{
    Change, Dynamics, NewEngram, after_fact, create_engram, engrams_of, reconsolidate,
    reconsolidate_stale, stale_engrams,
};

const NS: &str = "reconsolidation";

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

fn state(db: &Grafeno, members: &[NodeId]) -> grafeno::HyperEdgeId {
    db.write(|tx| {
        create_engram(
            tx,
            NS,
            NewEngram::stated(members.to_vec()),
            Timestamp::now(),
            &Dynamics::default(),
        )
    })
    .unwrap()
    .engram
    .id
}

fn engrams(db: &Grafeno, node: NodeId) -> Vec<grafeno_memory::engram::Engram> {
    let read = db.begin_read().unwrap();
    engrams_of(&read, NS, node, Timestamp::now(), &Dynamics::default()).unwrap()
}

#[test]
fn a_replaced_member_gives_its_place_to_the_newer_memory() {
    let (db, ids) = setup(4);
    let (old, newer) = (ids[0], ids[3]);
    let engram = state(&db, &[old, ids[1], ids[2]]);
    let changed = db
        .write(|tx| {
            let fact = NewEdge::new(newer, "supersedes", old);
            let changed = after_fact(tx, NS, &fact, Timestamp::now())?;
            tx.create_edge(NS, fact)?;
            Ok(changed)
        })
        .unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].change, Change::Replaced { by: newer });
    assert!(engrams(&db, old).is_empty());
    let now = engrams(&db, newer);
    assert_eq!(now[0].id, engram);
    let mut expected = vec![ids[1], ids[2], newer];
    expected.sort();
    assert_eq!(now[0].members, expected);
    assert_eq!(now[0].strength, 0.5);
    // Other facts change nothing.
    let other = db
        .write(|tx| {
            after_fact(
                tx,
                NS,
                &NewEdge::new(ids[1], "about", ids[2]),
                Timestamp::now(),
            )
        })
        .unwrap();
    assert!(other.is_empty());
}

#[test]
fn an_obsolete_member_leaves_and_a_wrong_one_weakens_the_group() {
    let (db, ids) = setup(4);
    let three = state(&db, &[ids[0], ids[1], ids[2]]);
    let pair = state(&db, &[ids[0], ids[3]]);
    db.write(|tx| reconsolidate(tx, NS, ids[0], Change::Obsolete, Timestamp::now()))
        .unwrap();
    let left = engrams(&db, ids[1]);
    assert_eq!(left[0].id, three);
    assert_eq!(left[0].members.len(), 2);
    assert_eq!(left[0].strength, 0.5);
    // The pair lost a member and went.
    assert!(engrams(&db, ids[3]).is_empty());
    let _ = pair;

    db.write(|tx| reconsolidate(tx, NS, ids[1], Change::Wrong, Timestamp::now()))
        .unwrap();
    assert!(
        engrams(&db, ids[2]).is_empty(),
        "a group of one is no group"
    );
    let (db, ids) = setup(4);
    state(&db, &[ids[0], ids[1], ids[2]]);
    db.write(|tx| reconsolidate(tx, NS, ids[0], Change::Wrong, Timestamp::now()))
        .unwrap();
    let weaker = engrams(&db, ids[1]);
    assert!((weaker[0].strength - 0.25).abs() < 1e-6);
}

#[test]
fn changes_made_elsewhere_are_found_and_reconsolidated() {
    let (db, ids) = setup(5);
    state(&db, &[ids[0], ids[1], ids[2]]);
    state(&db, &[ids[3], ids[4]]);
    db.write(|tx| {
        // Neither goes through a tool that reconsolidates.
        archive(tx, NS, &[ids[0]])?;
        tx.create_edge(NS, NewEdge::new(ids[2], "supersedes", ids[3]))?;
        Ok(())
    })
    .unwrap();
    let read = db.begin_read().unwrap();
    let stale = stale_engrams(&read, NS, Timestamp::now(), 100).unwrap();
    drop(read);
    assert_eq!(stale.len(), 2, "{stale:?}");
    db.write(|tx| reconsolidate_stale(tx, NS, &stale, Timestamp::now()))
        .unwrap();
    let read = db.begin_read().unwrap();
    assert!(
        stale_engrams(&read, NS, Timestamp::now(), 100)
            .unwrap()
            .is_empty()
    );
    drop(read);
    let of = engrams(&db, ids[2]);
    assert_eq!(of.len(), 2);
    assert!(of.iter().any(|e| e.members == vec![ids[1], ids[2]]));
    assert!(of.iter().any(|e| e.members == {
        let mut m = vec![ids[2], ids[4]];
        m.sort();
        m
    }));
}

#[test]
fn learning_counts_a_replaced_memory_as_the_one_that_replaced_it() {
    use grafeno_memory::engram::{LearnOptions, learn};
    let (db, ids) = setup(3);
    let (old, newer, other) = (ids[0], ids[1], ids[2]);
    db.write(|tx| tx.create_edge(NS, NewEdge::new(newer, "supersedes", old)))
        .unwrap();
    let options = LearnOptions {
        form_after: 1,
        ..LearnOptions::default()
    };
    let learned = db
        .write(|tx| learn(tx, NS, &[old, other], Timestamp::now(), &options))
        .unwrap();
    assert_eq!(learned.formed.len(), 1, "{learned:?}");
    assert!(
        engrams(&db, old).is_empty(),
        "the replaced memory joins nothing"
    );
    let formed = engrams(&db, newer);
    assert_eq!(formed.len(), 1);
    assert_eq!(formed[0].members, {
        let mut both = vec![newer, other];
        both.sort();
        both
    });
}

#[test]
fn a_context_leaves_out_facts_about_archived_memories() {
    use grafeno_memory::{ContextOptions, context_of};
    let db = Grafeno::in_memory().unwrap();
    let (service, policy, owner) = db
        .write(|tx| {
            let service =
                tx.create_node(NS, NewNode::new("Memory").prop("name", "Billing service"))?;
            let policy = tx.create_node(NS, NewNode::new("Fact").prop("name", "Retry policy"))?;
            let owner = tx.create_node(NS, NewNode::new("Person").prop("name", "Maya"))?;
            tx.create_edge(NS, NewEdge::new(policy, "governs", service))?;
            tx.create_edge(NS, NewEdge::new(owner, "owns", service))?;
            Ok((service, policy, owner))
        })
        .unwrap();
    db.write(|tx| archive(tx, NS, &[policy])).unwrap();
    let read = db.begin_read().unwrap();
    let nodes = vec![(read.node(NS, service).unwrap().unwrap(), 1.0)];
    let packed = context_of(&read, NS, nodes, &ContextOptions::with_budget(500)).unwrap();
    assert!(
        packed.rendered.contains("Maya owns Billing service"),
        "{}",
        packed.rendered
    );
    assert!(
        !packed.rendered.contains("Retry policy"),
        "{}",
        packed.rendered
    );
    let _ = owner;
}

#[test]
fn a_new_version_or_a_settled_contradiction_reconsolidates_engrams() {
    use grafeno_memory::collab::knowledge::{
        Change as Version, Outcome, Replacement, contradict, resolve, supersede,
    };
    let (db, ids) = setup(5);
    let engram = state(&db, &[ids[0], ids[1], ids[2], ids[3]]);
    let now = Timestamp::now();
    // A new version of ids[0] takes its place.
    let newer = db
        .write(|tx| {
            supersede(
                tx,
                NS,
                "designer",
                ids[0],
                None,
                Version::Supersession,
                &Replacement {
                    text: "memory 0, revised".into(),
                    ..Default::default()
                },
                None,
                &[],
                now,
            )
        })
        .unwrap()
        .unwrap()
        .new;
    let members = |db: &Grafeno| {
        let read = db.begin_read().unwrap();
        let edge = read.hyperedge(NS, engram).unwrap().unwrap();
        let mut members: Vec<NodeId> = edge.participants.iter().map(|p| p.node).collect();
        members.sort();
        members
    };
    assert!(members(&db).contains(&newer));
    assert!(!members(&db).contains(&ids[0]));
    // ids[4] contradicts ids[1] and wins: ids[1] is archived and leaves.
    db.write(|tx| {
        let (fact, _) = contradict(tx, NS, "reviewer", ids[4], ids[1], Some("wrong"), &[], now)?;
        resolve(tx, NS, "lead", fact, Outcome::First, None, &[], now)
    })
    .unwrap();
    assert!(!members(&db).contains(&ids[1]));
    assert!(members(&db).contains(&ids[2]));
}
