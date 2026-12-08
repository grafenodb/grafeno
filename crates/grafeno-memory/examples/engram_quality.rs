//! Engrams, phase 0 (`docs/roadmap/ENGRAMS.md`): does following groups of
//! memories that were used together bring back what recall cannot reach?
//!
//! `cargo run --release -p grafeno-memory --example engram_quality -- 200`
//!
//! The argument is the number of chains (200 by default). A chain is three
//! memories that share no words and no edge: an incident, the runbook that
//! fixed it, and the person who knew which flag to flip. Each memory also
//! has notes that share its words, as distractors.
//!
//! Training: an agent works on each chain as a whole `TRAIN` times, and by
//! chance on two unrelated chains together (the incident of one, the
//! runbook of the next) `noise` times. Co-activations come either from what
//! the training recalls *returned* (the first `WINDOW` direct matches) or
//! from what the agent *used* (the chain's members only). Test: a question
//! that names the incident only. Measured: how often the whole chain is in
//! the first `LIMIT` results, the share found, how often a member of
//! another chain comes back (wrong members), whether the incident stays
//! first, and the latency.
//!
//! Engrams are stubbed here, outside the engine: a hyperedge `Engram` with
//! a `strength`, and completion after recall. Members are either ranked (a
//! seed passes `seed score × share × strength`, capped just below the
//! seed) or bundled right after their seed. Learned engrams come from
//! counting pairs over the co-activated sets; a pair seen `FORM_AFTER`
//! times forms one, joined into groups by the design's rule, with strength
//! `1 − (1 − RATE)^count`.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use grafeno::{Grafeno, NewEdge, NewHyperEdge, NewNode, NodeId, ReadTx};
use grafeno_memory::{Expansion, RecallQuery, Recalled, Signal, recall};

const NS: &str = "engrams";
const LIMIT: usize = 10;
const TRAIN: usize = 5;
/// Results of a training recall whose pairs are counted.
const WINDOW: usize = 5;
/// Share of the best direct score a result needs to be counted.
const MIN_SCORE: f32 = 0.3;
const FORM_AFTER: usize = 3;
/// Strength gained per activation, toward 1.
const RATE: f32 = 0.2;
/// Share of a seed's score passed to the other members.
const SHARE: f32 = 0.5;
/// Direct matches that look up their engrams.
const SEEDS: usize = 5;
/// The ceiling recall's graph expansion uses.
const CEILING: f32 = 0.999;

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
    words: [String; 3],
}

fn build(db: &Grafeno, chains: usize, distractors: usize) -> grafeno::Result<Vec<Chain>> {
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
                    for d in 0..distractors {
                        let note = tx.create_node(
                            NS,
                            NewNode::new("Note")
                                .text(format!("Weekly note {d} mentions {} in passing", words[k])),
                        )?;
                        tx.create_edge(NS, NewEdge::new(note, "about", members[k]))?;
                    }
                }
                made.push(Chain { members, words });
            }
            Ok(made)
        })?;
        out.extend(made);
    }
    Ok(out)
}

fn query(text: String) -> RecallQuery {
    RecallQuery::new().text(text).limit(LIMIT)
}

/// Results that matched the question themselves, best first.
fn direct(results: &[Recalled]) -> Vec<(NodeId, f32)> {
    results
        .iter()
        .filter(|r| {
            r.signals
                .iter()
                .any(|s| matches!(s, Signal::Text { .. } | Signal::Vector { .. }))
        })
        .map(|r| (r.node.id, r.score))
        .collect()
}

/// The engrams of `node`: other members and strength.
fn engrams_of(read: &ReadTx, node: NodeId) -> grafeno::Result<Vec<(Vec<NodeId>, f32)>> {
    let mut out = Vec::new();
    for id in read.hyperedge_ids_of(NS, node, Some("Engram"))? {
        if let Some(edge) = read.hyperedge(NS, id)? {
            let strength = edge
                .props
                .get("strength")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as f32;
            let others = edge
                .participants
                .iter()
                .map(|p| p.node)
                .filter(|n| *n != node)
                .collect();
            out.push((others, strength));
        }
    }
    Ok(out)
}

/// How engram members come back.
#[derive(Clone, Copy)]
struct Completion {
    /// Right after their seed, in the seed's place in the ranking, instead
    /// of ranked by a share of its score.
    bundle: bool,
    /// Engrams weaker than this are not followed.
    min_strength: f32,
}

/// Recall, then each of the best direct matches brings back the other
/// members of its engrams: ranked by a share of its score, kept just below
/// it, or bundled right after it.
fn recall_with_engrams(
    read: &ReadTx,
    q: &RecallQuery,
    how: Completion,
) -> grafeno::Result<Vec<NodeId>> {
    let results = recall(
        read,
        NS,
        &RecallQuery {
            limit: LIMIT * 3,
            ..q.clone()
        },
    )?;
    let seeds: Vec<(NodeId, f32)> = direct(&results).into_iter().take(SEEDS).collect();
    let mut members: HashMap<NodeId, Vec<(NodeId, f32)>> = HashMap::new();
    for (seed, _) in &seeds {
        let mut found = Vec::new();
        for (others, strength) in engrams_of(read, *seed)? {
            if strength >= how.min_strength {
                found.extend(others.into_iter().map(|o| (o, strength)));
            }
        }
        found.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        members.insert(*seed, found);
    }
    if how.bundle {
        let mut out: Vec<NodeId> = Vec::new();
        for r in &results {
            if !out.contains(&r.node.id) {
                out.push(r.node.id);
            }
            for (m, _) in members.get(&r.node.id).into_iter().flatten() {
                if !out.contains(m) {
                    out.push(*m);
                }
            }
        }
        out.truncate(LIMIT);
        return Ok(out);
    }
    let mut scores: HashMap<NodeId, f32> = results.iter().map(|r| (r.node.id, r.score)).collect();
    let own = scores.clone();
    let mut gained: HashMap<NodeId, (f32, f32)> = HashMap::new();
    for (seed, seed_score) in &seeds {
        for (other, strength) in &members[seed] {
            let entry = gained.entry(*other).or_insert((0.0, 0.0));
            entry.0 += seed_score * SHARE * strength;
            entry.1 = entry.1.max(*seed_score);
        }
    }
    for (node, (gain, top)) in gained {
        let mine = own.get(&node).copied().unwrap_or(0.0);
        let total = (mine + gain).min(top * CEILING).max(mine);
        scores.insert(node, total);
    }
    let mut ranked: Vec<(NodeId, f32)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(ranked.into_iter().take(LIMIT).map(|(n, _)| n).collect())
}

/// One engram per chain, as an agent would state it.
fn state_engrams(db: &Grafeno, chains: &[Chain], strength: f64) -> grafeno::Result<()> {
    for batch in chains.chunks(200) {
        db.write(|tx| {
            for chain in batch {
                let mut new = NewHyperEdge::new("Engram")
                    .prop("strength", strength)
                    .prop("origin", "stated");
                for m in chain.members {
                    new = new.member(m, "member");
                }
                tx.create_hyperedge(NS, new)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Co-activations learned from what training recalls *return*: the agent
/// asks about each chain as a whole `TRAIN` times, and about two unrelated
/// chains together (the incident of one, the runbook of the next) `noise`
/// times; the first `WINDOW` direct matches scoring at least `MIN_SCORE` of
/// the best are co-activated.
fn returned(db: &Grafeno, chains: &[Chain], noise: usize) -> grafeno::Result<Vec<Vec<NodeId>>> {
    let mut asked = Vec::new();
    for _ in 0..TRAIN {
        for c in chains {
            asked.push(format!("{} {} {}", c.words[0], c.words[1], c.words[2]));
        }
    }
    for _ in 0..noise {
        for (i, c) in chains.iter().enumerate() {
            let next = &chains[(i + 1) % chains.len()];
            asked.push(format!("{} {}", c.words[0], next.words[1]));
        }
    }
    let read = db.begin_read()?;
    let mut sets = Vec::new();
    for text in asked {
        let results = recall(&read, NS, &query(text).expand(None))?;
        let hits = direct(&results);
        let Some(best) = hits.first().map(|h| h.1) else {
            continue;
        };
        sets.push(
            hits.into_iter()
                .take(WINDOW)
                .filter(|h| h.1 >= best * MIN_SCORE)
                .map(|h| h.0)
                .collect(),
        );
    }
    Ok(sets)
}

/// Co-activations learned from what the agent *used* (the memories it said
/// helped, or touched, in one task): the same training, but only the
/// chain's members, or the two unrelated memories, are co-activated.
fn used(chains: &[Chain], noise: usize) -> Vec<Vec<NodeId>> {
    let mut sets = Vec::new();
    for _ in 0..TRAIN {
        sets.extend(chains.iter().map(|c| c.members.to_vec()));
    }
    for _ in 0..noise {
        for (i, c) in chains.iter().enumerate() {
            let next = &chains[(i + 1) % chains.len()];
            sets.push(vec![c.members[0], next.members[1]]);
        }
    }
    sets
}

/// Count pairs over the co-activated sets, form engrams from pairs seen
/// `FORM_AFTER` times, joined into groups, and write them. Returns how many
/// engrams formed.
fn learn(db: &Grafeno, sets: &[Vec<NodeId>]) -> grafeno::Result<usize> {
    let mut pairs: HashMap<(NodeId, NodeId), usize> = HashMap::new();
    for active in sets {
        for (i, a) in active.iter().enumerate() {
            for b in &active[i + 1..] {
                *pairs.entry((*a.min(b), *a.max(b))).or_default() += 1;
            }
        }
    }
    // Groups, by the design's joining rule: a pair that formed joins a group
    // one of its nodes is in only when the other node formed a pair with
    // every member of that group; otherwise it is an engram of its own.
    // Strongest pairs first, so chains form before chance pairs join them.
    let strong = |a: NodeId, b: NodeId| {
        pairs
            .get(&(a.min(b), a.max(b)))
            .is_some_and(|n| *n >= FORM_AFTER)
    };
    let mut formed: Vec<((NodeId, NodeId), usize)> = pairs
        .iter()
        .filter(|(_, n)| **n >= FORM_AFTER)
        .map(|(p, n)| (*p, *n))
        .collect();
    formed.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    let mut groups: Vec<(HashSet<NodeId>, usize)> = Vec::new();
    for ((a, b), n) in formed {
        if groups.iter().any(|g| g.0.contains(&a) && g.0.contains(&b)) {
            continue;
        }
        let joins = groups.iter().position(|g| {
            (g.0.contains(&a) && g.0.iter().all(|m| *m == a || strong(*m, b)))
                || (g.0.contains(&b) && g.0.iter().all(|m| *m == b || strong(*m, a)))
        });
        match joins {
            Some(i) => {
                groups[i].0.insert(a);
                groups[i].0.insert(b);
                groups[i].1 = groups[i].1.max(n);
            }
            None => groups.push((HashSet::from([a, b]), n)),
        }
    }
    for batch in groups.chunks(200) {
        db.write(|tx| {
            for (members, activations) in batch {
                let strength = 1.0 - (1.0 - RATE).powi(*activations as i32);
                let mut new = NewHyperEdge::new("Engram")
                    .prop("strength", f64::from(strength))
                    .prop("activations", *activations as i64)
                    .prop("origin", "coactivation");
                let mut sorted: Vec<_> = members.iter().copied().collect();
                sorted.sort();
                for m in sorted {
                    new = new.member(m, "member");
                }
                tx.create_hyperedge(NS, new)?;
            }
            Ok(())
        })?;
    }
    Ok(groups.len())
}

/// An event node joined by edges to each member of its chain: what an agent
/// can record today.
fn event_nodes(db: &Grafeno, chains: &[Chain]) -> grafeno::Result<()> {
    for batch in chains.chunks(200) {
        db.write(|tx| {
            for chain in batch {
                let event = tx.create_node(NS, NewNode::new("Event").text("Handled together"))?;
                for m in chain.members {
                    tx.create_edge(NS, NewEdge::new(event, "involves", m))?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[derive(Default)]
struct Score {
    complete: usize,
    found: usize,
    wrong: usize,
    first: usize,
    times: Vec<f64>,
}

impl Score {
    fn add(
        &mut self,
        chain: &Chain,
        owner: &HashMap<NodeId, usize>,
        at: usize,
        got: &[NodeId],
        ms: f64,
    ) {
        let found = chain.members.iter().filter(|m| got.contains(m)).count();
        self.found += found;
        if found == 3 {
            self.complete += 1;
        }
        if got.iter().any(|n| owner.get(n).is_some_and(|c| *c != at)) {
            self.wrong += 1;
        }
        if got.first() == Some(&chain.members[0]) {
            self.first += 1;
        }
        self.times.push(ms);
    }

    fn row(&mut self, what: &str, chains: usize) {
        self.times.sort_by(f64::total_cmp);
        let at = |p: usize| self.times[(self.times.len() * p / 100).min(self.times.len() - 1)];
        let pct = |n: usize, of: usize| 100.0 * n as f64 / of as f64;
        println!(
            "| {what} | {:.0} % | {:.0} % | {:.0} % | {:.0} % | {:.2} | {:.2} |",
            pct(self.complete, chains),
            pct(self.found, chains * 3),
            pct(self.wrong, chains),
            pct(self.first, chains),
            at(50),
            at(95),
        );
    }
}

enum Way {
    Recall(Option<Expansion>),
    Engrams(Completion),
}

fn measure(db: &Grafeno, chains: &[Chain], way: Way, what: &str) -> grafeno::Result<()> {
    let owner: HashMap<NodeId, usize> = chains
        .iter()
        .enumerate()
        .flat_map(|(i, c)| c.members.iter().map(move |m| (*m, i)))
        .collect();
    let read = db.begin_read()?;
    let mut score = Score::default();
    for (i, chain) in chains.iter().enumerate() {
        let q = query(format!("tell me {}", chain.words[0]));
        let started = Instant::now();
        let got: Vec<NodeId> = match &way {
            Way::Recall(expansion) => recall(&read, NS, &q.expand(expansion.clone()))?
                .into_iter()
                .map(|r| r.node.id)
                .collect(),
            Way::Engrams(how) => recall_with_engrams(&read, &q, *how)?,
        };
        let ms = started.elapsed().as_secs_f64() * 1_000.0;
        score.add(chain, &owner, i, &got, ms);
    }
    score.row(what, chains.len());
    Ok(())
}

fn main() -> grafeno::Result<()> {
    let count: usize = std::env::args()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    let deep = Expansion {
        depth: 2,
        ..Expansion::default()
    };
    for distractors in [2, 8] {
        println!("### {count} chains, {distractors} distractor notes per memory");
        println!();
        println!(
            "| Way | Whole chain | Chain found | Wrong members | Incident first | p50 ms | p95 ms |"
        );
        println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: |");

        let fresh = || -> grafeno::Result<(Grafeno, Vec<Chain>)> {
            let db = Grafeno::in_memory()?;
            let chains = build(&db, count, distractors)?;
            Ok((db, chains))
        };
        let ranked = Completion {
            bundle: false,
            min_strength: 0.2,
        };
        let bundled = Completion {
            bundle: true,
            min_strength: 0.2,
        };

        let (db, chains) = fresh()?;
        measure(
            &db,
            &chains,
            Way::Recall(Some(Expansion::default())),
            "recall, no engrams",
        )?;

        let (db, chains) = fresh()?;
        event_nodes(&db, &chains)?;
        measure(
            &db,
            &chains,
            Way::Recall(Some(deep.clone())),
            "event nodes, recall at depth 2",
        )?;

        let (db, chains) = fresh()?;
        state_engrams(&db, &chains, 0.5)?;
        measure(
            &db,
            &chains,
            Way::Engrams(ranked),
            "stated engrams, ranked below the seed",
        )?;
        measure(
            &db,
            &chains,
            Way::Engrams(bundled),
            "stated engrams, bundled after the seed",
        )?;

        let (db, chains) = fresh()?;
        let formed = learn(&db, &returned(&db, &chains, 1)?)?;
        measure(
            &db,
            &chains,
            Way::Engrams(bundled),
            &format!("learned from returned results, noise ×1, bundled ({formed} formed)"),
        )?;

        for (noise, min_strength) in [(1, 0.2), (3, 0.2), (3, 0.6)] {
            let (db, chains) = fresh()?;
            let formed = learn(&db, &used(&chains, noise))?;
            measure(
                &db,
                &chains,
                Way::Engrams(Completion {
                    bundle: true,
                    min_strength,
                }),
                &format!(
                    "learned from used results, noise ×{noise}, bundled, min strength {min_strength} ({formed} formed)"
                ),
            )?;
        }
        println!();
    }
    Ok(())
}
