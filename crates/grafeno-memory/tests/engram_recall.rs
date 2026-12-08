//! Recall follows engrams (`docs/roadmap/ENGRAMS.md`, phase 2): members come
//! right after their seed, seeds keep their places, and members recall
//! would not return are left out.

use grafeno::{Grafeno, NewEdge, NewNode, NodeId, ReadTx, Timestamp};
use grafeno_memory::engram::{Dynamics, NewEngram, create_engram};
use grafeno_memory::{EngramRecall, RecallQuery, Recalled, Signal, archive, recall};

const NS: &str = "engram_recall";

/// An incident, its runbook and the person who knew, sharing no words, and
/// `notes` notes that share the incident's word.
struct Fixture {
    db: Grafeno,
    incident: NodeId,
    runbook: NodeId,
    person: NodeId,
}

fn fixture(notes: usize, strength: f32) -> Fixture {
    let db = Grafeno::in_memory().unwrap();
    let (incident, runbook, person) = db
        .write(|tx| {
            let incident = tx.create_node(NS, NewNode::new("Experience").text("Orion outage"))?;
            let runbook = tx.create_node(
                NS,
                NewNode::new("Document").text("Runbook basalt: drain the queue, then restart"),
            )?;
            let person = tx.create_node(
                NS,
                NewNode::new("Person").text("Ask heron about the switch"),
            )?;
            for i in 0..notes {
                tx.create_node(
                    NS,
                    NewNode::new("Note").text(format!("Weekly note {i} mentions orion")),
                )?;
            }
            create_engram(
                tx,
                NS,
                NewEngram::stated(vec![incident, runbook, person]).strength(strength),
                Timestamp::now(),
                &Dynamics::default(),
            )?;
            Ok((incident, runbook, person))
        })
        .unwrap();
    Fixture {
        db,
        incident,
        runbook,
        person,
    }
}

fn ask(read: &ReadTx, limit: usize, engrams: Option<EngramRecall>) -> Vec<Recalled> {
    let mut query = RecallQuery::new().text("orion").limit(limit);
    query.engrams = engrams;
    recall(read, NS, &query).unwrap()
}

fn ids(results: &[Recalled]) -> Vec<NodeId> {
    results.iter().map(|r| r.node.id).collect()
}

#[test]
fn engrams_are_not_followed_unless_asked() {
    let f = fixture(2, 0.9);
    let read = f.db.begin_read().unwrap();
    let got = ids(&ask(&read, 10, None));
    assert!(got.contains(&f.incident));
    assert!(!got.contains(&f.runbook) && !got.contains(&f.person));
}

#[test]
fn members_come_right_after_their_seed_even_when_matches_crowd_the_results() {
    let f = fixture(9, 0.9);
    let read = f.db.begin_read().unwrap();
    let plain = ask(&read, 5, None);
    let got = ask(&read, 5, Some(EngramRecall::default()));
    assert_eq!(got.len(), 5);
    let position = |id| got.iter().position(|r| r.node.id == id);
    let seed = position(f.incident).expect("the incident");
    // The seed keeps its place, and its members follow it in the cut.
    assert_eq!(
        seed,
        plain.iter().position(|r| r.node.id == f.incident).unwrap()
    );
    let members = [position(f.runbook).unwrap(), position(f.person).unwrap()];
    assert!(members.iter().all(|&at| at > seed && at <= seed + 2));
    assert_eq!(got[0].node.id, plain[0].node.id);
    // They say why they came back, and score below their seed.
    for at in members {
        assert!(got[at].signals.iter().any(|s| matches!(
            s,
            Signal::Engram { seed, strength, .. } if *seed == f.incident && *strength > 0.89
        )));
        assert!(got[at].score < got[seed].score);
    }
    // Nothing comes twice.
    let mut unique = ids(&got);
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), got.len());
}

#[test]
fn weak_engrams_are_followed_only_below_the_minimum_asked() {
    let f = fixture(2, 0.25);
    let read = f.db.begin_read().unwrap();
    let got = ids(&ask(&read, 10, Some(EngramRecall::default())));
    assert!(!got.contains(&f.runbook));
    let low = EngramRecall {
        min_strength: 0.2,
        ..EngramRecall::default()
    };
    let got = ids(&ask(&read, 10, Some(low)));
    assert!(got.contains(&f.runbook) && got.contains(&f.person));
}

#[test]
fn members_per_seed_are_capped() {
    let f = fixture(2, 0.9);
    let read = f.db.begin_read().unwrap();
    let one = EngramRecall {
        max_members: 1,
        ..EngramRecall::default()
    };
    let got = ids(&ask(&read, 10, Some(one)));
    let brought = [f.runbook, f.person]
        .iter()
        .filter(|m| got.contains(m))
        .count();
    assert_eq!(brought, 1);
}

#[test]
fn members_recall_would_not_return_are_left_out() {
    // Archived.
    let f = fixture(2, 0.9);
    f.db.write(|tx| archive(tx, NS, &[f.runbook])).unwrap();
    let read = f.db.begin_read().unwrap();
    let got = ids(&ask(&read, 10, Some(EngramRecall::default())));
    assert!(!got.contains(&f.runbook) && got.contains(&f.person));
    drop(read);

    // Replaced by a newer memory.
    let f = fixture(2, 0.9);
    f.db.write(|tx| {
        let newer = tx.create_node(NS, NewNode::new("Document").text("Runbook slate"))?;
        tx.create_edge(NS, NewEdge::new(newer, "supersedes", f.runbook))?;
        Ok(())
    })
    .unwrap();
    let read = f.db.begin_read().unwrap();
    let got = ids(&ask(&read, 10, Some(EngramRecall::default())));
    assert!(!got.contains(&f.runbook) && got.contains(&f.person));
    drop(read);

    // Outside the labels asked for.
    let f = fixture(2, 0.9);
    let read = f.db.begin_read().unwrap();
    let mut query = RecallQuery::new()
        .text("orion")
        .label("Experience")
        .label("Person");
    query.engrams = Some(EngramRecall::default());
    let got = ids(&recall(&read, NS, &query).unwrap());
    assert_eq!(got.first(), Some(&f.incident));
    assert!(got.contains(&f.person) && !got.contains(&f.runbook));
}

#[test]
fn a_member_ranked_above_its_seed_stays_where_it_is() {
    let f = fixture(0, 0.9);
    let read = f.db.begin_read().unwrap();
    // Both the runbook and the incident match; whichever ranks first stays
    // first, and the other is not repeated.
    let mut query = RecallQuery::new().text("orion basalt").limit(10);
    let plain = ids(&recall(&read, NS, &query).unwrap());
    query.engrams = Some(EngramRecall::default());
    let got = ids(&recall(&read, NS, &query).unwrap());
    assert_eq!(got[0], plain[0]);
    assert_eq!(got.len(), 3);
    assert!(got.contains(&f.person));
}
