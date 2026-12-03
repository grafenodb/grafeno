//! The cost of live traversal's hooks: node reads and edge expansions with
//! no watcher, with one that keeps up, with one that never reads (its
//! events are lost), and in a quiet scope.
//!
//! `cargo run --release -p grafeno --example live_bench [nodes]`

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use grafeno::{Direction, EdgeFilter, Grafeno, NewEdge, NewNode, NodeId};

const NS: &str = "bench";
const DEGREE: usize = 4;

fn load(db: &Grafeno, nodes: usize) -> Vec<NodeId> {
    let mut ids = Vec::with_capacity(nodes);
    for chunk in 0..nodes.div_ceil(1_000) {
        let made = db
            .write(|tx| {
                let mut made = Vec::new();
                for k in 0..1_000.min(nodes - chunk * 1_000) {
                    made.push(tx.create_node(
                        NS,
                        NewNode::new("Note").prop("n", (chunk * 1_000 + k) as i64),
                    )?);
                }
                Ok(made)
            })
            .unwrap();
        ids.extend(made);
    }
    for chunk in ids.chunks(1_000) {
        let all = ids.clone();
        db.write(|tx| {
            for (k, &from) in chunk.iter().enumerate() {
                for d in 1..=DEGREE {
                    let to = all[(k * 7919 + d * 104_729 + from.as_u128() as usize) % all.len()];
                    tx.create_edge(NS, NewEdge::new(from, "links", to))?;
                }
            }
            Ok(())
        })
        .unwrap();
    }
    ids
}

/// Nanoseconds per step (a node read and its expansion), best of five.
fn walk(db: &Grafeno, ids: &[NodeId], steps: usize) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..5 {
        let read = db.begin_read().unwrap();
        let mut at = ids[0];
        let started = Instant::now();
        for step in 0..steps {
            read.node(NS, at).unwrap();
            let next = read
                .neighbor_ids(NS, at, Direction::Out, &EdgeFilter::any())
                .unwrap();
            at = next
                .get(step % next.len().max(1))
                .map_or(ids[step % ids.len()], |(_, to)| *to);
        }
        best = best.min(started.elapsed().as_nanos() as f64 / steps as f64);
    }
    best
}

fn main() {
    let nodes: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(50_000);
    let steps = 200_000;
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let ids = load(&db, nodes);
    println!("{nodes} nodes, {DEGREE} edges each, {steps} steps (a node read and its expansion)");

    let none = walk(&db, &ids, steps);
    println!("no watcher:               {none:>8.0} ns/step");

    {
        let watch = db.watch(None, 4096);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let reader = std::thread::spawn(move || {
            let mut events = 0usize;
            while !flag.load(Ordering::Relaxed) {
                if let Some(batch) = watch.next(Duration::from_millis(50)) {
                    events += batch.events.len();
                }
            }
            while let Some(batch) = watch.try_next() {
                events += batch.events.len();
            }
            (events, watch.take_lost())
        });
        let took = walk(&db, &ids, steps);
        stop.store(true, Ordering::Relaxed);
        let (events, lost) = reader.join().unwrap();
        println!(
            "one watcher, reading:     {took:>8.0} ns/step ({events} events read, {lost} lost)"
        );
    }

    {
        let watch = db.watch(None, 1);
        let took = walk(&db, &ids, steps);
        println!(
            "one watcher, not reading: {took:>8.0} ns/step ({} events lost)",
            watch.take_lost()
        );
    }

    {
        let _watch = db.watch(None, 4096);
        let _quiet = grafeno::live::quiet();
        let took = walk(&db, &ids, steps);
        println!("one watcher, quiet scope: {took:>8.0} ns/step");
    }

    {
        let watch = db.watch(None, 4096);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let reader = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                watch.next(Duration::from_millis(50));
            }
            watch.take_lost()
        });
        let took = {
            let _activity = grafeno::live::activity("bench", None);
            walk(&db, &ids, steps)
        };
        stop.store(true, Ordering::Relaxed);
        let lost = reader.join().unwrap();
        println!("one watcher, in activity: {took:>8.0} ns/step ({lost} lost)");
    }
}
