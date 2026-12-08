//! Engrams, phase 5 (`docs/roadmap/ENGRAMS.md`): the engine's engrams
//! (`engram::create_engram`, `engram::learn`, recall with `engrams`) on the
//! phase 0 fixture, to choose the defaults.
//!
//! `cargo run --release -p grafeno-memory --example engram_defaults -- 200`
//!
//! The argument is the number of chains (200 by default). A chain is three
//! memories that share no words and no edge (an incident, its runbook, the
//! person who knew), each with 8 notes that share its words and tie it in
//! recall. Engrams are written as an agent would: stated once, or learned
//! from uses of the whole chain (one a day), plus chance pairs (the incident
//! of one chain with the runbook of the next) used as often. The last use is
//! `age` days before the test, so strength has decayed by then. Test: recall
//! "tell me {incident}", 10 results, engrams followed at a minimum strength,
//! with the settings before phase 5 and the defaults it chose.

use std::collections::HashMap;
use std::time::Instant;

use grafeno::{Grafeno, NewEdge, NewNode, NodeId, Timestamp};
use grafeno_memory::engram::{self, Dynamics, LearnOptions, NewEngram};
use grafeno_memory::{EngramRecall, RecallQuery, recall};

const NS: &str = "engrams";
const LIMIT: usize = 10;
const DISTRACTORS: usize = 8;
const DAY: i64 = 86_400_000_000;

const A: [&str; 10] = [
    "orion", "vega", "lyra", "draco", "hydra", "pyxis", "carina", "lupus", "norma", "volans",
];
const B: [&str; 10] = [
    "basalt", "granite", "quartz", "marble", "slate", "gneiss", "schist", "flint", "obsidian",
    "pumice",
];
const C: [&str; 10] = [
    "heron", "falcon", "osprey", "kestrel", "plover", "curlew", "dunlin", "merlin", "egret",
    "bittern",
];

struct Chain {
    members: [NodeId; 3],
    incident: String,
}

fn build(db: &Grafeno, chains: usize) -> grafeno::Result<Vec<Chain>> {
    let mut out = Vec::new();
    for batch in (0..chains).collect::<Vec<_>>().chunks(100) {
        let made = db.write(|tx| {
            let mut made = Vec::new();
            for &i in batch {
                let words = [
                    format!("{}{i}", A[i % A.len()]),
                    format!("{}{i}", B[i % B.len()]),
                    format!("{}{i}", C[i % C.len()]),
                ];
                let texts = [
                    format!("The {} outage stopped the night jobs", words[0]),
                    format!("Runbook {}: drain the queue, then restart", words[1]),
                    format!("Ask {} about the hidden switch", words[2]),
                ];
                let labels = ["Experience", "Document", "Person"];
                let mut members = [NodeId::from_u128(0); 3];
                for k in 0..3 {
                    members[k] =
                        tx.create_node(NS, NewNode::new(labels[k]).text(texts[k].clone()))?;
                    for d in 0..DISTRACTORS {
                        let note = tx.create_node(
                            NS,
                            NewNode::new("Note")
                                .text(format!("Weekly note {d} mentions {} in passing", words[k])),
                        )?;
                        tx.create_edge(NS, NewEdge::new(note, "about", members[k]))?;
                    }
                }
                let [incident, ..] = words;
                made.push(Chain { members, incident });
            }
            Ok(made)
        })?;
        out.extend(made);
    }
    Ok(out)
}

/// How the engrams are written.
#[derive(Clone, Copy)]
enum Source {
    /// Stated once by an agent.
    Stated,
    /// Each chain used together `uses` times, one a day, and each chance
    /// pair `noise` times, through `engram::learn` with the defaults.
    Learned { uses: usize, noise: usize },
}

fn write(
    db: &Grafeno,
    chains: &[Chain],
    source: Source,
    age_days: i64,
    dynamics: Dynamics,
) -> grafeno::Result<()> {
    let options = LearnOptions {
        dynamics,
        ..LearnOptions::default()
    };
    let now = Timestamp::now().as_micros();
    match source {
        Source::Stated => db.write(|tx| {
            let at = Timestamp::from_micros(now - age_days * DAY);
            for chain in chains {
                let new = NewEngram::stated(chain.members.to_vec());
                engram::create_engram(tx, NS, new, at, &options.dynamics)?;
            }
            Ok(())
        }),
        Source::Learned { uses, noise } => {
            for day in 0..uses.max(noise) {
                let back = (uses.max(noise) - 1 - day) as i64 + age_days;
                let at = Timestamp::from_micros(now - back * DAY);
                db.write(|tx| {
                    for (i, chain) in chains.iter().enumerate() {
                        if day >= uses.max(noise) - uses {
                            engram::learn(tx, NS, &chain.members, at, &options)?;
                        }
                        if day >= uses.max(noise) - noise {
                            let next = &chains[(i + 1) % chains.len()];
                            let pair = [chain.members[0], next.members[1]];
                            engram::learn(tx, NS, &pair, at, &options)?;
                        }
                    }
                    Ok(())
                })?;
            }
            Ok(())
        }
    }
}

struct Row {
    complete: f64,
    wrong: f64,
    first: f64,
    p50: f64,
    p95: f64,
}

fn measure(
    db: &Grafeno,
    chains: &[Chain],
    follow: Option<f32>,
    dynamics: Dynamics,
) -> grafeno::Result<Row> {
    let owner: HashMap<NodeId, usize> = chains
        .iter()
        .enumerate()
        .flat_map(|(i, c)| c.members.iter().map(move |m| (*m, i)))
        .collect();
    let read = db.begin_read()?;
    let (mut complete, mut wrong, mut first) = (0, 0, 0);
    let mut times = Vec::new();
    for (i, chain) in chains.iter().enumerate() {
        let mut q = RecallQuery::new()
            .text(format!("tell me {}", chain.incident))
            .limit(LIMIT);
        q.engrams = follow.map(|min_strength| EngramRecall {
            min_strength,
            dynamics,
            ..EngramRecall::default()
        });
        let started = Instant::now();
        let got: Vec<NodeId> = recall(&read, NS, &q)?
            .into_iter()
            .map(|r| r.node.id)
            .collect();
        times.push(started.elapsed().as_secs_f64() * 1_000.0);
        if chain.members.iter().all(|m| got.contains(m)) {
            complete += 1;
        }
        if got.iter().any(|n| owner.get(n).is_some_and(|c| *c != i)) {
            wrong += 1;
        }
        if got.first() == Some(&chain.members[0]) {
            first += 1;
        }
    }
    times.sort_by(f64::total_cmp);
    let at = |p: usize| times[(times.len() * p / 100).min(times.len() - 1)];
    let pct = |n: usize| 100.0 * n as f64 / chains.len() as f64;
    Ok(Row {
        complete: pct(complete),
        wrong: pct(wrong),
        first: pct(first),
        p50: at(50),
        p95: at(95),
    })
}

fn main() -> grafeno::Result<()> {
    let count: usize = std::env::args()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    println!("### {count} chains, {DISTRACTORS} distractor notes per memory");
    println!();
    println!(
        "| Settings | Engrams | Last use | Whole chain | Wrong members | Incident first | p50 ms | p95 ms |"
    );
    println!("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    let print = |setting: &str, what: &str, age: i64, row: Row| {
        println!(
            "| {setting} | {what} | {age} d | {:.0} % | {:.0} % | {:.0} % | {:.2} | {:.2} |",
            row.complete, row.wrong, row.first, row.p50, row.p95
        );
    };
    let days = |d: f64| Dynamics {
        half_life_secs: d * 86_400.0,
        ..Dynamics::default()
    };
    let defaults = (Dynamics::default(), EngramRecall::default().min_strength);
    let settings = [
        ("half-life 30 d, min 0.6 (before)", (days(30.0), 0.6)),
        ("half-life 90 d, min 0.3 (defaults)", defaults),
    ];

    // No engrams at all: following them must change nothing.
    let db = Grafeno::in_memory()?;
    let chains = build(&db, count)?;
    print("off", "none", 0, measure(&db, &chains, None, defaults.0)?);
    print(
        "defaults",
        "none",
        0,
        measure(&db, &chains, Some(defaults.1), defaults.0)?,
    );

    let sources = [
        ("stated once", Source::Stated),
        (
            "used 5 times, chance pairs 3",
            Source::Learned { uses: 5, noise: 3 },
        ),
        (
            "used 8 times, chance pairs 3",
            Source::Learned { uses: 8, noise: 3 },
        ),
        (
            "used 5 times, chance pairs 4",
            Source::Learned { uses: 5, noise: 4 },
        ),
    ];
    for (setting, (dynamics, min)) in settings {
        for (what, source) in sources {
            for age in [0, 7, 30, 90, 180] {
                let db = Grafeno::in_memory()?;
                let chains = build(&db, count)?;
                write(&db, &chains, source, age, dynamics)?;
                print(
                    setting,
                    what,
                    age,
                    measure(&db, &chains, Some(min), dynamics)?,
                );
            }
        }
    }
    Ok(())
}
