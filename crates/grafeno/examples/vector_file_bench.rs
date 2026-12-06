//! Measures the vector index on vectors read from files: insert
//! throughput, file size, and the recall@10 and latency of searches against
//! exact (brute-force) results, for several `ef`.
//!
//! ```text
//! cargo run --release -p grafeno --example vector_file_bench -- <data.f32> <queries.f32> <dimension> [db path]
//! ```
//!
//! `BATCH` sets the vectors per transaction (500) and `EFS` the `ef` values
//! measured (`32,64,100,128,200`).
//!
//! Each file holds little-endian f32 vectors back to back. Without a db
//! path the database is in memory; with one it is a file (removed first).

use std::collections::HashSet;
use std::time::Instant;

use grafeno::{Grafeno, NewNode, NodeId};

const NS: &str = "bench";

fn read_vectors(path: &str, dimension: usize) -> Vec<Vec<f32>> {
    let bytes = std::fs::read(path).expect("vector file");
    assert_eq!(
        bytes.len() % (dimension * 4),
        0,
        "{path}: not a multiple of the dimension"
    );
    bytes
        .chunks_exact(dimension * 4)
        .map(|row| {
            row.chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect()
        })
        .collect()
}

fn normalized(mut vector: Vec<f32>) -> Vec<f32> {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    vector.iter_mut().for_each(|x| *x /= norm);
    vector
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
        })
        .map_or(f64::NAN, |kb| kb / 1024.0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (data, queries, dimension) = match args.as_slice() {
        [data, queries, dimension, ..] => (data, queries, dimension.parse().expect("dimension")),
        _ => panic!("usage: <data.f32> <queries.f32> <dimension> [db path]"),
    };
    let vectors: Vec<Vec<f32>> = read_vectors(data, dimension)
        .into_iter()
        .map(normalized)
        .collect();
    let tests: Vec<Vec<f32>> = read_vectors(queries, dimension)
        .into_iter()
        .map(normalized)
        .collect();
    let batch: usize = std::env::var("BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);

    let path = args.get(3);
    let db = match path {
        Some(path) => {
            let _ = std::fs::remove_file(path);
            let mut options = grafeno::OpenOptions::default();
            if let Some(mb) = std::env::var("VCACHE_MB")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
            {
                options.vector_cache_bytes = mb << 20;
            }
            Grafeno::open_with(path, &options).unwrap()
        }
        None => Grafeno::in_memory().unwrap(),
    };
    let started = Instant::now();
    let mut ids: Vec<NodeId> = Vec::with_capacity(vectors.len());
    for chunk in vectors.chunks(batch) {
        let created = db
            .write(|tx| {
                chunk
                    .iter()
                    .map(|v| tx.create_node(NS, NewNode::new("Chunk").embedding(v.clone())))
                    .collect::<grafeno::Result<Vec<_>>>()
            })
            .unwrap();
        ids.extend(created);
    }
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "inserted {} vectors of dimension {dimension} in batches of {batch}: {elapsed:.1} s ({:.0} per second); RSS {:.0} MB",
        vectors.len(),
        vectors.len() as f64 / elapsed,
        rss_mb()
    );
    if let Some(path) = path {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        println!("file: {:.0} MB", size as f64 / 1e6);
    }

    let exact: Vec<HashSet<NodeId>> = tests
        .iter()
        .map(|query| {
            let mut scored: Vec<(f32, NodeId)> = vectors
                .iter()
                .zip(&ids)
                .map(|(v, id)| (dot(query, v), *id))
                .collect();
            scored.select_nth_unstable_by(10, |a, b| b.0.total_cmp(&a.0));
            scored.into_iter().take(10).map(|(_, id)| id).collect()
        })
        .collect();

    let read = db.begin_read().unwrap();
    println!("\n  ef   recall@10   p50 ms   p95 ms");
    // `EFS`: the `ef` values to measure, separated by commas.
    let efs: Vec<usize> = std::env::var("EFS")
        .ok()
        .map(|v| v.split(',').filter_map(|e| e.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![32, 64, 100, 128, 200]);
    for ef in efs {
        for query in tests.iter().take(50) {
            read.search_vector_with(NS, query, 10, ef).unwrap();
        }
        let mut found = 0;
        let mut latencies = Vec::with_capacity(tests.len());
        for (query, expected) in tests.iter().zip(&exact) {
            let started = Instant::now();
            let hits = read.search_vector_with(NS, query, 10, ef).unwrap();
            latencies.push(started.elapsed().as_secs_f64() * 1e3);
            found += hits
                .iter()
                .filter(|hit| expected.contains(&hit.node))
                .count();
        }
        latencies.sort_by(f64::total_cmp);
        println!(
            "{ef:>4}   {:>9.3}   {:>6.3}   {:>6.3}",
            found as f64 / (tests.len() * 10) as f64,
            percentile(&latencies, 0.5),
            percentile(&latencies, 0.95)
        );
    }
    println!("RSS after searches {:.0} MB", rss_mb());
}
