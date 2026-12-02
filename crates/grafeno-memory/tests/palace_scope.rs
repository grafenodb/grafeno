//! Recall and context kept to a palace or a room: two projects share a
//! namespace, a palace each, and a question about one brings back only its
//! memories, by words and by meaning, however well the other's match. A
//! room of the same name in both palaces is told apart by `palace/room`, or
//! by where the memory is already anchored.

use std::collections::HashSet;

use grafeno::{Grafeno, NewEdge, NewNode, NodeId};
use grafeno_memory::{
    ContextOptions, NewRoom, RecallQuery, anchor, context_for, create_palace, create_room,
    find_locus, reach, recall, room_ref, within,
};

const NS: &str = "agent";

struct Projects {
    db: Grafeno,
    alpha: NodeId,
    alpha_general: NodeId,
    beta_general: NodeId,
    /// Alpha's decision, its person (one relation away, not anchored), and
    /// beta's decision, which matches the question better.
    alpha_decision: NodeId,
    alpha_owner: NodeId,
    beta_decision: NodeId,
}

fn projects() -> Projects {
    let db = Grafeno::in_memory().unwrap();
    let ids = db
        .write(|tx| {
            let alpha = create_palace(tx, NS, "alpha", None)?.id;
            let beta = create_palace(tx, NS, "beta", None)?.id;
            let alpha_general = create_room(tx, NS, alpha, NewRoom::new("General"))?.id;
            let beta_general = create_room(tx, NS, beta, NewRoom::new("General"))?.id;
            let alpha_decision = tx.create_node(
                NS,
                NewNode::new("Decision")
                    .text("We deploy the billing service on Tuesdays")
                    .embedding(vec![0.6, 0.8, 0.0]),
            )?;
            let alpha_owner = tx.create_node(NS, NewNode::new("Person").prop("name", "Lucía"))?;
            tx.create_edge(NS, NewEdge::new(alpha_owner, "owns", alpha_decision))?;
            let beta_decision = tx.create_node(
                NS,
                NewNode::new("Decision")
                    .text("We deploy the billing service on Fridays, the billing deploy day")
                    .embedding(vec![1.0, 0.05, 0.0]),
            )?;
            Ok((
                alpha,
                alpha_general,
                beta_general,
                alpha_decision,
                alpha_owner,
                beta_decision,
            ))
        })
        .unwrap();
    let (alpha, alpha_general, beta_general, alpha_decision, alpha_owner, beta_decision) = ids;
    let read = db.begin_read().unwrap();
    let alpha_entrance = find_locus(&read, NS, alpha_general, "entrance")
        .unwrap()
        .unwrap();
    let beta_entrance = find_locus(&read, NS, beta_general, "entrance")
        .unwrap()
        .unwrap();
    drop(read);
    db.write(|tx| {
        anchor(tx, NS, alpha_decision, alpha_entrance, None)?;
        anchor(tx, NS, beta_decision, beta_entrance, None)?;
        Ok(())
    })
    .unwrap();
    Projects {
        db,
        alpha,
        alpha_general,
        beta_general,
        alpha_decision,
        alpha_owner,
        beta_decision,
    }
}

fn found(p: &Projects, query: &RecallQuery) -> Vec<NodeId> {
    let read = p.db.begin_read().unwrap();
    recall(&read, NS, query)
        .unwrap()
        .into_iter()
        .map(|r| r.node.id)
        .collect()
}

#[test]
fn recall_and_context_stay_in_the_palace_asked_for() {
    let p = projects();
    let question = RecallQuery::new()
        .text("billing deploy day")
        .embedding(vec![1.0, 0.05, 0.0]);

    // The whole namespace: beta's decision matches best.
    let everywhere = found(&p, &question);
    assert_eq!(everywhere.first(), Some(&p.beta_decision), "{everywhere:?}");

    // In alpha: only alpha's decision, and its owner one relation away.
    let read = p.db.begin_read().unwrap();
    let alpha = reach(&read, NS, Some(p.alpha), None, 1).unwrap();
    assert_eq!(alpha, HashSet::from([p.alpha_decision, p.alpha_owner]));
    let in_alpha = RecallQuery {
        within: Some(std::sync::Arc::new(alpha)),
        ..question.clone()
    };
    let results = found(&p, &in_alpha);
    assert_eq!(results.first(), Some(&p.alpha_decision), "{results:?}");
    assert!(!results.contains(&p.beta_decision), "{results:?}");

    // Words alone, and meaning alone, stay inside too.
    for (text, embedding) in [
        (Some("billing deploy day".to_owned()), None),
        (None, Some(vec![1.0, 0.05, 0.0])),
    ] {
        let query = RecallQuery {
            text,
            embedding,
            ..in_alpha.clone()
        };
        let results = found(&p, &query);
        assert_eq!(results.first(), Some(&p.alpha_decision), "{results:?}");
        assert!(!results.contains(&p.beta_decision));
    }

    // `around` 0: the anchored memories alone.
    let only_anchored = reach(&read, NS, Some(p.alpha), None, 0).unwrap();
    assert_eq!(only_anchored, HashSet::from([p.alpha_decision]));

    // A context kept to beta's room says nothing of alpha.
    let in_beta = RecallQuery {
        within: within(&read, NS, Some("beta"), Some("General"), 1).unwrap(),
        ..question
    };
    let context = context_for(&read, NS, &in_beta, &ContextOptions::with_budget(500)).unwrap();
    let items: Vec<NodeId> = context.items.iter().map(|i| i.node).collect();
    assert_eq!(items, vec![p.beta_decision], "{}", context.rendered);
    assert!(
        !context.rendered.contains("Tuesdays"),
        "{}",
        context.rendered
    );
}

#[test]
fn a_room_two_palaces_have_is_named_by_its_palace_or_found_by_the_memory() {
    let p = projects();
    let read = p.db.begin_read().unwrap();
    // By name alone, with two: refused, naming both palaces and the form.
    let error = room_ref(&read, NS, None, "General", None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("alpha") && error.contains("beta"), "{error}");
    assert!(error.contains("alpha/General"), "{error}");
    // As palace/room, or with the palace.
    assert_eq!(
        room_ref(&read, NS, None, "beta/General", None).unwrap(),
        p.beta_general
    );
    assert_eq!(
        room_ref(&read, NS, Some("alpha"), "General", None).unwrap(),
        p.alpha_general
    );
    // A memory anchored in one of the two palaces decides.
    assert_eq!(
        room_ref(&read, NS, None, "General", Some(p.beta_decision)).unwrap(),
        p.beta_general
    );
    // A memory anchored nowhere does not.
    assert!(room_ref(&read, NS, None, "General", Some(p.alpha_owner)).is_err());
}
