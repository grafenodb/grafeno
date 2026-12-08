use std::collections::{HashMap, HashSet, VecDeque};

use grafeno::{
    Direction, EdgeFilter, Fusion, HyperEdgeId, Node, NodeId, ReadTx, Result, SearchMode, Timestamp,
};
use serde::Serialize;

/// How recall spreads relevance through the graph.
#[derive(Clone, Debug)]
pub struct Expansion {
    /// Hops to follow from each seed.
    pub depth: usize,
    pub direction: Direction,
    pub filter: EdgeFilter,
    /// Share of a seed's score passed on per hop, from 0 to 1.
    pub decay: f32,
    /// How many of the best direct matches are expanded.
    pub seeds: usize,
    /// How much well-connected nodes are damped, from 0 (not at all) up.
    /// The share passed along an edge is divided by
    /// `sqrt((1 + hubs × ln d₁) × (1 + hubs × ln d₂))`, where d₁ and d₂ are
    /// the edges of its two ends (counted up to 1 024): a node with one
    /// edge passes and receives the whole share, one with 1 000 edges about
    /// a third at `hubs` 1. A node linked to everything (the user, the
    /// current project, a common tag) then no longer ranks as relevant to
    /// everything.
    pub hubs: f32,
    /// Neighbors followed from each node at most (0: all): those the
    /// search found first, best first, then the newest.
    pub fanout: usize,
}

impl Default for Expansion {
    fn default() -> Self {
        Self {
            depth: 1,
            direction: Direction::Both,
            filter: EdgeFilter::any(),
            decay: 0.5,
            seeds: 5,
            hubs: 1.0,
            fanout: 100,
        }
    }
}

/// What a replaced memory's score is multiplied by, by default.
pub const SUPERSEDED_WEIGHT: f32 = 0.2;

/// The label that archived memories get: recall leaves them out by default.
pub const ARCHIVED: &str = "Archived";

/// How recall weighs a memory's importance and recency against its
/// relevance: `score × (1 + importance_weight × importance + recency_weight
/// × recency)`, where recency halves every `half_life_secs` since the last
/// access. With both weights at 0, relevance alone decides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ranking {
    pub importance_weight: f32,
    pub recency_weight: f32,
    pub half_life_secs: f64,
}

impl Default for Ranking {
    fn default() -> Self {
        Self {
            importance_weight: 0.5,
            recency_weight: 0.3,
            half_life_secs: 30.0 * 86_400.0,
        }
    }
}

/// What to recall. At least one of `text` and `embedding` should be set;
/// without them nothing matches.
#[derive(Clone, Debug)]
pub struct RecallQuery {
    pub text: Option<String>,
    pub embedding: Option<Vec<f32>>,
    pub limit: usize,
    /// Keep only nodes with at least one of these labels (empty: any label).
    pub labels: Vec<String>,
    /// Candidates taken from each index before fusing them.
    pub candidates: usize,
    /// Graph expansion; `None` disables it.
    pub expand: Option<Expansion>,
    /// Importance and recency weighting; `None` ranks by relevance alone.
    pub ranking: Option<Ranking>,
    /// Also return archived memories (label [`ARCHIVED`]).
    pub include_archived: bool,
    /// What the score of a memory another one replaced (a `supersedes`
    /// fact true now points at it) is multiplied by: 1 leaves it as it is,
    /// 0 puts it last. Who recorded either memory does not matter.
    pub superseded_weight: f32,
    /// A full-text index for the text, with its query language (16.6);
    /// without one, the node text, word by word.
    pub index: Option<String>,
    /// A vector index for the embedding (16.7); without one, the node
    /// embeddings.
    pub vector_index: Option<String>,
    /// Which of the text and the embedding to use: both when `None`, as
    /// given.
    pub mode: Option<SearchMode>,
    /// How the text and vector lists are put together: rank fusion with
    /// k = 60 by default.
    pub fusion: Fusion,
    /// Only these nodes (a palace's memories and what is around them,
    /// [`crate::reach`]): candidates are found among them, not taken from
    /// the whole namespace and filtered. `None`: the whole namespace.
    pub within: Option<std::sync::Arc<HashSet<NodeId>>>,
    /// Engram completion ([`crate::engram`]): the best direct matches bring
    /// back the other members of their engrams, right after them. `None`
    /// (the default) leaves engrams out.
    pub engrams: Option<EngramRecall>,
}

/// How recall follows engrams. Members come right after their seed, in the
/// seed's place in the ranking; the results are then cut to the limit, so
/// members take the places of the weakest matches. A seed never moves down
/// for its members, and no member goes before the first result.
#[derive(Clone, Debug, PartialEq)]
pub struct EngramRecall {
    /// Direct matches (text or vector) that bring back their engrams, best
    /// first.
    pub seeds: usize,
    /// Engrams weaker than this (strength decayed to now) are not followed:
    /// they faded. Chance pairs are kept out by `form_after`, not by this.
    pub min_strength: f32,
    /// Members brought back per seed at most, strongest engram first.
    pub max_members: usize,
    pub dynamics: crate::engram::Dynamics,
}

impl Default for EngramRecall {
    fn default() -> Self {
        Self {
            seeds: 5,
            min_strength: 0.3,
            max_members: 5,
            dynamics: crate::engram::Dynamics::default(),
        }
    }
}

impl Default for RecallQuery {
    fn default() -> Self {
        Self {
            text: None,
            embedding: None,
            limit: 10,
            labels: Vec::new(),
            candidates: 50,
            expand: Some(Expansion::default()),
            ranking: Some(Ranking::default()),
            include_archived: false,
            superseded_weight: SUPERSEDED_WEIGHT,
            index: None,
            vector_index: None,
            mode: None,
            fusion: Fusion::default(),
            within: None,
            engrams: None,
        }
    }
}

impl RecallQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    pub fn embedding(mut self, embedding: impl Into<Vec<f32>>) -> Self {
        self.embedding = Some(embedding.into());
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.labels.push(label.into());
        self
    }

    pub fn expand(mut self, expansion: Option<Expansion>) -> Self {
        self.expand = expansion;
        self
    }
}

/// Why a node was recalled. Ranks start at 1.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Signal {
    Text {
        rank: usize,
        score: f32,
    },
    Vector {
        rank: usize,
        similarity: f32,
    },
    Graph {
        seed: NodeId,
        hops: usize,
    },
    /// The boost from the memory's importance and recency (0 to 1 each).
    Memory {
        importance: f32,
        recency: f32,
    },
    /// Replaced by these memories (`supersedes`, true now): its score was
    /// multiplied by `weight`.
    Superseded {
        by: Vec<NodeId>,
        weight: f32,
    },
    /// Brought back by `seed`, a fellow member of `engram`, whose strength
    /// (decayed to now) was `strength`.
    Engram {
        engram: HyperEdgeId,
        seed: NodeId,
        strength: f32,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Recalled {
    pub node: Node,
    /// Fused score: comparable within one recall, not across queries.
    pub score: f32,
    pub signals: Vec<Signal>,
}

/// Whether `text` names a numbered part (an article, a chapter…): the
/// references [`grafeno::tokenize_with_references`] adds hold a `_`.
fn names_a_part(text: &str) -> bool {
    grafeno::tokenize_with_references(text)
        .iter()
        .any(|term| term.contains('_'))
}

/// Hybrid recall: text and vector search fused (by rank, or by weighted
/// scores), then graph expansion.
pub fn recall(read: &ReadTx, ns: &str, query: &RecallQuery) -> Result<Vec<Recalled>> {
    let mut scores: HashMap<NodeId, (f32, Vec<Signal>)> = HashMap::new();
    let use_text = query.mode != Some(SearchMode::Vector);
    let use_vector = query.mode != Some(SearchMode::Text);
    let mut text_hits: Vec<(NodeId, f32)> = Vec::new();
    if let Some(text) = query.text.as_ref().filter(|_| use_text) {
        text_hits = match &query.index {
            Some(index) => read
                .fulltext_search(ns, index, text, query.candidates, false)?
                .into_iter()
                .map(|hit| (hit.node, hit.score))
                .collect(),
            None => read
                .search_text(ns, text, query.candidates)?
                .into_iter()
                .map(|hit| (hit.node, hit.score))
                .collect(),
        };
        // With labels, their own best candidates join the list after the
        // others: a node of the label a crowd of others outscores is still
        // found, and the others still lead to it through the graph.
        if query.index.is_none() && !query.labels.is_empty() {
            let labeled = read.search_text_labeled(ns, text, query.candidates, &query.labels)?;
            append_new(
                &mut text_hits,
                labeled.into_iter().map(|h| (h.node, h.score)),
            );
        }
    }
    let mut vector_hits: Vec<(NodeId, f32)> = Vec::new();
    if let Some(embedding) = query.embedding.as_ref().filter(|_| use_vector) {
        let search = |filter: Option<grafeno::VectorFilter>| match (&query.vector_index, filter) {
            (None, None) => read.search_vector(ns, embedding, query.candidates),
            (index, filter) => read.vector_search(
                ns,
                embedding,
                &grafeno::VectorSearch {
                    index: index.clone(),
                    limit: query.candidates,
                    filter,
                    ..grafeno::VectorSearch::default()
                },
            ),
        };
        vector_hits = search(None)?
            .into_iter()
            .map(|hit| (hit.node, hit.score))
            .collect();
        // The labels' own nearest join after the others, as for the text.
        if !query.labels.is_empty() {
            let labeled = search(Some(grafeno::VectorFilter {
                labels: query.labels.clone(),
                ..grafeno::VectorFilter::default()
            }))?;
            append_new(
                &mut vector_hits,
                labeled.into_iter().map(|h| (h.node, h.score)),
            );
        }
    }
    // Kept to some nodes: their own best candidates, from all the text's
    // matches and the nearest of their vectors.
    if let Some(within) = &query.within {
        if let Some(text) = query.text.as_ref().filter(|_| use_text) {
            let all: Vec<(NodeId, f32)> = match &query.index {
                Some(index) => read
                    .fulltext_search(ns, index, text, usize::MAX, false)?
                    .into_iter()
                    .map(|hit| (hit.node, hit.score))
                    .collect(),
                None => read
                    .search_text(ns, text, usize::MAX)?
                    .into_iter()
                    .map(|hit| (hit.node, hit.score))
                    .collect(),
            };
            text_hits = all
                .into_iter()
                .filter(|(node, _)| within.contains(node))
                .take(query.candidates)
                .collect();
        }
        if let Some(embedding) = query.embedding.as_ref().filter(|_| use_vector) {
            vector_hits = nearest_within(read, ns, embedding, within, query)?;
        }
    }
    // A question that names a numbered part ("artículo 4", "Art. 20.1")
    // asks for that part: when the words find texts, they decide, and the
    // vectors (which hardly tell "artículo 4" from "artículo 40") are left
    // out rather than diluting them.
    if !text_hits.is_empty()
        && query.index.is_none()
        && query.text.as_deref().is_some_and(names_a_part)
    {
        vector_hits.clear();
    }
    for (index, (node, score)) in text_hits.iter().enumerate() {
        scores.entry(*node).or_default().1.push(Signal::Text {
            rank: index + 1,
            score: *score,
        });
    }
    for (index, (node, similarity)) in vector_hits.iter().enumerate() {
        scores.entry(*node).or_default().1.push(Signal::Vector {
            rank: index + 1,
            similarity: *similarity,
        });
    }
    // Both lists fused as asked, even when one is empty: a score means the
    // same whether or not the other list found anything.
    for (node, score) in grafeno::fuse(&text_hits, &vector_hits, SearchMode::Hybrid, query.fusion) {
        scores.entry(node).or_default().0 = score;
    }

    // A palace's rooms and loci arrange memories and are not memories:
    // unless asked for by label, they are neither returned nor a way from
    // one memory to another, so recall answers the same with a palace as
    // without one.
    let hidden = if query
        .labels
        .iter()
        .any(|label| crate::palace::STRUCTURE_LABELS.contains(&label.as_str()))
    {
        HashSet::new()
    } else {
        crate::palace::structure(read, ns)?
    };
    scores.retain(|id, _| !hidden.contains(id));

    if let Some(expansion) = &query.expand {
        let direct: HashMap<NodeId, f32> = scores
            .iter()
            .map(|(id, (score, _))| (*id, *score))
            .collect();
        let mut seeds: Vec<(NodeId, f32)> =
            direct.iter().map(|(id, score)| (*id, *score)).collect();
        sort_by_score(&mut seeds);
        seeds.truncate(expansion.seeds);
        let mut degrees = HashMap::new();
        // The best seed that reached each node: the graph lifts a node up to
        // just below it, never past it. Direct scores are close to one
        // another (by rank fusion), so a weak match next to the best one
        // would otherwise overtake it.
        let mut ceiling: HashMap<NodeId, f32> = HashMap::new();
        // What a node receives from several seeds adds up: being near
        // several matches is a reason to rank it, and damping keeps a hub
        // near all of them from collecting more than its share.
        for (seed, seed_score) in seeds {
            for (node, hops, share) in
                spread(read, ns, seed, expansion, &direct, &hidden, &mut degrees)?
            {
                let entry = scores.entry(node).or_default();
                entry.0 += seed_score * share;
                entry.1.push(Signal::Graph { seed, hops });
                let top = ceiling.entry(node).or_insert(0.0);
                *top = top.max(seed_score);
            }
        }
        for (node, top) in ceiling {
            let own = direct.get(&node).copied().unwrap_or(0.0);
            if let Some(entry) = scores.get_mut(&node) {
                // A node that matches better than its seed keeps its own
                // score; any other stays below the seed.
                entry.0 = own.max(entry.0.min(top * GRAPH_CEILING));
            }
        }
    }

    let mut ranked: Vec<(NodeId, f32)> = scores
        .iter()
        .map(|(id, (score, _))| (*id, *score))
        .collect();
    sort_by_score(&mut ranked);
    // The memory boost can reorder results (at most by its maximum factor),
    // so it is applied to a pool larger than the limit.
    let pool = if query.ranking.is_some() {
        query.limit.saturating_mul(5).max(100)
    } else {
        query.limit
    };
    let now = Timestamp::now();
    let mut out = Vec::new();
    for (id, mut score) in ranked {
        if out.len() >= pool {
            break;
        }
        let Some(node) = read.node(ns, id)? else {
            continue;
        };
        if !query.labels.is_empty() && !query.labels.iter().any(|label| node.has_label(label)) {
            continue;
        }
        // Community summaries answer broad questions (`overview`); recall
        // returns them only when asked for by label.
        if query.labels.is_empty() && node.has_label(crate::communities::COMMUNITY) {
            continue;
        }
        if query
            .within
            .as_ref()
            .is_some_and(|within| !within.contains(&id))
        {
            continue;
        }
        if !query.include_archived && node.has_label(ARCHIVED) {
            continue;
        }
        let mut signals = scores
            .remove(&id)
            .map(|(_, signals)| signals)
            .unwrap_or_default();
        // A memory something newer replaced goes down, whoever recorded
        // either.
        if query.superseded_weight < 1.0 {
            let by = superseders(read, ns, id, now)?;
            if !by.is_empty() {
                let weight = query.superseded_weight.max(0.0);
                score *= weight;
                signals.push(Signal::Superseded { by, weight });
            }
        }
        if let Some(ranking) = &query.ranking {
            let state = read.memory(ns, &node)?;
            let recency = state.recency(now, ranking.half_life_secs);
            score *= 1.0
                + ranking.importance_weight * state.importance
                + ranking.recency_weight * recency;
            signals.push(Signal::Memory {
                importance: state.importance,
                recency,
            });
        }
        out.push(Recalled {
            node,
            score,
            signals,
        });
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.node.id.cmp(&b.node.id)));
    if let Some(engrams) = &query.engrams {
        out = bundle_engrams(read, ns, query, engrams, out, &hidden, now)?;
    }
    out.truncate(query.limit);
    Ok(out)
}

/// The memories that replace `id` now (`supersedes` facts true at `now`).
fn superseders(read: &ReadTx, ns: &str, id: NodeId, now: Timestamp) -> Result<Vec<NodeId>> {
    Ok(read
        .neighbor_ids(
            ns,
            id,
            Direction::In,
            &EdgeFilter::any()
                .label(crate::knowledge::SUPERSEDES)
                .valid_at(now),
        )?
        .into_iter()
        .map(|(_, other)| other)
        .collect())
}

/// Puts the other members of the seeds' engrams right after their seed.
/// A member already ranked above its seed stays where it is; one ranked
/// below moves up. Members the query would not return (filtered by label,
/// outside `within`, archived, replaced, a palace's structure, unseen)
/// are left out.
fn bundle_engrams(
    read: &ReadTx,
    ns: &str,
    query: &RecallQuery,
    options: &EngramRecall,
    ranked: Vec<Recalled>,
    hidden: &HashSet<NodeId>,
    now: Timestamp,
) -> Result<Vec<Recalled>> {
    let seeds: Vec<NodeId> = ranked
        .iter()
        .filter(|r| {
            r.signals
                .iter()
                .any(|s| matches!(s, Signal::Text { .. } | Signal::Vector { .. }))
        })
        .take(options.seeds)
        .map(|r| r.node.id)
        .collect();
    if seeds.is_empty() || options.max_members == 0 {
        return Ok(ranked);
    }
    let position: HashMap<NodeId, usize> = ranked
        .iter()
        .enumerate()
        .map(|(i, r)| (r.node.id, i))
        .collect();
    // Members of each seed, strongest engram first: (member, engram,
    // strength).
    let mut members: HashMap<NodeId, Vec<(NodeId, HyperEdgeId, f32)>> = HashMap::new();
    for &seed in &seeds {
        let mut found: Vec<(NodeId, HyperEdgeId, f32)> = Vec::new();
        for engram in crate::engram::engrams_of(read, ns, seed, now, &options.dynamics)? {
            if engram.effective < options.min_strength {
                continue;
            }
            for &member in &engram.members {
                if member != seed && !found.iter().any(|(m, _, _)| *m == member) {
                    found.push((member, engram.id, engram.effective));
                }
            }
        }
        members.insert(seed, found);
    }
    let mut slots: Vec<Option<Recalled>> = ranked.into_iter().map(Some).collect();
    let mut placed: HashSet<NodeId> = HashSet::new();
    let mut out: Vec<Recalled> = Vec::with_capacity(slots.len());
    for i in 0..slots.len() {
        let Some(result) = slots[i].take() else {
            continue;
        };
        let id = result.node.id;
        let seed_score = result.score;
        placed.insert(id);
        out.push(result);
        let Some(found) = members.get(&id) else {
            continue;
        };
        let mut brought = 0;
        for &(member, engram, strength) in found {
            if brought >= options.max_members {
                break;
            }
            if placed.contains(&member) {
                continue;
            }
            let signal = Signal::Engram {
                engram,
                seed: id,
                strength,
            };
            let recalled = match position.get(&member) {
                // Ranked below its seed: moves up, with its own score.
                Some(&at) => match slots[at].take() {
                    Some(mut recalled) => {
                        recalled.signals.push(signal);
                        recalled
                    }
                    None => continue,
                },
                None => {
                    let Some(node) = read.node(ns, member)? else {
                        continue;
                    };
                    let excluded = hidden.contains(&member)
                        || (!query.labels.is_empty()
                            && !query.labels.iter().any(|label| node.has_label(label)))
                        || (query.labels.is_empty()
                            && node.has_label(crate::communities::COMMUNITY))
                        || query
                            .within
                            .as_ref()
                            .is_some_and(|within| !within.contains(&member))
                        || (!query.include_archived && node.has_label(ARCHIVED))
                        || !superseders(read, ns, member, now)?.is_empty();
                    if excluded {
                        continue;
                    }
                    Recalled {
                        node,
                        score: seed_score * GRAPH_CEILING * strength,
                        signals: vec![signal],
                    }
                }
            };
            placed.insert(member);
            out.push(recalled);
            brought += 1;
        }
    }
    Ok(out)
}

/// The nodes within `expansion.depth` hops of `seed`, in BFS order, each
/// with its distance and the share of the seed's score it receives (along
/// the first path found): `decay` per hop, damped at both ends of each edge
/// by their number of edges (see [`Expansion::hubs`]).
fn spread(
    read: &ReadTx,
    ns: &str,
    seed: NodeId,
    expansion: &Expansion,
    direct: &HashMap<NodeId, f32>,
    hidden: &HashSet<NodeId>,
    degrees: &mut HashMap<NodeId, usize>,
) -> Result<Vec<(NodeId, usize, f32)>> {
    // Negative (or NaN) would amplify hubs: read as 0.
    let hubs = expansion.hubs.max(0.0);
    let damping = |degree: usize| 1.0 + hubs * (degree.max(1) as f32).ln();
    let mut reached = HashMap::from([(seed, (0usize, 1.0f32))]);
    let mut queue = VecDeque::from([seed]);
    let mut out = Vec::new();
    while let Some(current) = queue.pop_front() {
        let (hops, share) = reached[&current];
        if hops >= expansion.depth {
            continue;
        }
        let mut entries = read.neighbor_ids(ns, current, expansion.direction, &expansion.filter)?;
        entries.retain(|(_, other)| !hidden.contains(other));
        degrees.insert(current, entries.len().min(DEGREE_CAP));
        let mut seen = HashSet::new();
        let mut next: Vec<NodeId> = Vec::new();
        for (_, other) in entries {
            if !reached.contains_key(&other) && seen.insert(other) {
                next.push(other);
            }
        }
        if expansion.fanout > 0 && next.len() > expansion.fanout {
            next.sort_by(|a, b| {
                let score = |id| direct.get(id).copied().unwrap_or(f32::NEG_INFINITY);
                score(b).total_cmp(&score(a)).then(b.cmp(a))
            });
            next.truncate(expansion.fanout);
        }
        let from = damping(degrees[&current]);
        for node in next {
            let to = if hubs > 0.0 {
                damping(degree(read, ns, node, expansion, hidden, degrees)?)
            } else {
                1.0
            };
            let passed = share * expansion.decay / (from * to).sqrt();
            reached.insert(node, (hops + 1, passed));
            out.push((node, hops + 1, passed));
            queue.push_back(node);
        }
    }
    Ok(out)
}

/// Nodes kept to at most this many are compared with the question's vector
/// one by one, exactly; more go through the vector index.
const EXACT_WITHIN: usize = 20_000;

/// The nearest of `within` to `embedding`, best first, as many as the
/// query's candidates.
fn nearest_within(
    read: &ReadTx,
    ns: &str,
    embedding: &[f32],
    within: &HashSet<NodeId>,
    query: &RecallQuery,
) -> Result<Vec<(NodeId, f32)>> {
    if within.len() > EXACT_WITHIN || query.vector_index.is_some() {
        let ask = query.candidates.saturating_mul(20).max(1_000);
        let found = match &query.vector_index {
            None => read.search_vector(ns, embedding, ask)?,
            Some(index) => read.vector_search(
                ns,
                embedding,
                &grafeno::VectorSearch {
                    index: Some(index.clone()),
                    limit: ask,
                    ..grafeno::VectorSearch::default()
                },
            )?,
        };
        return Ok(found
            .into_iter()
            .filter(|hit| within.contains(&hit.node))
            .take(query.candidates)
            .map(|hit| (hit.node, hit.score))
            .collect());
    }
    let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
    let query_norm = norm(embedding);
    let mut scored = Vec::new();
    for id in within {
        let Some(vector) = read.embedding(ns, *id)? else {
            continue;
        };
        if vector.len() != embedding.len() {
            continue;
        }
        let dot: f32 = vector.iter().zip(embedding).map(|(a, b)| a * b).sum();
        let denominator = norm(&vector) * query_norm;
        if denominator > 0.0 {
            scored.push((*id, dot / denominator));
        }
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.truncate(query.candidates);
    Ok(scored)
}

/// Adds to `list` the hits it does not have yet, after its own.
fn append_new(list: &mut Vec<(NodeId, f32)>, more: impl IntoIterator<Item = (NodeId, f32)>) {
    let have: HashSet<NodeId> = list.iter().map(|(id, _)| *id).collect();
    list.extend(more.into_iter().filter(|(id, _)| !have.contains(id)));
}

/// What share of the seed that reached it a node found through the graph
/// gets at most: just below the seed, so the memory the question matched
/// comes first and the one it leads to right after.
const GRAPH_CEILING: f32 = 0.999;

/// Damping counts a node's edges up to this many: past it, a node is a hub
/// either way, and counting the rest would read all of them.
const DEGREE_CAP: usize = 1_024;

/// The edges of `node` that expansion follows (up to [`DEGREE_CAP`]),
/// counted once per recall.
fn degree(
    read: &ReadTx,
    ns: &str,
    node: NodeId,
    expansion: &Expansion,
    hidden: &HashSet<NodeId>,
    degrees: &mut HashMap<NodeId, usize>,
) -> Result<usize> {
    if let Some(degree) = degrees.get(&node) {
        return Ok(*degree);
    }
    let degree = if hidden.is_empty() {
        read.degree(ns, node, expansion.direction, &expansion.filter, DEGREE_CAP)?
    } else {
        // Anchors do not make a memory a hub: its edges to a palace are
        // not counted.
        read.neighbor_ids(ns, node, expansion.direction, &expansion.filter)?
            .iter()
            .filter(|(_, other)| !hidden.contains(other))
            .count()
            .min(DEGREE_CAP)
    };
    degrees.insert(node, degree);
    Ok(degree)
}

/// Best first; ties broken by id so results are deterministic.
fn sort_by_score(items: &mut [(NodeId, f32)]) {
    items.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
}
