# Engrams: memories that are recalled together

Status: phases 0 to 5 done. Phase 0 (the benchmark) changed how
engrams are learned and how recall brings them back (see Measuring).
Phase 1 is the library model, `grafeno_memory::engram`: stated engrams,
strength, activation, `engrams_of`, `complete`, `weak_engrams` and
`dissolve`, tested in `crates/grafeno-memory/tests/engrams.rs`. Phase 2
is completion in recall: `RecallQuery::engrams` (`EngramRecall`, off by
default) bundles members after their seed, with `Signal::Engram`, tested
in `crates/grafeno-memory/tests/engram_recall.rs`. Phase 3 is learning:
`learn` and `prune_pairs`, and `[engrams] learn` in the server, which
learns from `POST /v1/{ns}/touch` with `together: true`. Phase 4 is the
surfaces: `engrams` on recall and context over HTTP and MCP, the
`/v1/{ns}/engrams` routes, the MCP tools `used_together`,
`engram_create`, `engrams` and `engram_dissolve`, weak and overlapping
engrams in `maintain`, members released when a memory is deleted, and the
user guide ([engrams.md](../engrams.md), [engramas.md](../engramas.md)).
Phase 5 ran the engine's engrams on the benchmark with time between uses
and chose the defaults: `half_life_days` 90 and `min_strength` 0.3 (see
Measuring); learning and recall completion stay off by default.
Offering consolidation groups as engrams and per-namespace counts in the
status are left for later. No model runs in the engine for any of this;
everything below is counting, decay and graph reads.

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
every activation.

## Forming engrams

Three sources, all producing the same record:

1. **Learned from co-activation** (opt-in, `[engrams] learn = true`).
   - Memories the agent *used* in one task are *co-activated*: the ids it
     passes to `POST /v1/{ns}/touch` with `together: true` (phase 3), and
     in phase 4 the memories an MCP agent marks as useful within one
     task. What recall merely returned does not
     count: in phase 0, notes that matched as well as the members got
     into the counted window, and chains split or never formed.
   - A set larger than `window` (8 by default) is not counted: it says
     little about which of its memories belong together.
   - Every engram holding two or more of the set is activated.
   - Each pair of them gets a count, kept in the namespace's state table
     (kind `engram-pairs`), with the time it was last used together; a
     pair unused for `half_life` starts over.
   - A pair used `form_after` (4) times that no engram holds yet joins an
     engram one of its two members is in, when the other member was used
     that often with every member of it; otherwise it forms an engram of
     its own, with the strength its uses would have given it
     (`1 − (1 − rate)^count`).
   - `prune_pairs` deletes the counts unused for `half_life`, page by
     page (maintenance runs it in phase 4).
2. **Stated** by an agent: `engram_create` with the members and a reason,
   strength 0.5. For "these belong together", said once. Stating exactly
   the members of an engram that exists activates it instead of writing
   another; a subset or a superset is an engram of its own.
3. **From consolidation groups**: `consolidation_groups` already finds
   clusters of memories, so maintenance can offer each one as an engram
   (`origin: consolidation`) instead of, or beside, a summary.

**Writes stay off the read path.** Recall stays a read. Learning happens
in the write a `touch` already makes (`grafeno_memory::engram::learn`,
called by the server when `[engrams] learn` is on): pair counts,
activations and new engrams commit with the accesses, go to the leader
on a cluster like any write, and nothing is held in memory or lost on a
restart. The design first had an accumulator flushed by a background
runner; once learning came from explicit touches instead of every
recall, the write it needed was already there.

## Recall: completing an engram

A new option on `RecallQuery`, beside `expand`:

```rust
pub struct EngramRecall {
    /// Direct matches that bring back their engrams, best first (5).
    pub seeds: usize,
    /// Engrams weaker than this are not followed (0.3).
    pub min_strength: f32,
    /// Members brought back per seed at most, strongest engram first (5).
    pub max_members: usize,
    /// Half-life and rate, to decay strength to now.
    pub dynamics: Dynamics,
}
```

After ranking, before the results are cut to `limit`:

- **Seeds:** the best `seeds` direct matches (text or vector), after
  ranking, look up their engrams through the incidence index.
- **Bundled, not ranked:** the other members of each engram at or above
  `min_strength` come right after their seed, strongest engram first, up
  to `max_members` per seed; a member already above its seed stays where
  it is. The results are then cut to `limit`, so members take the places
  of the weakest matches. Phase 0 tried ranking members by a share of
  their seed's score, capped just below it as graph neighbors are: that
  works while direct matches are fewer than `limit`, and fails when they
  crowd the results (a member ranks after every match that ties its
  seed). Bundling brought whole chains back in both cases.
- **Order kept:** results keep their order among themselves; only
  members move, to just after their seed. The first result stays first,
  so the numbered-article test (`crates/grafeno-memory/tests/documents.rs`)
  cannot change; results after a seed move down by the members it
  brought, and the weakest fall past the limit.
- **Skipped members:** archived members are skipped, and so is a member
  superseded by another (its replacement comes instead when it is a
  member too). A member the caller cannot read is skipped without saying
  it exists, as graph expansion does under collaborative memory.
- **Signal:** each member says why it came back, with a new signal
  `Signal::Engram { engram, seed, strength }`.

`None` by default until it is measured on real usage (see Measuring).
HTTP and MCP `recall` and `context` take
`engrams: true | {min_strength, max_members}`.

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
- Deleting a member releases it first (`engram::release`, on every
  delete path of HTTP, MCP, batches, documents and consolidation): an
  engram left with fewer than two members goes, so engrams never block a
  forget. An archived member stays in the engram, recall leaves it out,
  and `weak_engrams` reports an engram with fewer than two live members.
  Merging two members moves the participation, as merges already do.

## Surfaces

| Surface | Additions |
| --- | --- |
| Library (`grafeno-memory`) | `engram.rs`: model, effective strength, activation, `engrams_of`, `complete`, `weak_engrams`, `dissolve`; `EngramRecall` on `RecallQuery` |
| HTTP | `GET /v1/{ns}/engrams?node=`, `POST /v1/{ns}/engrams` (stated), `POST /v1/{ns}/engrams/complete`, `GET /v1/{ns}/engrams/weak`, `DELETE /v1/{ns}/engrams/{id}`; `engrams` on `recall` and `context`; `together` on `touch` |
| MCP | tools `used_together` (in `core`), `engrams` (for a node, or completion from `nodes`), `engram_create`, `engram_dissolve` (`admin`); `engrams` argument on `recall` and `context`; `maintain` reports weak and overlapping engrams; `grafeno mcp --learn-engrams` for a local database |
| GQ | nothing new: `MATCH HYPEREDGE (e:Engram)` already reads them |
| Settings | `[engrams]`: `learn` (false), `window` (8), `form_after` (4), `rate` (0.2), `min_strength` (0.3), `half_life_days` (90); every one by `grafeno config set engrams.<key>`, read when the server starts |
| Status | `GET /v1/settings` shows `[engrams]`; counts of pairs and engrams per namespace later |
| Studio | later: a member's engrams in the node panel, members outlined together in the graph |

## Measuring

Phase 0 is done: `crates/grafeno-memory/examples/engram_quality.rs`,
with engrams stubbed in the example; results and limits in
[benchmarks](../benchmarks.md#engrams-phase-0-cratesgrafeno-memoryexamplesengram_qualityrs).
In short: stated engrams, and engrams learned from what the agent used,
brought back 100 % of the chains, which recall alone never did (0 %),
when members were bundled after their seed; ranked below the seed they
failed once direct matches crowded the results, as event nodes did.
Learning from returned results did not help. Repeated chance pairs
formed wrong engrams unless `min_strength` sat above their strength.
Latency did not move.

Phase 5 is done: `crates/grafeno-memory/examples/engram_defaults.rs`,
through the engine, with days between uses and between the last use and
the question
([benchmarks](../benchmarks.md#engrams-phase-5-cratesgrafeno-memoryexamplesengram_defaultsrs)).
With the first defaults (half-life 30 days, minimum 0.6) a stated engram
was never followed and learned ones were lost within a month without a
use; with half-life 90 days and minimum 0.3, stated engrams are followed
for a month and learned ones for three, and chance pairs used fewer times
than `form_after` form nothing. A chance pair used as often as
`form_after` is indistinguishable from a real engram, so `learn` stays
off by default. What phase 0 measures:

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
| 0 | The benchmark above, with engrams stubbed as stated groups (done 2026-12-08) | 3 days |
| 1 | Model, effective strength, activation, stated engrams, `engrams_of`, `complete`, dissolve; library tests (done 2026-12-08) | 3–4 days |
| 2 | Recall completion: `EngramRecall`, signal, bundling, supersedes, archive, label and permission rules; tests that seeds keep their places (done 2026-12-08) | 3–4 days |
| 3 | Learning: pair table and its pruning, formation and joining rules, in the touch's write; `[engrams]` settings (done 2026-12-08) | 4–5 days |
| 4 | Maintenance (weak and overlapping engrams), HTTP, MCP, docs in both languages (done 2026-12-08; consolidation groups as engrams and status counts deferred) | 3–4 days |
| 5 | Run the benchmark, decide the default, write the results (done 2026-12-08: half-life 90 days, minimum 0.3, learning and completion off by default) | 2–3 days |

About four to five weeks in all. Phases 0 to 2 are useful on their own:
stated engrams with completion give agents "these go together" without
any learning.

## Risks and open questions

- **Learning from noise.** Co-activation records what the agent did, not
  what is true. `window` and `form_after` are the guards; phase 0 showed
  a chance pair repeated as often as `form_after` forms a wrong engram,
  and phase 5 that keeping it out with `min_strength` also hid real
  engrams after a week without a use, so `min_strength` now only marks
  faded engrams. The guards should be checked against real usage. An
  agent can always dissolve an engram.
- **Agents that rarely touch or give feedback** learn nothing. Learning
  from what recall returned was the alternative, and phase 0 rules it
  out; stated engrams remain for those agents.
- **Feedback loop.** An engram brings its members back, the agent uses
  them, and they are co-activated again. That is reinforcement by use,
  as intended, but a wrong engram would feed itself the same way. To
  break the loop, a member that came back only through an engram counts
  as co-activated only when the agent marks it as helpful, not when it
  is merely touched with the rest. Done after phase 5: with learning on,
  recall and context mark such members (state kind `engram-brought`,
  one entry per member and engram, held a day); `learn` holds them back
  from that engram and its pairs, and `feedback` `useful` clears the
  marks. Rooms and loci are refused as members.
- **Write volume.** Only touches `together` write pairs, in their own
  write.
  The pair table grows by at most `window × (window − 1) / 2` pairs per
  co-activated set and is pruned by age. Watch it on a namespace with
  heavy traffic.
- **Shared namespaces.** In collaborative memory, two agents with
  different views co-activate different sets. Open question: one pair
  table per namespace, or one per agent. Per namespace is simpler, and
  completion already hides members a reader cannot see, so phase 3 starts
  there and the noise benchmark checks whether one agent's habits degrade
  another's recall.
- **The palace.** Rooms and engrams overlap in purpose (memories kept
  together). Keep them apart in phase 1. Later, `palace_review` could
  suggest a room for a strong engram whose members are scattered.
