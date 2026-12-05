//! The quantized vectors kept in memory for every reader: searches and the
//! planning of inserts walk the graph with them. They change no result,
//! follow removed and replaced vectors, and an older snapshot still sees
//! its own vectors.

use grafeno::{Grafeno, Hit, NewNode, NodeId, OpenOptions};

const NS: &str = "shared";
const DIM: usize = 48;

fn random(seed: &mut u64) -> f32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed % 2_000_000) as f32 / 1_000_000.0 - 1.0
}

fn unit(seed: &mut u64) -> Vec<f32> {
    let v: Vec<f32> = (0..DIM).map(|_| random(seed)).collect();
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter().map(|x| x / norm).collect()
}

/// Clustered vectors, written in batches so that inserts plan on snapshots.
fn fill(db: &Grafeno, count: usize) -> (Vec<NodeId>, Vec<Vec<f32>>) {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let centers: Vec<Vec<f32>> = (0..12).map(|_| unit(&mut seed)).collect();
    let all: Vec<Vec<f32>> = (0..count)
        .map(|i| {
            let v: Vec<f32> = centers[i % 12]
                .iter()
                .map(|c| c + 0.35 * random(&mut seed))
                .collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter().map(|x| x / norm).collect()
        })
        .collect();
    // The same ids in every database: levels come from them.
    let ids: Vec<NodeId> = (0..count)
        .map(|i| NodeId::from_u128(((i as u128 + 1) << 64) | u128::from(random(&mut seed).to_bits())))
        .collect();
    for (batch, batch_ids) in all.chunks(250).zip(ids.chunks(250)) {
        db.write(|tx| {
            for (v, id) in batch.iter().zip(batch_ids) {
                tx.upsert_node(NS, *id, NewNode::new("Doc").embedding(v.clone()))?;
            }
            Ok(())
        })
        .unwrap();
    }
    (ids, all)
}

fn open(dir: &tempfile::TempDir, name: &str, search_cache: usize) -> Grafeno {
    Grafeno::open_with(
        dir.path().join(name),
        &OpenOptions {
            vector_search_cache_bytes: search_cache,
            ..OpenOptions::default()
        },
    )
    .unwrap()
}

fn top(hits: &[Hit]) -> (NodeId, f32) {
    (hits[0].node, hits[0].score)
}

#[test]
fn the_kept_vectors_change_no_result() {
    let dir = tempfile::tempdir().unwrap();
    let with = open(&dir, "with.redb", 64 << 20);
    let without = open(&dir, "without.redb", 0);
    let (_, all) = fill(&with, 2_000);
    fill(&without, 2_000);
    let (read_with, read_without) = (with.begin_read().unwrap(), without.begin_read().unwrap());
    for query in all.iter().step_by(40) {
        // Searched twice: the second walk reads only kept vectors.
        for _ in 0..2 {
            let a = read_with.search_vector(NS, query, 10).unwrap();
            let b = read_without.search_vector(NS, query, 10).unwrap();
            let pairs = |hits: &[Hit]| hits.iter().map(|h| (h.node, h.score)).collect::<Vec<_>>();
            assert_eq!(
                pairs(&a),
                pairs(&b),
                "same graph and same hits with and without the kept vectors"
            );
        }
    }
}

#[test]
fn replaced_and_removed_vectors_are_searched_as_they_are_now() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir, "db.redb", 64 << 20);
    let (ids, all) = fill(&db, 2_000);
    // Searches keep the vectors they walk through.
    {
        let read = db.begin_read().unwrap();
        for query in all.iter().step_by(10) {
            read.search_vector(NS, query, 10).unwrap();
        }
    }
    let before = db.begin_read().unwrap();

    // A vector far from every cluster replaces node 7's.
    let mut seed = 0xDEAD_BEEFu64;
    let far: Vec<f32> = unit(&mut seed).iter().map(|x| -x).collect();
    let moved = ids[7];
    db.write(|tx| tx.set_embedding(NS, moved, &far)).unwrap();
    let after = db.begin_read().unwrap();
    let (node, score) = top(&after.search_vector(NS, &far, 5).unwrap());
    assert_eq!(node, moved, "found at its new place");
    assert!(score > 0.999, "scored by its new vector: {score}");
    // At its old place, it is gone.
    assert!(
        after
            .search_vector(NS, &all[7], 10)
            .unwrap()
            .iter()
            .all(|hit| hit.node != moved)
    );

    // The snapshot taken before still sees the old vector.
    let (node, score) = top(&before.search_vector(NS, &all[7], 5).unwrap());
    assert_eq!(node, moved, "an older snapshot keeps its vectors");
    assert!(score > 0.999, "{score}");

    // Removed, it is found nowhere.
    let removed = ids[11];
    db.write(|tx| tx.remove_embedding(NS, removed)).unwrap();
    let read = db.begin_read().unwrap();
    assert!(
        read.search_vector(NS, &all[11], 10)
            .unwrap()
            .iter()
            .all(|hit| hit.node != removed)
    );

    // Inserts after the replacement still find their neighbors.
    let more: Vec<f32> = far.iter().map(|x| x * 0.99 + 0.001).collect();
    let added = db
        .write(|tx| {
            let a = tx.create_node(NS, NewNode::new("Doc").embedding(more.clone()))?;
            tx.create_node(NS, NewNode::new("Doc").embedding(all[3].clone()))?;
            Ok(a)
        })
        .unwrap();
    let read = db.begin_read().unwrap();
    let hits = read.search_vector(NS, &far, 2).unwrap();
    let found: Vec<NodeId> = hits.iter().map(|h| h.node).collect();
    assert!(found.contains(&moved) && found.contains(&added), "{found:?}");
}
