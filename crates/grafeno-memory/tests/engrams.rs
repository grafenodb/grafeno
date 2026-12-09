//! Engrams (`docs/roadmap/ENGRAMS.md`, phase 1): the model, strength, stated
//! engrams, completion from part of them, and clearing the weak ones.

use grafeno::{Grafeno, NewHyperEdge, NewNode, NodeId, OnHyperEdges, Timestamp};
use grafeno_memory::archive;
use grafeno_memory::engram::{
    CompleteOptions, Dynamics, ENGRAM, LearnOptions, MEMBER, NewEngram, Origin, PAIRS,
    STATED_STRENGTH, WeakOptions, Weakness, activate, complete, create_engram, dissolve,
    engrams_of, learn, overlapping_engrams, prune_pairs, weak_engrams,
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

/// The tests count in days with a 30-day half-life.
fn monthly() -> Dynamics {
    Dynamics {
        half_life_secs: 30.0 * 86_400.0,
        ..Dynamics::default()
    }
}

fn learning() -> LearnOptions {
    LearnOptions {
        dynamics: monthly(),
        ..LearnOptions::default()
    }
}

#[test]
fn the_defaults_are_those_phase_5_chose() {
    // docs/benchmarks.md, "Engrams, phase 5".
    let defaults = Dynamics::default();
    assert_eq!(defaults.half_life_secs, 90.0 * 86_400.0);
    assert_eq!(defaults.rate, 0.2);
    let learning = LearnOptions::default();
    assert_eq!((learning.window, learning.form_after), (8, 4));
    let min = grafeno_memory::EngramRecall::default().min_strength;
    assert_eq!(min, 0.3);
    // A stated engram and a freshly formed one are followed by recall.
    let formed = 1.0 - (1.0 - defaults.rate).powi(learning.form_after as i32);
    assert!(STATED_STRENGTH >= min && formed >= min);
}

#[test]
fn strength_halves_each_half_life_and_activation_moves_it_toward_one() {
    let dynamics = monthly();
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
    let dynamics = monthly();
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
    let dynamics = monthly();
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
    let dynamics = monthly();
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
    let dynamics = monthly();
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
    let dynamics = monthly();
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
    let dynamics = monthly();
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
        dynamics,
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
    let dynamics = monthly();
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

fn learn_at(
    db: &Grafeno,
    used: &[NodeId],
    day: i64,
    options: &LearnOptions,
) -> grafeno_memory::engram::Learned {
    db.write(|tx| learn(tx, NS, used, at(day), options))
        .unwrap()
}

#[test]
fn memories_used_together_often_enough_form_one_engram() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 4);
    let options = learning();
    let chain = [ids[0], ids[1], ids[2]];
    for day in 0..3 {
        let learned = learn_at(&db, &chain, day, &options);
        assert_eq!(learned.pairs, 3);
        assert!(learned.formed.is_empty());
    }
    // The fourth use forms it: one pair forms, the third member joins.
    let learned = learn_at(&db, &chain, 3, &options);
    assert_eq!(learned.formed.len(), 1);
    assert_eq!(learned.joined, learned.formed);
    let read = db.begin_read().unwrap();
    let found = engrams_of(&read, NS, ids[0], at(3), &options.dynamics).unwrap();
    assert_eq!(found.len(), 1);
    let mut members = chain.to_vec();
    members.sort();
    assert_eq!(found[0].members, members);
    assert_eq!(found[0].origin, Origin::Coactivation);
    assert!(found[0].strength > 0.59);
    drop(read);

    // The next use activates it instead of forming another.
    let learned = learn_at(&db, &chain, 4, &options);
    assert_eq!(learned.activated, vec![found[0].id]);
    assert!(learned.formed.is_empty() && learned.joined.is_empty());
    let read = db.begin_read().unwrap();
    let again = engrams_of(&read, NS, ids[0], at(4), &options.dynamics).unwrap();
    assert_eq!(again.len(), 1);
    assert!(again[0].strength > found[0].strength);
}

#[test]
fn a_memory_joins_an_engram_only_when_used_with_every_member() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 4);
    let options = LearnOptions {
        form_after: 2,
        ..learning()
    };
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    learn_at(&db, &[a, b], 0, &options);
    let formed = learn_at(&db, &[a, b], 1, &options).formed;
    assert_eq!(formed.len(), 1);
    // c is used with a only: a pair of its own, not a member of {a, b}.
    learn_at(&db, &[a, c], 2, &options);
    let learned = learn_at(&db, &[a, c], 3, &options);
    assert_eq!(learned.formed.len(), 1);
    assert!(learned.joined.is_empty());
    let read = db.begin_read().unwrap();
    let of_a = engrams_of(&read, NS, a, at(3), &options.dynamics).unwrap();
    assert_eq!(of_a.len(), 2);
    assert!(of_a.iter().all(|e| e.members.len() == 2));
}

#[test]
fn sets_too_large_or_too_small_and_old_pairs_do_not_count() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 4);
    let options = LearnOptions {
        window: 3,
        form_after: 2,
        ..learning()
    };
    assert!(learn_at(&db, &ids, 0, &options).skipped);
    assert!(learn_at(&db, &ids[..1], 0, &options).skipped);
    assert!(learn_at(&db, &[ids[0], ids[0]], 0, &options).skipped);
    let read = db.begin_read().unwrap();
    assert!(read.state_range(NS, PAIRS, "", 10).unwrap().is_empty());
    drop(read);

    // Two uses more than a half-life apart start over.
    learn_at(&db, &[ids[0], ids[1]], 0, &options);
    assert!(
        learn_at(&db, &[ids[0], ids[1]], 31, &options)
            .formed
            .is_empty()
    );
    assert_eq!(
        learn_at(&db, &[ids[0], ids[1]], 40, &options).formed.len(),
        1
    );

    // Archived memories are left out of a set.
    db.write(|tx| archive(tx, NS, &[ids[3]])).unwrap();
    assert!(learn_at(&db, &[ids[2], ids[3]], 41, &options).skipped);
}

#[test]
fn stale_pair_counts_are_pruned() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 4);
    let options = learning();
    learn_at(&db, &[ids[0], ids[1]], 0, &options);
    learn_at(&db, &[ids[2], ids[3]], 20, &options);
    let half_life = options.dynamics.half_life_secs;
    let (deleted, next) = db
        .write(|tx| prune_pairs(tx, NS, at(40), half_life, "", 100))
        .unwrap();
    assert_eq!((deleted, next), (1, None));
    let read = db.begin_read().unwrap();
    assert_eq!(read.state_range(NS, PAIRS, "", 10).unwrap().len(), 1);
    drop(read);
    // Page by page.
    learn_at(&db, &[ids[0], ids[1]], 0, &options);
    let (deleted, next) = db
        .write(|tx| prune_pairs(tx, NS, at(100), half_life, "", 1))
        .unwrap();
    assert_eq!(deleted, 1);
    let next = next.expect("another page");
    let (deleted, next) = db
        .write(|tx| prune_pairs(tx, NS, at(100), half_life, &next, 1))
        .unwrap();
    assert_eq!((deleted, next), (1, None));
}

#[test]
fn engrams_that_hold_mostly_the_same_members_are_reported() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 6);
    let dynamics = monthly();
    let (big, near, apart) = db
        .write(|tx| {
            let big = create_engram(
                tx,
                NS,
                NewEngram::stated(ids[..5].to_vec()),
                at(0),
                &dynamics,
            )?;
            let near = create_engram(
                tx,
                NS,
                NewEngram::stated(ids[..4].to_vec()),
                at(0),
                &dynamics,
            )?;
            let apart = create_engram(
                tx,
                NS,
                NewEngram::stated(vec![ids[4], ids[5]]),
                at(0),
                &dynamics,
            )?;
            Ok((big.engram.id, near.engram.id, apart.engram.id))
        })
        .unwrap();
    let read = db.begin_read().unwrap();
    let found = overlapping_engrams(&read, NS, at(0), &dynamics, 0.8, 10).unwrap();
    assert_eq!(found.len(), 1);
    let pair = [found[0].a.id, found[0].b.id];
    assert!(pair.contains(&big) && pair.contains(&near));
    assert!((found[0].overlap - 1.0).abs() < 1e-6);
    // {4, 5} shares one of two members with the big one: half.
    let loose = overlapping_engrams(&read, NS, at(0), &dynamics, 0.5, 10).unwrap();
    assert!(loose.iter().any(|o| o.a.id == apart || o.b.id == apart));
}

fn strength_of(db: &Grafeno, node: NodeId, day: i64) -> f32 {
    let read = db.begin_read().unwrap();
    engrams_of(&read, NS, node, at(day), &monthly()).unwrap()[0].strength
}

#[test]
fn a_member_an_engram_alone_brought_back_does_not_strengthen_it() {
    use grafeno_memory::engram::{confirm, mark_brought};
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 3);
    let (seed, member, other) = (ids[0], ids[1], ids[2]);
    let engram = db
        .write(|tx| {
            create_engram(
                tx,
                NS,
                NewEngram::stated(vec![seed, member]),
                at(0),
                &monthly(),
            )
        })
        .unwrap()
        .engram
        .id;
    let before = strength_of(&db, seed, 0);
    // Recall found the seed and brought the member through the engram.
    db.write(|tx| mark_brought(tx, NS, &[(member, engram)], at(0)))
        .unwrap();
    let options = learning();
    let learned = learn_at(&db, &[seed, member, other], 0, &options);
    assert_eq!(learned.held_back, vec![member]);
    assert!(learned.activated.is_empty());
    assert_eq!(strength_of(&db, seed, 0), before);
    // Its pairs with the engram's other members did not count; with the
    // rest they did.
    let read = db.begin_read().unwrap();
    let key = |a: NodeId, b: NodeId| format!("{}:{}", a.min(b), a.max(b));
    assert!(read.state(NS, PAIRS, &key(seed, member)).unwrap().is_none());
    assert!(
        read.state(NS, PAIRS, &key(member, other))
            .unwrap()
            .is_some()
    );
    drop(read);

    // Marked useful, it counts again.
    assert_eq!(db.write(|tx| confirm(tx, NS, member)).unwrap(), 1);
    let learned = learn_at(&db, &[seed, member], 0, &options);
    assert!(learned.held_back.is_empty());
    assert_eq!(learned.activated, vec![engram]);
    assert!(strength_of(&db, seed, 0) > before);

    // A mark holds for the task that follows the recall, not longer.
    db.write(|tx| mark_brought(tx, NS, &[(member, engram)], at(1)))
        .unwrap();
    let later = learn_at(&db, &[seed, member], 3, &options);
    assert!(later.held_back.is_empty());
    assert_eq!(later.activated, vec![engram]);
}

#[test]
fn rooms_and_loci_are_not_members_of_an_engram() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 2);
    let room = db
        .write(|tx| tx.create_node(NS, NewNode::new(grafeno_memory::palace::ROOM).text("Ops")))
        .unwrap();
    let refused = db.write(|tx| {
        create_engram(
            tx,
            NS,
            NewEngram::stated(vec![ids[0], room]),
            at(0),
            &monthly(),
        )
    });
    assert!(refused.is_err());
    // Used together with memories, a room is left out of the count.
    let options = LearnOptions {
        form_after: 1,
        ..learning()
    };
    let learned = learn_at(&db, &[ids[0], ids[1], room], 0, &options);
    assert_eq!(learned.pairs, 1);
    assert_eq!(learned.formed.len(), 1);
}

#[test]
fn members_unused_with_their_engram_for_a_half_life_leave_it() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 4);
    let engram = db
        .write(|tx| create_engram(tx, NS, NewEngram::stated(ids.clone()), at(0), &monthly()))
        .unwrap()
        .engram
        .id;
    let options = learning();
    // Within a half-life, all stay.
    let learned = learn_at(&db, &[ids[0], ids[1]], 20, &options);
    assert!(learned.pruned.is_empty());
    // Past it, the two never used again leave; the two used stay.
    let learned = learn_at(&db, &[ids[0], ids[1]], 40, &options);
    let mut pruned: Vec<NodeId> = learned.pruned.iter().map(|(_, n)| *n).collect();
    pruned.sort();
    let mut expected = vec![ids[2], ids[3]];
    expected.sort();
    assert_eq!(pruned, expected);
    let read = db.begin_read().unwrap();
    let left = engrams_of(&read, NS, ids[0], at(40), &monthly()).unwrap();
    assert_eq!(left[0].id, engram);
    assert_eq!(left[0].members.len(), 2);
}

#[test]
fn a_memory_holds_a_bounded_number_of_engrams() {
    let db = Grafeno::in_memory().unwrap();
    let ids = nodes(&db, 5);
    let hub = ids[0];
    let options = LearnOptions {
        form_after: 1,
        max_per_memory: 2,
        ..learning()
    };
    let mut formed = Vec::new();
    for (day, &other) in ids[1..].iter().enumerate() {
        let learned = learn_at(&db, &[hub, other], day as i64, &options);
        formed.extend(learned.formed.clone());
        if day >= 2 {
            assert_eq!(learned.displaced.len(), 1, "day {day}");
        }
    }
    let read = db.begin_read().unwrap();
    let held = engrams_of(&read, NS, hub, at(4), &monthly()).unwrap();
    assert_eq!(held.len(), 2);
    // The newest stay: the oldest had faded most.
    assert!(held.iter().all(|e| formed[2..].contains(&e.id)));
}
