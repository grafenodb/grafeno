//! Engrams (`docs/roadmap/ENGRAMS.md`, phase 1): the model, strength, stated
//! engrams, completion from part of them, and clearing the weak ones.

use grafeno::{Grafeno, NewHyperEdge, NewNode, NodeId, OnHyperEdges, Timestamp};
use grafeno_memory::archive;
use grafeno_memory::engram::{
    CompleteOptions, Dynamics, ENGRAM, MEMBER, NewEngram, Origin, STATED_STRENGTH, WeakOptions,
    Weakness, activate, complete, create_engram, dissolve, engrams_of, weak_engrams,
};

const NS: &str = "engrams";
const DAY: i64 = 86_400_000_000;

fn at(days: i64) -> Timestamp {
    Timestamp::from_micros(1_800_000_000_000_000 + days * DAY)
}

fn nodes(db: &Grafeno, count: usize) -> Vec<NodeId> {
    db.write(|tx| {
        (0..count)
            .map(|i| tx.create_node(NS, NewNode::new("Memory").text(format!("memory {i}"))))
            .collect()
    })
    .unwrap()
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

#[test]
fn strength_halves_each_half_life_and_activation_moves_it_toward_one() {
    let dynamics = Dynamics::default();
    assert!(close(dynamics.effective(0.8, at(0), at(0)), 0.8));
    assert!(close(dynamics.effective(0.8, at(0), at(30)), 0.4));
    assert!(close(dynamics.effective(0.8, at(0), at(60)), 0.2));
    // A read before the last activation does not make it stronger.
    assert!(close(dynamics.effective(0.8, at(10), at(0)), 0.8));
    assert!(close(dynamics.reinforced(0.5), 0.6));
    let mut strength = 0.0;
    for _ in 0..100 {
        strength = dynamics.reinforced(strength);
    }
    assert!(strength <= 1.0 && strength > 0.99);
}

#[test]
fn a_stated_engram_is_found_from_each_member() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 4);
    let dynamics = Dynamics::default();
    let written = db
        .write(|tx| {
            create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[2], ids[0], ids[1], ids[0]]).reason("one incident"),
                at(0),
                &dynamics,
            )
        })
        .unwrap();
    assert!(written.created);
    let mut members = vec![ids[0], ids[1], ids[2]];
    members.sort();
    assert_eq!(written.engram.members, members);
    assert!(close(written.engram.strength, STATED_STRENGTH));
    assert_eq!(written.engram.activations, 1);
    assert_eq!(written.engram.origin, Origin::Stated);
    assert_eq!(written.engram.reason.as_deref(), Some("one incident"));

    let read = db.begin_read().unwrap();
    for &member in &ids[..3] {
        let found = engrams_of(&read, NS, member, at(0), &dynamics).unwrap();
        assert_eq!(found, vec![written.engram.clone()]);
    }
    assert!(
        engrams_of(&read, NS, ids[3], at(0), &dynamics)
            .unwrap()
            .is_empty()
    );
    // An ordinary hyperedge, readable with GQ and the hyperedge API.
    let edge = read.hyperedge(NS, written.engram.id).unwrap().unwrap();
    assert_eq!(edge.label, ENGRAM);
    assert!(
        edge.participants
            .iter()
            .all(|p| p.role.as_deref() == Some(MEMBER))
    );
}

#[test]
fn stating_the_same_members_again_activates_the_engram() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 3);
    let dynamics = Dynamics::default();
    let first = db
        .write(|tx| create_engram(tx, NS, NewEngram::stated(ids.clone()), at(0), &dynamics))
        .unwrap();
    let again = db
        .write(|tx| {
            create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[2], ids[1], ids[0]]),
                at(0),
                &dynamics,
            )
        })
        .unwrap();
    assert!(!again.created);
    assert_eq!(again.engram.id, first.engram.id);
    assert_eq!(again.engram.activations, 2);
    assert!(close(again.engram.strength, 0.6));

    // A month later the strength has halved before the activation adds to it.
    let later = db
        .write(|tx| activate(tx, NS, first.engram.id, at(30), &dynamics))
        .unwrap();
    assert!(close(later.strength, 0.3 + 0.2 * 0.7));
    assert_eq!(later.activations, 3);
    let read = db.begin_read().unwrap();
    let stored = engrams_of(&read, NS, ids[0], at(30), &dynamics).unwrap();
    assert_eq!(stored, vec![later]);

    // A subset is another engram.
    let subset = db
        .write(|tx| {
            create_engram(
                tx,
                NS,
                NewEngram::stated(ids[..2].to_vec()),
                at(30),
                &dynamics,
            )
        })
        .unwrap();
    assert!(subset.created);
}

#[test]
fn invalid_engrams_are_refused() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 2);
    let dynamics = Dynamics::default();
    for new in [
        NewEngram::stated(vec![ids[0]]),
        NewEngram::stated(vec![ids[0], ids[0]]),
        NewEngram::stated(ids.clone()).strength(1.5),
        NewEngram::stated(ids.clone()).strength(-0.1),
        NewEngram::stated(vec![ids[0], NodeId::new()]),
    ] {
        assert!(
            db.write(|tx| create_engram(tx, NS, new.clone(), at(0), &dynamics))
                .is_err()
        );
    }
    // Activating something that is not an engram fails too.
    let other = db
        .write(|tx| tx.create_hyperedge(NS, NewHyperEdge::new("event").node(ids[0]).node(ids[1])))
        .unwrap();
    assert!(
        db.write(|tx| activate(tx, NS, other, at(0), &dynamics))
            .is_err()
    );
}

#[test]
fn engrams_of_a_node_come_strongest_first_after_decay() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 3);
    let dynamics = Dynamics::default();
    let (old, new) = db
        .write(|tx| {
            let old = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[0], ids[1]]).strength(0.9),
                at(0),
                &dynamics,
            )?;
            let new = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[0], ids[2]]).strength(0.5),
                at(60),
                &dynamics,
            )?;
            Ok((old.engram.id, new.engram.id))
        })
        .unwrap();
    let read = db.begin_read().unwrap();
    // On day 0 the old one is stronger; by day 60 it decayed to 0.225.
    let order = |day| -> Vec<_> {
        engrams_of(&read, NS, ids[0], at(day), &dynamics)
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect()
    };
    assert_eq!(order(60), vec![new, old]);
    let found = engrams_of(&read, NS, ids[0], at(60), &dynamics).unwrap();
    assert!(close(found[1].effective, 0.225));
}

#[test]
fn completion_ranks_by_cue_nodes_held_times_strength() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 6);
    let (a, b, c, d, e, f) = (ids[0], ids[1], ids[2], ids[3], ids[4], ids[5]);
    let dynamics = Dynamics::default();
    db.write(|tx| {
        create_engram(
            tx,
            NS,
            NewEngram::stated(vec![a, b, c]).strength(0.5),
            at(0),
            &dynamics,
        )?;
        create_engram(
            tx,
            NS,
            NewEngram::stated(vec![a, d]).strength(0.9),
            at(0),
            &dynamics,
        )?;
        create_engram(
            tx,
            NS,
            NewEngram::stated(vec![b, e]).strength(0.1),
            at(0),
            &dynamics,
        )?;
        create_engram(
            tx,
            NS,
            NewEngram::stated(vec![c, f]).strength(1.0),
            at(0),
            &dynamics,
        )?;
        Ok(())
    })
    .unwrap();
    let read = db.begin_read().unwrap();
    let options = CompleteOptions {
        now: at(0),
        ..CompleteOptions::default()
    };
    let got = complete(&read, NS, &[a, b], &options).unwrap();
    let nodes: Vec<NodeId> = got.iter().map(|c| c.node).collect();
    // c: two cue nodes × 0.5; d: one × 0.9; e: one × 0.1. f shares no
    // engram with the cue, and cue nodes are not returned.
    assert_eq!(nodes, vec![c, d, e]);
    assert!(close(got[0].score, 1.0));
    assert!(close(got[1].score, 0.9));

    let strong = CompleteOptions {
        min_strength: 0.3,
        limit: 1,
        ..options.clone()
    };
    let got = complete(&read, NS, &[a, b], &strong).unwrap();
    assert_eq!(got.iter().map(|c| c.node).collect::<Vec<_>>(), vec![c]);

    // An archived member is not brought back.
    drop(read);
    db.write(|tx| archive(tx, NS, &[c])).unwrap();
    let read = db.begin_read().unwrap();
    let got = complete(&read, NS, &[a, b], &options).unwrap();
    assert_eq!(got.iter().map(|c| c.node).collect::<Vec<_>>(), vec![d, e]);
}

#[test]
fn weak_engrams_are_proposed_and_dissolved_on_request() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 5);
    let dynamics = Dynamics::default();
    let (faded, few, strong, event) = db
        .write(|tx| {
            let faded = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[0], ids[1]]).strength(0.2),
                at(0),
                &dynamics,
            )?;
            let few = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[2], ids[3]]).strength(0.9),
                at(100),
                &dynamics,
            )?;
            let strong = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[0], ids[4]]).strength(0.9),
                at(100),
                &dynamics,
            )?;
            let event =
                tx.create_hyperedge(NS, NewHyperEdge::new("event").node(ids[0]).node(ids[1]))?;
            archive(tx, NS, &[ids[3]])?;
            Ok((faded.engram.id, few.engram.id, strong.engram.id, event))
        })
        .unwrap();
    let read = db.begin_read().unwrap();
    let options = WeakOptions {
        now: at(100),
        ..WeakOptions::default()
    };
    let weak = weak_engrams(&read, NS, &options).unwrap();
    let found: Vec<_> = weak.iter().map(|w| (w.engram.id, w.weakness)).collect();
    // 0.2 decayed over 100 days is about 0.02.
    assert_eq!(
        found,
        vec![(faded, Weakness::Faded), (few, Weakness::FewMembers)]
    );
    drop(read);

    // Nothing was deleted; dissolve deletes engrams only.
    let dissolved = db
        .write(|tx| dissolve(tx, NS, &[faded, few, event]))
        .unwrap();
    assert_eq!(dissolved, 2);
    let read = db.begin_read().unwrap();
    assert!(read.hyperedge(NS, faded).unwrap().is_none());
    assert!(read.hyperedge(NS, few).unwrap().is_none());
    assert!(read.hyperedge(NS, event).unwrap().is_some());
    assert!(read.hyperedge(NS, strong).unwrap().is_some());
}

#[test]
fn deleting_or_merging_members_keeps_engrams_consistent() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 5);
    let dynamics = Dynamics::default();
    let (three, two) = db
        .write(|tx| {
            let three = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[0], ids[1], ids[2]]),
                at(0),
                &dynamics,
            )?;
            let two = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[3], ids[4]]),
                at(0),
                &dynamics,
            )?;
            Ok((three.engram.id, two.engram.id))
        })
        .unwrap();
    // Forgetting a member detaches it; an engram left with one member goes.
    db.write(|tx| {
        tx.delete_node_with(NS, ids[2], OnHyperEdges::Detach)?;
        tx.delete_node_with(NS, ids[4], OnHyperEdges::Detach)
    })
    .unwrap();
    let read = db.begin_read().unwrap();
    let left = engrams_of(&read, NS, ids[0], at(0), &dynamics).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, three);
    let mut members = vec![ids[0], ids[1]];
    members.sort();
    assert_eq!(left[0].members, members);
    assert!(read.hyperedge(NS, two).unwrap().is_none());
    drop(read);

    // Merging one member into a node outside the engram moves the
    // participation to the kept node.
    db.write(|tx| tx.merge_nodes(NS, ids[3], ids[1])).unwrap();
    let read = db.begin_read().unwrap();
    let moved = engrams_of(&read, NS, ids[3], at(0), &dynamics).unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].id, three);
    assert!(moved[0].members.contains(&ids[0]) && moved[0].members.contains(&ids[3]));
}
