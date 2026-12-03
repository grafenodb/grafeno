use std::sync::Arc;

use grafeno::{Error, Grafeno, NewEdge, NewNode, NodeId, Timestamp, Writer, WriterOptions};

use super::*;
use crate::palace::{self, NewRoom};

const NS: &str = "team";

fn now() -> Timestamp {
    Timestamp::now()
}

fn memory(db: &Grafeno, text: &str) -> NodeId {
    db.write(|tx| tx.create_node(NS, NewNode::new("Decision").text(text)))
        .unwrap()
}

fn replace(
    db: &Grafeno,
    by: &str,
    old: NodeId,
    expected: Option<u64>,
    change: Change,
    text: &str,
) -> std::result::Result<Superseded, Stale> {
    db.write(|tx| {
        supersede(
            tx,
            NS,
            by,
            old,
            expected,
            change,
            &Replacement {
                text: text.into(),
                ..Replacement::default()
            },
            Some("measured again"),
            &[],
            now(),
        )
    })
    .unwrap()
}

#[test]
fn a_line_of_versions_has_numbers_a_current_one_and_its_history() {
    let db = Grafeno::in_memory().unwrap();
    let first = memory(&db, "Sessions live in cookies");
    // Placed in a palace: the new versions are placed there too.
    let locus = db
        .write(|tx| {
            let palace = palace::create_palace(tx, NS, "Grafeno", None)?.id;
            let room = palace::create_room(tx, NS, palace, NewRoom::new("Auth"))?.id;
            let locus = palace::create_locus(tx, NS, room, "sessions")?.id;
            palace::anchor(tx, NS, first, locus, None)?;
            Ok(locus)
        })
        .unwrap();
    let second = replace(
        &db,
        "account:ana",
        first,
        Some(1),
        Change::Supersession,
        "Sessions live in a table",
    )
    .unwrap();
    assert_eq!(second.version, 2);
    let third = replace(
        &db,
        "account:bob",
        second.new,
        Some(2),
        Change::Correction,
        "Sessions live in a signed table",
    )
    .unwrap();
    assert_eq!(third.version, 3);

    let read = db.begin_read().unwrap();
    let at = version(&read, NS, first, now()).unwrap();
    assert_eq!(
        (at.version, at.current, at.current_version),
        (1, third.new, 3)
    );
    assert!(!at.is_current());
    assert!(version(&read, NS, third.new, now()).unwrap().is_current());
    let steps = line(&read, NS, second.new, now()).unwrap();
    let summary: Vec<(u64, Option<&str>, Option<&str>)> = steps
        .iter()
        .map(|s| (s.version, s.change.as_deref(), s.by.as_deref()))
        .collect();
    assert_eq!(
        summary,
        [
            (1, None, None),
            (2, Some("supersession"), Some("account:ana")),
            (3, Some("correction"), Some("account:bob"))
        ]
    );
    assert_eq!(steps[1].reason.as_deref(), Some("measured again"));
    // The history the memory tools read agrees.
    let history = crate::history::history(&read, NS, first).unwrap();
    assert_eq!(history.current, third.new);
    assert_eq!(history.versions.len(), 3);
    // Anchored where the first was.
    let anchored = read
        .neighbor_ids(
            NS,
            third.new,
            Direction::Out,
            &EdgeFilter::any().label(ANCHORED_AT),
        )
        .unwrap();
    assert_eq!(
        anchored.into_iter().map(|(_, l)| l).collect::<Vec<_>>(),
        vec![locus]
    );
}

#[test]
fn an_old_or_unexpected_version_is_refused_with_the_current_one() {
    let db = Grafeno::in_memory().unwrap();
    let first = memory(&db, "Port 8080");
    let second = replace(&db, "a", first, None, Change::Supersession, "Port 9090").unwrap();
    // Replacing the old version: refused, with the current one to read.
    let stale = replace(&db, "b", first, None, Change::Supersession, "Port 7070").unwrap_err();
    assert_eq!(
        (stale.code, stale.current, stale.version),
        ("superseded", second.new, 2)
    );
    assert_eq!(stale.text, "Port 9090");
    // The version read is not the current one's.
    let wrong = replace(
        &db,
        "b",
        second.new,
        Some(1),
        Change::Supersession,
        "Port 7070",
    )
    .unwrap_err();
    assert_eq!(wrong.code, "version");
    // Nothing was written by either.
    let read = db.begin_read().unwrap();
    assert!(read.search_text(NS, "7070", 5).unwrap().is_empty());
}

#[test]
fn concurrent_replacements_of_one_version_have_one_winner() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let first = memory(&db, "Use the old parser");
    let writer = Arc::new(Writer::new(db.clone(), WriterOptions::default()));
    let handles: Vec<_> = (0..32)
        .map(|i| {
            let writer = writer.clone();
            std::thread::spawn(move || {
                writer
                    .write(move |tx| {
                        supersede(
                            tx,
                            NS,
                            &format!("account:{i}"),
                            first,
                            Some(1),
                            Change::Supersession,
                            &Replacement {
                                text: format!("Use parser {i}"),
                                ..Replacement::default()
                            },
                            None,
                            &[],
                            Timestamp::now(),
                        )
                    })
                    .unwrap()
            })
        })
        .collect();
    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners: Vec<&Superseded> = outcomes.iter().filter_map(|o| o.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1, "one new version");
    let winner = winners[0].new;
    for lost in outcomes.iter().filter_map(|o| o.as_ref().err()) {
        assert_eq!((lost.code, lost.current), ("superseded", winner));
    }
    let at = version(&db.begin_read().unwrap(), NS, first, Timestamp::now()).unwrap();
    assert_eq!((at.current, at.current_version), (winner, 2));
    assert!(at.branches.is_empty(), "no branch: never last-write-wins");
}

#[test]
fn supersessions_written_by_other_means_count_and_branches_are_named() {
    let db = Grafeno::in_memory().unwrap();
    let first = memory(&db, "Build with make");
    let other = memory(&db, "Build with cargo");
    let fork = memory(&db, "Build with a script");
    db.write(|tx| {
        tx.create_edge(NS, NewEdge::new(other, SUPERSEDES, first))?;
        tx.create_edge(NS, NewEdge::new(fork, SUPERSEDES, first))?;
        Ok(())
    })
    .unwrap();
    let at = version(&db.begin_read().unwrap(), NS, first, now()).unwrap();
    assert_eq!(at.current_version, 2);
    assert_eq!(
        at.branches.len(),
        1,
        "two newer versions of one: someone settles it"
    );
    let refused = replace(
        &db,
        "a",
        first,
        None,
        Change::Supersession,
        "Build with nix",
    )
    .unwrap_err();
    assert_eq!(refused.code, "superseded");
}

#[test]
fn contradictions_stay_open_until_resolved_explicitly() {
    let db = Grafeno::in_memory().unwrap();
    let a = memory(&db, "The cache is per user");
    let b = memory(&db, "The cache is shared");
    let evidence = memory(&db, "Profile of the cache, 2026-12-01");
    let (fact, created) = db
        .write(|tx| {
            contradict(
                tx,
                NS,
                "account:ana",
                a,
                b,
                Some("they cannot both hold"),
                &[],
                now(),
            )
        })
        .unwrap();
    assert!(created);
    let (same, again) = db
        .write(|tx| contradict(tx, NS, "account:bob", b, a, None, &[], now()))
        .unwrap();
    assert_eq!(
        (same, again),
        (fact, false),
        "the open contradiction, either way"
    );
    assert_eq!(
        version(&db.begin_read().unwrap(), NS, a, now())
            .unwrap()
            .conflicts,
        vec![fact]
    );
    // Replacing a contradicted memory says the contradiction is still open.
    let newer = replace(
        &db,
        "a",
        b,
        None,
        Change::Supersession,
        "The cache is shared by team",
    )
    .unwrap();
    assert_eq!(newer.conflicts, vec![fact]);

    let (resolved, first_time) = db
        .write(|tx| {
            resolve(
                tx,
                NS,
                "account:lead",
                fact,
                Outcome::First,
                Some("profiled"),
                &[evidence],
                now(),
            )
        })
        .unwrap();
    assert!(first_time);
    assert_eq!(resolved.archived, vec![b]);
    let read = db.begin_read().unwrap();
    assert!(read.node(NS, b).unwrap().unwrap().has_label(ARCHIVED));
    assert!(version(&read, NS, a, now()).unwrap().conflicts.is_empty());
    assert_eq!(
        resolution(&read, NS, fact).unwrap().unwrap().by,
        "account:lead"
    );
    // The fact stays, ended: history keeps it.
    let edge = read.edge(NS, fact).unwrap().unwrap();
    assert!(!edge.holds_at(now()) && !edge.is_retracted());
    drop(read);
    // The same resolution again; another one is a conflict.
    assert!(
        !db.write(|tx| resolve(tx, NS, "x", fact, Outcome::First, None, &[], now()))
            .unwrap()
            .1
    );
    assert!(matches!(
        db.write(|tx| resolve(tx, NS, "x", fact, Outcome::Second, None, &[], now())),
        Err(Error::Conflict(_))
    ));

    // Both hold: no contradiction after all; nothing archived.
    let c = memory(&db, "Deploys run at night");
    let d = memory(&db, "Deploys run on Fridays");
    let (fact, _) = db
        .write(|tx| contradict(tx, NS, "a", c, d, None, &[], now()))
        .unwrap();
    let (both, _) = db
        .write(|tx| resolve(tx, NS, "a", fact, Outcome::Both, None, &[], now()))
        .unwrap();
    assert!(both.archived.is_empty());
    assert!(
        db.begin_read()
            .unwrap()
            .edge(NS, fact)
            .unwrap()
            .unwrap()
            .is_retracted()
    );
    // Only contradictions are resolved.
    let (other, _) = db
        .write(|tx| {
            let e = tx.create_edge(NS, NewEdge::new(c, "related_to", d))?;
            Ok((e, ()))
        })
        .unwrap();
    assert!(matches!(
        db.write(|tx| resolve(tx, NS, "a", other, Outcome::Both, None, &[], now())),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn records_of_collaborative_memory_and_palaces_have_no_versions_here() {
    let db = Grafeno::in_memory().unwrap();
    let task = db
        .write(|tx| {
            crate::collab::tasks::create(
                tx,
                NS,
                "lead",
                &crate::collab::NewTask {
                    key: "t".into(),
                    title: "Do t".into(),
                    ..crate::collab::NewTask::default()
                },
            )
        })
        .unwrap();
    let refused = db.write(|tx| {
        supersede(
            tx,
            NS,
            "a",
            task.node,
            None,
            Change::Supersession,
            &Replacement {
                text: "Done".into(),
                ..Replacement::default()
            },
            None,
            &[],
            now(),
        )
    });
    assert!(matches!(refused, Err(Error::Invalid(_))));
    let empty = db.write(|tx| {
        let a = tx.create_node(NS, NewNode::new("Fact").text("x"))?;
        supersede(
            tx,
            NS,
            "a",
            a,
            None,
            Change::Supersession,
            &Replacement::default(),
            None,
            &[],
            now(),
        )
    });
    assert!(matches!(empty, Err(Error::Invalid(_))));
}
