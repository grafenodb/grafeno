//! Associative navigation (`docs/roadmap/ASSOCIATIVE_PALACE.md`, phase 4).

use grafeno::{Grafeno, NewEdge, NewNode, NodeId, Timestamp};
use grafeno_memory::engram::{Dynamics, NewEngram, create_engram};
use grafeno_memory::palace::{ENTRANCE, NewRoom};
use grafeno_memory::{
    EngramRecall, Proposal, ReviewOptions, WalkQuery, anchor, associations, create_palace,
    create_room, find_locus, review, walk,
};

const NS: &str = "associations";

struct Fixture {
    db: Grafeno,
    palace: NodeId,
    ops: NodeId,
    team: NodeId,
    incident: NodeId,
    person: NodeId,
    loose: NodeId,
}

fn fixture(strength: f32) -> Fixture {
    let db = Grafeno::in_memory().unwrap();
    let f = db
        .write(|tx| {
            let palace = create_palace(tx, NS, "Work", None)?.id;
            let ops = create_room(tx, NS, palace, NewRoom::new("Operations"))?.id;
            let team = create_room(tx, NS, palace, NewRoom::new("Team"))?.id;
            let incident = tx.create_node(NS, NewNode::new("Experience").text("Orion outage"))?;
            let person = tx.create_node(NS, NewNode::new("Person").text("Ask heron"))?;
            let loose = tx.create_node(NS, NewNode::new("Document").text("Runbook basalt"))?;
            Ok((palace, ops, team, incident, person, loose))
        })
        .unwrap();
    let (palace, ops, team, incident, person, loose) = f;
    let read = db.begin_read().unwrap();
    let ops_entrance = find_locus(&read, NS, ops, ENTRANCE).unwrap().unwrap();
    let team_entrance = find_locus(&read, NS, team, ENTRANCE).unwrap().unwrap();
    drop(read);
    db.write(|tx| {
        anchor(tx, NS, incident, ops_entrance, None)?;
        anchor(tx, NS, person, team_entrance, None)?;
        create_engram(
            tx,
            NS,
            NewEngram::stated(vec![incident, person, loose]).strength(strength),
            Timestamp::now(),
            &Dynamics::default(),
        )?;
        Ok(())
    })
    .unwrap();
    Fixture {
        db,
        palace,
        ops,
        team,
        incident,
        person,
        loose,
    }
}

#[test]
fn a_room_leads_to_the_rooms_its_memories_were_used_with() {
    let f = fixture(0.9);
    let read = f.db.begin_read().unwrap();
    let found = associations(&read, NS, f.ops, &EngramRecall::default(), 10, 5).unwrap();
    assert_eq!(found.rooms.len(), 1);
    let team = &found.rooms[0];
    assert_eq!(team.room, f.team);
    assert_eq!(team.name, "Team");
    assert!(!team.door);
    assert_eq!(team.bridges[0].here, f.incident);
    assert_eq!(team.bridges[0].there, f.person);
    // The runbook is anchored nowhere: a candidate to anchor.
    assert_eq!(found.unplaced[0].there, f.loose);

    // Weaker than asked: no way out.
    let strict = EngramRecall {
        min_strength: 0.95,
        ..EngramRecall::default()
    };
    let none = associations(&read, NS, f.ops, &strict, 10, 5).unwrap();
    assert!(none.rooms.is_empty() && none.unplaced.is_empty());
}

#[test]
fn review_proposes_a_door_where_engrams_keep_crossing() {
    let f = fixture(0.9);
    let read = f.db.begin_read().unwrap();
    let options = ReviewOptions {
        associated: 0.5,
        ..ReviewOptions::default()
    };
    let proposals = review(&read, NS, f.palace, &options).unwrap().proposals;
    let doors: Vec<_> = proposals
        .iter()
        .filter(|p| matches!(p, Proposal::AssociatedRooms { .. }))
        .collect();
    assert_eq!(doors.len(), 1, "{proposals:?}");
    drop(read);
    // With a door, it is not proposed again.
    f.db.write(|tx| tx.create_edge(NS, NewEdge::new(f.ops, "leads_to", f.team)))
        .unwrap();
    let read = f.db.begin_read().unwrap();
    let proposals = review(&read, NS, f.palace, &options).unwrap().proposals;
    assert!(
        !proposals
            .iter()
            .any(|p| matches!(p, Proposal::AssociatedRooms { .. }))
    );
}

#[test]
fn a_walk_follows_engrams_when_asked() {
    let f = fixture(0.9);
    let read = f.db.begin_read().unwrap();
    let plain = walk(&read, NS, &WalkQuery::from(f.incident).hops(1)).unwrap();
    assert!(!plain.memories.iter().any(|m| m.id == f.person));
    let query = WalkQuery {
        engrams: Some(EngramRecall::default()),
        ..WalkQuery::from(f.incident).hops(1)
    };
    let followed = walk(&read, NS, &query).unwrap();
    let person = followed
        .memories
        .iter()
        .find(|m| m.id == f.person)
        .expect("the person, through the engram");
    assert_eq!(person.via[0].label, "engram");
    assert!(person.via[0].engram.is_some() && person.via[0].edge.is_none());
}

#[test]
fn entering_a_room_brings_what_surrounds_it_in_one_budget() {
    let f = fixture(0.9);
    let decision =
        f.db.write(|tx| {
            let decision = tx.create_node(
                NS,
                NewNode::new(grafeno_memory::DECISION).text("Decided granite failover"),
            )?;
            tx.create_edge(NS, NewEdge::new(decision, "about", f.incident))?;
            Ok(decision)
        })
        .unwrap();
    let read = f.db.begin_read().unwrap();
    let plain = grafeno_memory::enter(
        &read,
        NS,
        f.ops,
        &grafeno_memory::EnterOptions::with_budget(1_000),
    )
    .unwrap();
    assert!(plain.decisions.is_empty() && plain.associated.is_empty());
    let unified = grafeno_memory::enter(
        &read,
        NS,
        f.ops,
        &grafeno_memory::EnterOptions::with_budget(1_000).unified(5),
    )
    .unwrap();
    assert_eq!(unified.decisions, vec![decision]);
    assert!(unified.associated.contains(&f.person), "{unified:?}");
    assert!(unified.context.rendered.contains("granite"));
    assert!(unified.context.rendered.contains("heron"));
}
