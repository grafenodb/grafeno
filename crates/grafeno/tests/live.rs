//! Live traversal: walks reach watchers as they happen, are lost rather
//! than slow reads down, and are never stored.

use std::time::Duration;

use grafeno::live::{self, Activation};
use grafeno::{Direction, EdgeFilter, Grafeno, NewEdge, NewNode, NodeId};

const NS: &str = "test";
const WAIT: Duration = Duration::from_millis(200);

fn chain(db: &Grafeno) -> (NodeId, NodeId, NodeId) {
    db.write(|tx| {
        let a = tx.create_node(NS, NewNode::new("Note").prop("title", "a"))?;
        let b = tx.create_node(NS, NewNode::new("Note").prop("title", "b"))?;
        let c = tx.create_node(NS, NewNode::new("Note").prop("title", "c"))?;
        tx.create_edge(NS, NewEdge::new(a, "links_to", b))?;
        tx.create_edge(NS, NewEdge::new(b, "links_to", c))?;
        Ok((a, b, c))
    })
    .unwrap()
}

fn drain(watch: &live::Watch) -> Vec<live::Batch> {
    let mut out = Vec::new();
    while let Some(batch) = watch.next(WAIT) {
        out.push(batch);
    }
    out
}

#[test]
fn nothing_is_sent_without_a_watcher_and_nothing_is_kept() {
    let db = Grafeno::in_memory().unwrap();
    let (a, _, _) = chain(&db);
    assert_eq!(db.watchers(), 0);
    let read = db.begin_read().unwrap();
    read.neighbor_ids(NS, a, Direction::Out, &EdgeFilter::any())
        .unwrap();
    drop(read);
    // A watcher that comes later sees none of the earlier walk.
    let watch = db.watch(None, 16);
    assert_eq!(db.watchers(), 1);
    assert!(watch.next(WAIT).is_none());
    drop(watch);
    assert_eq!(db.watchers(), 0);
}

#[test]
fn a_watcher_sees_nodes_and_edges_as_they_are_walked() {
    let db = Grafeno::in_memory().unwrap();
    let (a, b, c) = chain(&db);
    let watch = db.watch(Some(NS), 64);
    let read = db.begin_read().unwrap();
    read.node(NS, a).unwrap().unwrap();
    let hops = read
        .neighbor_ids(NS, a, Direction::Out, &EdgeFilter::any())
        .unwrap();
    read.neighbors(NS, b, Direction::Out, &EdgeFilter::any())
        .unwrap();
    let events: Vec<Activation> = drain(&watch).into_iter().flat_map(|b| b.events).collect();
    assert_eq!(
        events,
        [
            Activation::Node { id: a },
            Activation::Node { id: a },
            Activation::Edge {
                id: hops[0].0,
                from: a,
                to: b
            },
            Activation::Node { id: b },
            Activation::Edge {
                id: events[4].edge_id(),
                from: b,
                to: c
            },
        ]
    );
}

trait EdgeIdOf {
    fn edge_id(&self) -> grafeno::EdgeId;
}

impl EdgeIdOf for Activation {
    fn edge_id(&self) -> grafeno::EdgeId {
        match self {
            Activation::Edge { id, .. } => *id,
            _ => panic!("not an edge"),
        }
    }
}

#[test]
fn other_namespaces_and_quiet_reads_are_not_reported() {
    let db = Grafeno::in_memory().unwrap();
    let (a, _, _) = chain(&db);
    let other = db
        .write(|tx| tx.create_node("other", NewNode::new("Note")))
        .unwrap();
    let watch = db.watch(Some(NS), 16);
    let read = db.begin_read().unwrap();
    read.node("other", other).unwrap().unwrap();
    {
        let _quiet = live::quiet();
        read.node(NS, a).unwrap().unwrap();
    }
    assert!(watch.next(WAIT).is_none());
    // A node that is not there was not walked.
    read.node(NS, NodeId::new()).unwrap();
    assert!(watch.next(WAIT).is_none());
    read.node(NS, a).unwrap();
    assert_eq!(
        watch.next(WAIT).unwrap().events,
        [Activation::Node { id: a }]
    );
}

#[test]
fn an_activity_sends_its_walk_in_batches_that_name_it() {
    let db = Grafeno::in_memory().unwrap();
    let (a, b, _) = chain(&db);
    let watch = db.watch(None, 16);
    let read = db.begin_read().unwrap();
    {
        let _activity = live::activity("query", Some("ana"));
        read.node(NS, a).unwrap();
        read.node(NS, b).unwrap();
        assert!(watch.try_next().is_none(), "held until the activity ends");
    }
    let batch = watch.next(WAIT).unwrap();
    let activity = batch.activity.clone().unwrap();
    assert_eq!(activity.source, "query");
    assert_eq!(activity.by.as_deref(), Some("ana"));
    assert_eq!(batch.ns, NS);
    assert_eq!(batch.events.len(), 2);
    let json = serde_json::to_value(&batch).unwrap();
    assert_eq!(json["events"][0]["kind"], "node");
    assert_eq!(json["activity"]["source"], "query");
}

#[test]
fn a_watcher_that_falls_behind_loses_events_and_is_told() {
    let db = Grafeno::in_memory().unwrap();
    let (a, _, _) = chain(&db);
    let watch = db.watch(None, 2);
    let read = db.begin_read().unwrap();
    for _ in 0..5 {
        read.node(NS, a).unwrap();
    }
    assert_eq!(drain(&watch).len(), 2);
    assert_eq!(watch.take_lost(), 3);
    assert_eq!(watch.take_lost(), 0);
}

#[test]
fn walks_inside_a_write_are_reported() {
    let db = Grafeno::in_memory().unwrap();
    let (a, b, _) = chain(&db);
    let watch = db.watch(None, 16);
    db.write(|tx| tx.neighbor_ids(NS, a, Direction::Out, &EdgeFilter::any()))
        .unwrap();
    let events = watch.next(WAIT).unwrap().events;
    assert_eq!(events[0], Activation::Node { id: a });
    assert!(matches!(events[1], Activation::Edge { from, to, .. } if from == a && to == b));
}

#[test]
fn walks_are_not_written_to_the_database() {
    let db = Grafeno::in_memory().unwrap();
    let (a, _, _) = chain(&db);
    let before = db.begin_read().unwrap().changes(NS, 0, 1000).unwrap();
    let watch = db.watch(None, 64);
    let read = db.begin_read().unwrap();
    read.k_hop(NS, a, 3, Direction::Both, &EdgeFilter::any())
        .unwrap();
    assert!(!drain(&watch).is_empty());
    let after = db.begin_read().unwrap().changes(NS, 0, 1000).unwrap();
    assert_eq!(before.changes.len(), after.changes.len());
}

#[test]
fn hyperedges_read_are_reported_one_event_per_participant() {
    let db = Grafeno::in_memory().unwrap();
    let (a, b, c) = chain(&db);
    let id = db
        .write(|tx| {
            tx.create_hyperedge(
                NS,
                grafeno::NewHyperEdge::new("decision")
                    .member(a, "proposer")
                    .member(b, "reviewer")
                    .member(c, "subject"),
            )
        })
        .unwrap();
    let watch = db.watch(Some(NS), 64);
    let read = db.begin_read().unwrap();
    read.hyperedge(NS, id).unwrap().unwrap();
    read.node_hyperedges(NS, b, &grafeno::HyperEdgeFilter::default())
        .unwrap();
    let events: Vec<Activation> = drain(&watch).into_iter().flat_map(|b| b.events).collect();
    let joined: Vec<NodeId> = events
        .iter()
        .filter_map(|event| match event {
            Activation::Hyper { id: hyper, node } if *hyper == id => Some(*node),
            _ => None,
        })
        .collect();
    assert_eq!(
        joined.len(),
        6,
        "three participants, read twice: {events:?}"
    );
    for node in [a, b, c] {
        assert!(joined.contains(&node));
    }
    let json = serde_json::to_value(Activation::Hyper { id, node: a }).unwrap();
    assert_eq!(json["kind"], "hyper");
    assert_eq!(json["node"], serde_json::to_value(a).unwrap());
}

#[test]
fn what_a_write_makes_is_sent_once_it_commits_and_never_when_it_aborts() {
    let db = Grafeno::in_memory().unwrap();
    let (a, b, _) = chain(&db);
    let watch = db.watch(Some(NS), 64);
    // An aborted write made nothing.
    let refused: grafeno::Result<()> = db.write(|tx| {
        tx.create_node(NS, NewNode::new("Note"))?;
        Err(grafeno::Error::Invalid("no".into()))
    });
    assert!(refused.is_err());
    assert!(watch.next(WAIT).is_none(), "nothing from an aborted write");
    let (node, edge, hyper) = {
        let _activity = live::activity_as("tool:remember", None, Some("codex"));
        db.write(|tx| {
            let node = tx.create_node(NS, NewNode::new("Note").prop("title", "d"))?;
            let edge = tx.create_edge(NS, NewEdge::new(node, "about", a))?;
            let hyper = tx.create_hyperedge(
                NS,
                grafeno::NewHyperEdge::new("decision")
                    .member(node, "proposer")
                    .member(b, "subject"),
            )?;
            Ok((node, edge, hyper))
        })
        .unwrap()
    };
    let batches = drain(&watch);
    let made: Vec<Activation> = batches.iter().flat_map(|b| b.events.clone()).collect();
    assert_eq!(
        made.iter()
            .filter(|e| !matches!(e, Activation::Node { .. } | Activation::Edge { .. }))
            .copied()
            .collect::<Vec<_>>(),
        vec![
            Activation::NewNode { id: node },
            Activation::NewEdge {
                id: edge,
                from: node,
                to: a
            },
            // Participants come sorted by node: b was made first.
            Activation::NewHyper { id: hyper, node: b },
            Activation::NewHyper { id: hyper, node },
        ]
    );
    let activity = batches
        .iter()
        .find(|b| {
            b.events
                .iter()
                .any(|e| matches!(e, Activation::NewNode { .. }))
        })
        .and_then(|b| b.activity.clone())
        .unwrap();
    assert_eq!(activity.source, "tool:remember");
    assert_eq!(activity.agent.as_deref(), Some("codex"));
    let json = serde_json::to_value(Activation::NewEdge {
        id: edge,
        from: node,
        to: a,
    })
    .unwrap();
    assert_eq!(json["kind"], "new_edge");
}

#[test]
fn quiet_writes_make_nothing_seen() {
    let db = Grafeno::in_memory().unwrap();
    let watch = db.watch(Some(NS), 64);
    {
        let _quiet = live::quiet();
        db.write(|tx| tx.create_node(NS, NewNode::new("Note")))
            .unwrap();
    }
    assert!(watch.next(WAIT).is_none());
}

#[test]
fn writes_queued_on_a_writer_keep_the_activity_that_queued_them() {
    let db = std::sync::Arc::new(Grafeno::in_memory().unwrap());
    let writer = grafeno::Writer::new(db.clone(), grafeno::WriterOptions::default());
    let watch = db.watch(Some(NS), 64);
    let node = {
        let _activity = live::activity_as("tool:remember", Some("ana"), Some("grok"));
        writer
            .write(|tx| tx.create_node(NS, NewNode::new("Note")))
            .unwrap()
    };
    let batch = drain(&watch)
        .into_iter()
        .find(|b| b.events.contains(&Activation::NewNode { id: node }))
        .expect("the new node is reported");
    let activity = batch.activity.unwrap();
    assert_eq!(activity.source, "tool:remember");
    assert_eq!(activity.by.as_deref(), Some("ana"));
    assert_eq!(activity.agent.as_deref(), Some("grok"));
}

#[test]
fn a_nested_activity_keeps_the_caller_and_agent_of_its_outer_one() {
    let db = Grafeno::in_memory().unwrap();
    let (a, _, _) = chain(&db);
    let watch = db.watch(None, 16);
    {
        let _outer = live::activity_as("http:tools/recall", Some("ana"), Some("codex"));
        let _inner = live::activity("tool:recall", None);
        db.begin_read().unwrap().node(NS, a).unwrap();
    }
    let activity = watch.next(WAIT).unwrap().activity.unwrap();
    assert_eq!(activity.source, "tool:recall");
    assert_eq!(activity.by.as_deref(), Some("ana"));
    assert_eq!(activity.agent.as_deref(), Some("codex"));
}
