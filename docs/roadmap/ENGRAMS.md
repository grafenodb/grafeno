# Engrams: memories that are recalled together

Status: design, not started. No model runs in the engine for any of
this; everything below is counting, decay and graph reads.

## Goal

An engram, here, is the trace a group of memories leaves when they are
used together: a set of nodes that recall returns together, that grows
stronger each time it does, weaker when it is not used, and that can be
brought back whole from part of it. A question that finds one member of a
strong engram should be able to bring back the others, even when they share
no words with the question, no vector neighborhood and no edge.

That is the one thing recall cannot do today. It reaches what is *related*
(facts between nodes) and what is *similar* (words, vectors), but not what
is *used together*. An incident, the runbook that fixed it and the person
who knew which flag to flip may have nothing in common but the fact that
an agent kept needing the three at once.

## What exists

| Engram trait | Today | Where |
| --- | --- | --- |
| Strength of a trace | `importance` (0..1) and `accesses` per memory | `crates/grafeno/src/memory.rs` (`MemoryState`) |
| Use reinforces | `touch` adds an access and moves `last_access` | `WriteTx::touch`; HTTP and MCP `recall`/`context` with `touch` |
| Forgetting | recency halves every `half_life_secs` (30 days) at read time; weak memories found and archived | `Ranking`, `weak_memories`, `archive` (`grafeno-memory/src/maintenance.rs`) |
| Consolidation | groups found and summarized, summaries undone | `consolidation_groups`, `write_summary`, `undo_summary` |
| Association | the best direct matches pass a share of their score to their neighbors (`decay` 0.5 per hop, hubs damped, ceiling just below the seed) | `spread` and `GRAPH_CEILING` in `grafeno-memory/src/recall.rs` |
| Replacement | `supersedes` multiplies the old memory's score by 0.2 and keeps its history | `SUPERSEDED_WEIGHT`, `history` |
| Groups of nodes | hyperedges: one record, many participants in roles, an incidence index from node to its hyperedges, carried by replication, the change log, events, exports and merges | `crates/grafeno/src/hyperedge.rs`, `docs/hyperedges.md` |

What is missing: nothing records *which memories were used together*,
`touch` counts each memory alone, edges carry no weight that use can
change, and recall does not read hyperedges.

## Model

An engram is a **hyperedge** with the label `Engram`, its members as
participants in the role `member`, and these properties:

| Property | Meaning |
| --- | --- |
| `strength` | 0..1, the strength at `last_activation` |
| `activations` | how many times it was activated |
| `last_activation` | when |
| `origin` | `coactivation` (learned), `stated` (an agent made it) or `consolidation` (from a consolidation group) |

The strength that counts is computed at read time, as recency is today, so
forgetting costs no writes:

    effective = strength × 0.5 ^ ((now − last_activation) / half_life)

An activation moves it toward 1 by a fixed rate `r` (0.2 by default):

    strength ← effective + r × (1 − effective)

so a few activations make an engram strong, the next ones add less, and
it never passes 1.

**Why a hyperedge, not a node.** A node with `member_of` edges would work
with today's expansion, but the members would be two hops from each other
(the share would be squared), the engram node would compete with real
memories in results and count as an edge for hub damping and graph
algorithms, and an engram of 20 members would add 20 edges to every
member's neighborhood. A hyperedge is one record, is not returned as a
result, is outside ordinary patterns and algorithms, and the incidence
index gives a node's engrams in one range read. Merges already move
hyperedge participation, and exports, replication and the change log
already carry it.

The earlier measurement (`docs/hyperedges.md`, "Memory") found that event
nodes answered collective questions as well as hyperedges did. That was
about *returning* a group as an answer. Engrams are different: they are
never returned, only followed, and the benchmark below must show they
bring back what neither event nodes nor edges do.

Property history must stay off for the `Engram` label: strengths change on
every flush.

## Forming engrams

Three sources, all producing the same record:

1. **Learned from co-activation** (opt-in, `[engrams] learn = true`).
   - When a `recall` or `context` with `touch` returns its results, the
     members of the top `window` (5 by default) whose direct score is at
     least `min_score` (0.3) of the best's are *co-activated*.
   - The graph's own expansions don't count: only direct matches do.
     Otherwise engrams would just copy edges.
   - Each pair of them gets a count. That is 10 pairs for 5 results, kept
     in the namespace's state table (`put_state`, kind `engram-pairs`), with
     the time it was last seen.
   - A pair seen `form_after` (3) times within `half_life` becomes an
     engram, or joins the engram one of its two members is already in when
     that engram's other members co-occur with it too.
   - An engram already holding the co-activated members is activated
     instead.
   - Pairs not seen for `half_life` are dropped at the next flush, so the
     table stays small.
2. **Stated** by an agent: `engram_create` with the members and a reason,
   strength 0.5. For "these belong together", said once.
3. **From consolidation groups**: `consolidation_groups` already finds
   clusters of memories, so maintenance can offer each one as an engram
   (`origin: consolidation`) instead of, or beside, a summary.

**Writes stay off the read path.**
- Recall stays a read. Co-activations go into an in-memory accumulator
  per namespace.
- A background runner flushes them every `flush_secs` (10), on the
  leader, through the writer: pair counts, activations and new engrams in
  one transaction. This is the same way the text embedder runs today
  (`crates/grafeno-server/src/embeddings.rs`).
- In a cluster, a follower's recalls forward their co-activations with
  the `touch` they already send.
- A server that stops before a flush loses at most `flush_secs` of
  learning, never data.

## Recall: completing an engram

A new option on `RecallQuery`, beside `expand`:

```rust
pub struct EngramRecall {
    /// Share of a seed's score passed to the other members (0.5).
    pub share: f32,
    /// Engrams weaker than this are not followed (0.2).
    pub min_strength: f32,
    /// Members brought back per engram at most, strongest first (20).
    pub max_members: usize,
}
```

After direct scores and before graph expansion:

- **Seeds:** the same seeds as expansion (the best `seeds` direct
  matches) look up their engrams through the incidence index.
- **Score passed:** each other member of an engram at or above
  `min_strength` receives `seed_score × share × effective`. A member
  reached from several seeds adds up the same way graph shares do.
- **Ceiling:** the same `GRAPH_CEILING` rule caps every member just below
  the seed that reached it. A member that matches better on its own keeps
  its own score. This is the guard that kept graph neighbors from
  overtaking direct matches (the numbered-article test in
  `crates/grafeno-memory/tests/documents.rs`), and it applies here
  unchanged.
- **Skipped or weakened members:** archived members are skipped. A member
  superseded by another counts `SUPERSEDED_WEIGHT` of its share. A member
  the caller cannot read is skipped without saying it exists, as graph
  expansion does under collaborative memory.
- **Signal:** each member says why it came back, with a new signal
  `Signal::Engram { engram, seed, strength }`.

`None` by default until the benchmark shows a gain (see Measuring); then
the default becomes the measured setting. HTTP and MCP `recall` and
`context` take `engrams: true | {share, min_strength, max_members}`.

A separate read answers "what goes with this":
- `engrams_of(node)` returns a node's engrams, strongest first, with their
  members.
- `complete(nodes)` returns the members of the engrams that the given
  nodes share, ranked by how many of them each engram holds times its
  strength. That is pattern completion from a partial cue.

## Maintenance

- `weak_engrams`: engrams whose effective strength fell below 0.05, or
  that have fewer than two live (not archived) members. `dissolve` deletes
  them; like `weak_memories`, it proposes first and deletes on request.
- `maintain` reports engrams that overlap by more than 80% of their
  members, as candidates to merge.
- Forgetting or archiving a member detaches it (`OnHyperEdges::Detach`,
  which already deletes a hyperedge left with fewer than two nodes).
  Merging two members moves the participation, as merges already do.

## Surfaces

| Surface | Additions |
| --- | --- |
| Library (`grafeno-memory`) | `engram.rs`: model, effective strength, activation, `engrams_of`, `complete`, `weak_engrams`, `dissolve`; `EngramRecall` on `RecallQuery` |
| HTTP | `GET /v1/{ns}/engrams?node=`, `POST /v1/{ns}/engrams` (stated), `POST /v1/{ns}/engrams/complete`, `DELETE /v1/{ns}/engrams/{id}`; `engrams` on `recall` and `context` |
| MCP | tools `engrams` (for a node or a query), `engram_create`; `engrams` argument on `recall` and `context`; `maintain` reports weak and overlapping engrams |
| GQ | nothing new: `MATCH HYPEREDGE (e:Engram)` already reads them |
| Settings | `[engrams]`: `learn` (false), `window` (5), `min_score` (0.3), `form_after` (3), `rate` (0.2), `half_life_days` (30), `flush_secs` (10); every one by `grafeno config set engrams.<key>` |
| Status | `GET /v1/background` shows the engram runner: pairs held, engrams formed and activated, last flush |
| Studio | later: a member's engrams in the node panel, members outlined together in the graph |

## Measuring

Build the benchmark before the feature, as an example beside
`retrieval_quality` (`crates/grafeno-memory/examples/engram_quality.rs`):

- **Co-used, not related.** Chains of three or four memories that share
  no words, no vector neighborhood and no edge: an incident, the runbook
  that fixed it, the person who knew. A training phase recalls each chain
  as an agent would, a few times, with `touch`. The test phase asks from
  one member only.
  - Measure: whole chain returned, p50 and p95 latency, tokens.
  - Compare engrams off, on, and the event-node alternative (an event node
    joined to the chain by edges, as an agent could record it today).
- **Noise.** Recalls that return unrelated memories together by chance,
  for example two topics asked in one question. Measure how many wrong
  engrams form, and how much they cost the precision of later recalls.
- **No regression.** The existing benchmarks and tests must not move:
  `retrieval_quality`, the numbered-article test, the hyperedge recall
  experiment, and the RAG evaluation sets in `grafeno-rag/eval`, where
  engrams must change nothing when `learn` is off.

The default turns on only if the co-used chains gain clearly, noise stays
low, and nothing regresses. Otherwise engrams stay opt-in, and the
numbers go in `docs/benchmarks.md` either way.

## Phases

| Phase | Work | Estimate |
| --- | --- | --- |
| 0 | The benchmark above, with engrams stubbed as stated groups | 3 days |
| 1 | Model, effective strength, activation, stated engrams, `engrams_of`, `complete`, dissolve; library tests | 3–4 days |
| 2 | Recall completion: `EngramRecall`, signal, ceiling, supersedes, archive and permission rules; tests that a member never overtakes its seed | 3–4 days |
| 3 | Learning: accumulator, flush runner, pair table and its pruning, formation and joining rules, cluster forwarding; settings | 4–5 days |
| 4 | Maintenance (weak and overlapping engrams, consolidation groups as engrams), HTTP, MCP, status, docs in both languages | 3–4 days |
| 5 | Run the benchmark, decide the default, write the results | 2–3 days |

About four to five weeks in all. Phases 0 to 2 are useful on their own:
stated engrams with completion give agents "these go together" without
any learning.

## Risks and open questions

- **Learning from noise.** Co-activation records what the agent did, not
  what is true. `min_score`, `form_after` and decay are the guards, and
  the noise benchmark sizes them. An agent can always dissolve an engram.
- **Feedback loop.** An engram brings its members back, so they are
  co-activated again and grow stronger. To break the loop, only direct
  matches count as co-activation, never members that came back through
  engrams or graph expansion.
- **Write volume.** One flush per `flush_secs` per namespace, at most.
  The pair table is bounded by `window` pairs per recall and pruned by
  age. Watch it on a namespace with heavy recall traffic.
- **Shared namespaces.** In collaborative memory, two agents with
  different views co-activate different sets. Open question: one pair
  table per namespace, or one per agent. Per namespace is simpler, and
  completion already hides members a reader cannot see, so phase 3 starts
  there and the noise benchmark checks whether one agent's habits degrade
  another's recall.
- **The palace.** Rooms and engrams overlap in purpose (memories kept
  together). Keep them apart in phase 1. Later, `palace_review` could
  suggest a room for a strong engram whose members are scattered.
