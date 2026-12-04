# Advanced multi-agent collaborative memory

**Status: Phases 0 (audit and baseline), 1 (identity and presence), 2 (task leasing), 3 (task graph and resources), 4 (knowledge synchronization) and 5 (event distribution) done on 2026-12-02, 6 (collective working memory), 7 (MCP and tokens), 8 (distributed consistency and recovery), 9 (real integration) and 10 (documentation and stabilization) on 2026-12-03: the initiative is complete.**
This document is the source of truth of the initiative: every step done
or left is recorded here, in [Progress](#15-progress), with its date and
commit, as the work goes on. Nothing is marked done before its tests have
run.

The initiative lets several AI agents, of any provider, model, framework
or runtime, work at once on one shared space of knowledge in Grafeno:
persistent agent identity, exclusive task leases with fencing tokens,
resource reservations, knowledge that is replaced without losing its
history, contradictions kept until resolved, incremental synchronization
by cursor, individual and shared checkpoints, the mental palace as the
shared space, and the fewest tokens possible, over MCP, the HTTP API and
the SDK. Grafeno stays a general-purpose graph engine: it stores and
guards the coordination state, it does not run or orchestrate agents.

Four points come before the rest:

1. **Leases with fencing tokens**: no two agents ever own one task.
2. **Resource reservations**: two tasks do not change the same files or
   components at once (cooperative: clients check before they change).
3. **Differential context**: an agent does not pay tokens for knowledge it
   already holds.
4. **MCP tool profiles**: an agent does not pay tokens for tools it does
   not need.

## Contents

1. [Constraints](#1-constraints)
2. [Audit: what exists today](#2-audit-what-exists-today)
3. [Capability classification](#3-capability-classification)
4. [Baseline measurements](#4-baseline-measurements)
5. [Findings](#5-findings)
6. [Target architecture](#6-target-architecture)
7. [Collaborative graph model](#7-collaborative-graph-model)
8. [Contracts](#8-contracts)
9. [Decisions](#9-decisions)
10. [Risks](#10-risks)
11. [Phases, tasks and acceptance criteria](#11-phases-tasks-and-acceptance-criteria)
12. [Testing](#12-testing)
13. [Benchmarks](#13-benchmarks)
14. [Acceptance criteria of the initiative](#14-acceptance-criteria-of-the-initiative)
15. [Progress](#15-progress)

## 1. Constraints

- One engine: redb stays the only store. No external database, message
  queue, cache or any other mandatory service; no second storage engine.
- Reuse before building: nodes, edges, hyperedges, GQ, transactions, the
  group-commit writer, property indexes, BM25, HNSW, hybrid search, the
  change log, events, SSE, webhooks, accounts, keys, RBAC, namespaces,
  aliases, Raft, the MCP server and the tools over HTTP. A new structure
  needs a measurement showing the existing one costs too much.
- Optional and free when unused: a namespace that uses Grafeno only as a
  graph pays nothing measurable (no periodic task, no extra write, no
  extra index) for this feature.
- No AI model inside the engine: it never decides which claim is true;
  resolution is explicit, traceable and authorized.
- Compatibility: existing HTTP routes, MCP tools, SDK contracts, storage
  layouts and replication entries keep working; any change to a storage
  format, a replication protocol or a public contract is justified here
  first, with the compatible alternatives weighed.
- The server's clock is the only authority for expirations; an agent's
  clock never is.
- Measured, not assumed: no optimization without a measurement, no phase
  done without its tests, no simulated result presented as real.
- Docs and sources name no other company or product. The agent CLIs used
  in Phase 9 are named only in local test notes, never in docs or code.

## 2. Audit: what exists today

Verified in the code of `main` at `dd1a099` (Grafeno 0.7.1, 2026-12-02).

### 2.1 Crates

| Crate | Lines | What it holds that matters here |
| --- | ---: | --- |
| `grafeno-core` | 0.8k | `Node` (labels, props, `sources`, `created_at`, `updated_at`, `recorded_by`), `Edge` (bitemporal: `valid_from`/`valid_to`, `recorded_at`/`expired_at`, `recorded_by`), `HyperEdge` (roles), `Timestamp` |
| `grafeno` | 39.5k | redb store, `WriteTx`/`ReadTx`, group-commit `Writer` (interactive and bulk lanes), change log (`changes.rs`), event subscriptions with values (`subscriptions.rs`), per-namespace key-value `state` table, property / composite / full-text / vector indexes, constraints, accounts, roles and record policies (`access.rs`, `rights.rs`, `view.rs`), audit log, replication log, namespaces and aliases |
| `grafeno-memory` | 10.2k | recall (hybrid, `superseded_weight`, `palace`/`room`/`around` scope), context with token budget, knowledge (`supersedes`, `contradicts`, provenance), history (version lines through `supersedes`), checkpoints and `resume`, mental palace (palaces, rooms, loci, anchors, walk, enter, route, reflect), maintenance (weak memories, archive, duplicates, consolidation) |
| `grafeno-query` | 21.8k | GQ: parser, planner, executor, procedures, temporal functions, hyperedge patterns |
| `grafeno-server` | 26.8k | HTTP API (axum), MCP server (stdio and remote), tools over HTTP (`GET /v1/{ns}/tools`, `POST /v1/{ns}/tools/{name}`), atomic `/batch`, explicit transactions (16.4), SSE of the change log, webhooks, NDJSON ingestion with idempotency keys, accounts, keys (`own_only`), sessions, roles, grants, audit, metrics, cluster routing |
| `grafeno-raft` | 1.2k | Raft state machine |
| `grafeno-cluster` | 1.4k | Raft members: writes go to the leader, run once in a discarded transaction (`dry_run`), the effect is proposed as a replication entry and applied by every member the same way; groups (several Raft groups) |

### 2.2 Transactions and concurrency

- redb allows one write transaction at a time; reads are snapshots.
  Inside one `WriteTx`, a check followed by a write is atomic: no other
  write can interleave. This is the base of every guarantee below.
- The group-commit `Writer` (`writer.rs`) runs waiting writes one after
  the other in one transaction and commits once; each write sees the ones
  before it. A write may run twice (it is `Fn`), so a write must be
  deterministic in what it checks: a claim that checks state and then
  writes is safe to re-run.
- Explicit HTTP transactions (16.4) hold the writer from `BEGIN` to
  `COMMIT` (serializable), with idle and lifetime limits.
- `/v1/{ns}/batch` applies its operations in one transaction, all or
  none.
- There is **no optimistic version** on records: nodes have
  `updated_at` but no version number, and no API takes an expected
  version (no `If-Match`, no compare-and-set).

### 2.3 Time and versions of knowledge

- Edges and hyperedges are bitemporal (valid time and record time);
  `invalidate_edge` closes valid time, `retract_edge` closes record time.
  Nodes have only `created_at`/`updated_at`.
- Knowledge versions are lines of nodes joined by `supersedes` facts
  (`grafeno-memory/src/history.rs`, `knowledge.rs`), with a `reason`;
  recall multiplies the score of a replaced memory by `superseded_weight`
  (0.4.0); `contradicts` facts and the `contradictions` tool exist;
  `review`/`resolve_review` handle review queues.
- There is no version number per memory, no approval state, and no
  single operation that writes the new version, the `supersedes` fact and
  an event with a version check.

### 2.4 Identity, provenance and permissions

- Accounts, API keys and sessions authenticate; every write records the
  principal in `recorded_by` and, in the change log, `by` and `via`
  (`key:name`, `session:id`).
- A key with `own_only` may change only what it recorded (`Actor`).
- Roles hold privileges on the server, namespaces, labels and properties,
  with denials and record policies (14.2–14.4); rights are computed once
  per account and cached by generation.
- MCP access (`McpAccess`): allowed namespaces, read-only, actor.
- There is **no agent identity** distinct from the account: provider,
  model, runtime, session of the agent, capabilities and presence do not
  exist. Checkpoints take a free-text `agent` string that nothing checks.

### 2.5 Change log, events, SSE and webhooks

- Every commit appends, per namespace, one entry per changed record
  (`Change`: `seq`, `at`, `op`, node/edge/hyperedge id, labels, parts,
  `by`, `via`, optional values). Retention: on by default, 1 000 000
  entries and 7 days per namespace; a follower behind the window gets
  `gap: true`. Pages are filtered by the reader's rights and say where to
  continue (`through`).
- SSE streams the log; webhooks push it; `Events` wakes waiters on each
  commit (`watch` channel, shared, no polling per client).
- Event subscriptions (16.10) add before/after values to matching
  entries.
- Entries say *what record* changed, not *what happened* to it in the
  domain: there is no event type such as `task.claimed`, no entity
  version in the entry, and no filter by event type, task, room or
  project.

### 2.6 Checkpoints and the mental palace

- `checkpoint` saves a `Checkpoint` node (task, summary, done, next,
  decisions, files, `about`, agent, change log position) linked to the
  task's previous one (`follows`); `resume` returns the latest one and
  `tasks` lists them.
- `checkpoints()` finds a task's checkpoints by paging through **every**
  `Checkpoint` node of the namespace and comparing `task_key`: linear in
  the number of checkpoints.
- No commit, test results, blockers, lease, session or room in a
  checkpoint.
- Palaces, rooms, loci and anchors are nodes and edges; `palace_enter`
  packs a room's context within a token budget; recall and context keep
  to a palace or room (0.7.1).

### 2.7 MCP server

- Protocol versions 2025-06-18, 2025-03-26 and 2024-11-05; stdio and
  remote (the tools run on a server, as an account).
- 39 tools, all listed to every client except that a read-only access
  hides the writing ones. No profiles.
- Every JSON answer is sent twice: pretty-printed in `content` text and
  again in `structuredContent`.
- No notifications or subscriptions are sent to clients; following
  changes is by the `changes` tool (pull).

### 2.8 Distributed operation

- Writes go to the leader (followers forward or answer "busy, write to
  member N"); the leader runs the write once in a discarded transaction,
  replicates its effect and every member applies it. Writes are
  serialized on the leader, so a check-and-write in one write is atomic
  cluster-wide, and values computed by the write (a timestamp, a counter)
  are replicated as computed, not recomputed.
- Reads: local, `bounded` or `linearizable` (through the leader).
- The `state` table is replicated (`Touch::State`).

### 2.9 Maintenance

- `weak_memories` proposes, and `archive` labels, unimportant old nodes;
  it skips archived nodes and palace structure but **not** checkpoints,
  tasks or decisions still in force.
- `consolidate`, `merge`, duplicate detection and community summaries
  work on any memory node.

## 3. Capability classification

Legend: **I** implemented, **P** partly implemented, **O** needs
optimization, **E** needs extension, **M** missing.

| Capability | Class | Where / note |
| --- | --- | --- |
| Crate architecture | I | §2.1; the feature fits in `grafeno` (guards, counters), `grafeno-memory` (domain) and `grafeno-server` (MCP, HTTP, presence) |
| Nodes, edges, hyperedges | I | reused as is for tasks, leases, resources, knowledge |
| Transactions, atomic check-and-write | I | one `WriteTx`; group commit; leader serialization |
| Optimistic concurrency (expected version) | M | no version on records (§2.2) |
| Temporal semantics | P | bitemporal edges; nodes only created/updated |
| Memory provenance | I | `sources`, `recorded_by`, change log `by`/`via` |
| User and key identity | I | accounts, keys, sessions, `own_only` |
| Agent identity (provider, model, runtime, sessions, capabilities) | M | §2.4 |
| Agent presence (heartbeat) | M | — |
| Permissions (RBAC, labels, properties, policies) | I | needs new acts for claim, hand-off, supersede, resolve (E) |
| Task leasing, fencing tokens | M | — |
| Resource reservations | M | — |
| Task graph, dependencies, cycle detection | P | edges and algorithms exist; no task semantics, no eligibility index |
| Knowledge supersession | P | `supersedes` + recall weight; no version check, no atomic version+event, no approval state (E) |
| Contradictions and evidence | P | `contradicts`, `contradictions`, `review`; no explicit authorized resolution of a conflict (E) |
| Change log | I | needs domain event types, entity version, filters (E) |
| Incremental sync with cursors | P | `changes(since)`, gaps, rights filtering; no scope/type filters, no persistent cursors per agent (E) |
| SSE, webhooks, commit notification | I | reused as transports |
| MCP notifications to clients | M | not needed: pull by cursor (§9 D11) |
| Checkpoints and resume | P | no lease, session, commit, tests, blockers, room (E); lookup by task scans all checkpoints (O) |
| Mental palace | I | `palace_enter` can take collaboration sections (E) |
| Recall and context with budget | I | reused for task context |
| Versioning of entities | M | no per-entity version number |
| Entity resolution | I | names table; reused for agent and task names |
| Consolidation and maintenance | P | may archive checkpoints and tasks (O, risk R7) |
| Indexes and statistics | I | property and composite indexes reused for task eligibility |
| Benchmarks | I | criterion `engine`, many examples; none for collaboration (E) |
| Resource limits | P | writer queue, transaction limits, query limits; no per-agent limits (E) |
| MCP tools | P | 43 tools, no profiles, pretty JSON twice (O) |
| Replication and distributed consistency | I | leader-serialized writes give cluster-wide atomicity; presence is per member (§9 D5) |
| Tools over HTTP | I | `/v1/{ns}/tools/{name}`, reused for every new tool |
| GQ over collaborative entities | P | GQ reads anything; GQ writes could bypass lease rules (R2) |

## 4. Baseline measurements

Before any change, on `dd1a099`. The Windows host refuses to run any
newly built binary (Application Control, os error 4551), so every build,
test and measurement of this initiative runs in Docker:
`rust:1.99.1-bookworm`, 8 CPUs given to the container, on the same
laptop (AMD Ryzen 7 7435HS, 16 threads, 32 GB, Docker Desktop on
Windows 11), release builds, the database files on the container's own
disk. Comparisons are only made between runs in that environment.

Other containers (unrelated services) were running on the same Docker
host during the runs: numbers vary by about ±20 % and only larger
differences count.

### 4.1 Engine (`cargo bench -p grafeno --bench engine`)

Databases in memory (no fsync); criterion, median with its interval.
These are the numbers every later phase is compared with, with
collaboration off and on.

| Operation | Baseline (`dd1a099`) | Phase 2 (guard on) |
| --- | ---: | ---: |
| Write 100 nodes with text in one transaction | 11.5 ms (10.7–12.3) | 9.01 ms (8.87–9.16) |
| Write 1 node with text and a 64-d vector (2k nodes) | 3.34 ms (3.18–3.45) | 3.18 ms (3.06–3.26) |
| Write 1 edge (own transaction) | 115 µs (109–121) | 103 µs (101–104) |
| Get a node (10k nodes) | 0.77 µs | 0.74 µs |
| Neighbors, both directions (10k nodes, 40k edges) | 24.1 µs | 14.7 µs |
| k-hop, depth 2 | 10.2 µs | 8.84 µs |
| Shortest path, at most 6 hops | 1.84 ms | 1.67 ms |
| BM25, 3-word query, top 10 (10k notes) | 223 µs | 226 µs |
| HNSW top 10, 10k × 128-d, `ef` 32 / 64 / 128 | 0.57 / 0.98 / 1.73 ms | 0.52 / 0.93 / 1.64 ms |

### 4.2 Collaboration baseline (`examples/collab_baseline.rs`)

`cargo run --release -p grafeno-server --example collab_baseline -- 1000`

**MCP exposure.** `tools/list` holds 39 tools in 42 822 bytes, about
**10 700 tokens** (estimate: bytes / 4, not a tokenizer count), sent to
every client at the start of every session. Largest definitions:
`remember` 3 213 bytes, `palace_walk` 2 205, `recall` 2 057,
`palace_reflect` 2 022, `relate` 2 019; median 879.

**MCP answers** (bytes of the `content` text / of `structuredContent`;
a client receives both today):

| Answer | Text | Structured | Both |
| --- | ---: | ---: | ---: |
| `checkpoint` | 69 | 60 | 129 |
| `resume` | 517 | 374 | 891 |
| `changes`, nothing new | 86 | 65 | 151 |
| `changes`, 20 entries | 5 717 | 3 650 | 9 367 |
| `palace_enter`, budget 1 500, 30 memories in the room | 8 037 | 6 866 | 14 903 |

Pretty-printing makes the text 14–57 % larger than the same JSON compact,
and the JSON is then sent a second time.

**Claiming tasks with today's primitives.** 200 tasks, agents as
threads, each walking the tasks from its own offset and trying the ones
it reads as pending, through the group-commit writer, database file with
immediate durability. *Claims/s* is successful claims over the run's
wall time (every agent's reads of tasks already taken included);
latency is per attempt.

| Agents | Way | Claims/s | p50 ms | p95 ms | p99 ms | Owners recorded | **Duplicate owners** |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | read-then-write | 669 | 1.24 | 3.40 | 4.58 | 200 | 0 |
| 1 | one transaction | 681 | 1.28 | 2.91 | 3.33 | 200 | 0 |
| 10 | read-then-write | 3 366 | 2.53 | 5.69 | 8.87 | 989 | **789** |
| 10 | one transaction | 717 | 2.61 | 5.31 | 7.57 | 200 | 0 |
| 50 | read-then-write | 4 477 | 8.10 | 15.02 | 16.19 | 363 | **163** |
| 50 | one transaction | 2 711 | 6.30 | 13.66 | 16.21 | 200 | 0 |
| 100 | read-then-write | 3 648 | 8.96 | 14.48 | 15.90 | 294 | **94** |
| 100 | one transaction | 2 619 | 9.26 | 25.27 | 27.84 | 200 | 0 |
| 500 | read-then-write | 720 | 18.02 | 58.18 | 60.78 | 290 | **90** |
| 500 | one transaction | 449 | 16.60 | 117.92 | 131.01 | 200 | 0 |
| 1 000 | read-then-write | 476 | 14.99 | 46.53 | 50.80 | 407 | **207** |
| 1 000 | one transaction | 230 | 12.44 | 144.91 | 175.51 | 200 | 0 |

A client that reads and then writes (REST `GET` then `PATCH`) gives one
task to several agents as soon as there are two of them; a check and a
write in one transaction never does, at any scale, and is what Phase 2
builds on. Its tail latency grows with the agents waiting for the one
writer (p99 175 ms with 1 000): that is the number Phase 2 must keep or
improve. Its "claims/s" is lower only because it records no false
claims.

**Presence as a graph write per heartbeat** (each agent updating its
node as fast as it can): 4 164 heartbeats/s with 10 agents, 14 677 with
100, 25 690 with 1 000. With 1 000 agents beating every 10 s that is 100
writes/s, a durable commit and a change log entry each, for no lasting
information, and at the rate above it takes the writer whole: presence
stays out of the graph (D5).

## 5. Findings

- **F1. Atomic claims are already possible, but only by accident.** A
  check-and-write inside one write transaction (a GQ
  `MATCH … WHERE … SET`, a `/batch` with a condition, or the engine API)
  is atomic, also on a cluster; a client doing `GET` then `PATCH` is not.
  Nothing gives a lease, an expiry or a fencing token, and nothing stops a
  generic write from changing a task another agent owns.
- **F2. No version numbers.** Without them there is no expected-version
  check and no differential context ("I know `decision-001` at v3").
- **F3. The change log says which record changed, not what happened.**
  A follower must read the record to learn that a task was claimed or a
  decision superseded; a domain event type and the entity's version in
  the entry fix that, compatibly (optional serde fields).
- **F4. Checkpoint lookup is linear** in the namespace's checkpoints.
- **F5. MCP exposure is heavy**: every client gets all 39 tools, about
  10 700 tokens (estimate), and every JSON answer is sent twice, the text
  pretty-printed (§4.2).
- **F6. Maintenance can archive coordination state** (checkpoints, tasks,
  decisions in force) as weak memories.
- **F7. Presence written to the graph would cost a durable write per
  heartbeat** (§4.2): presence must live in memory.
- **F10. The memory tools over HTTP refuse to run on a cluster**
  (`tool_server`: "the memory tools do not run on a cluster yet") and for
  callers with per-label or per-record rights. Collaboration tools share
  that path, so on a cluster they are reachable only once Phase 8 routes
  tools through the leader.
- **F9. Read-then-write claims are unsafe at any concurrency** (§4.2:
  789 duplicate owners for 200 tasks with 10 agents); one-transaction
  claims are safe at every scale measured (0 duplicates up to 1 000
  agents), with a p99 that grows with the queue for the single writer.
- **F8. The `state` table** (per-namespace key-value, transactional,
  replicated, backed up, not exported, invisible to GQ) is the right home
  for counters (fencing tokens) and for small operational indexes; it
  exists already.

## 6. Target architecture

Collaborative memory is an optional extension of graph memory, enabled
per namespace. Conceptually:

```
Graph memory engine
├── semantic, episodic and working memory   (exists: grafeno-memory)
├── mental palace                           (exists)
└── collaborative memory                    (new, optional)
    ├── agent identity and sessions   → nodes (:Agent), session records
    ├── agent presence                → in-memory registry in the server
    ├── task coordination and leasing → task nodes + guarded transitions
    ├── resource reservation          → resource nodes + reservation records
    ├── knowledge versioning          → version numbers + `supersedes`
    ├── conflicts and evidence        → `contradicts`, `supports`, resolutions
    ├── event distribution            → change log entries with event types
    ├── context synchronization       → cursors, filters, `known` versions
    └── collective checkpoints        → extended `Checkpoint` nodes
```

Where each piece lives:

| Piece | Crate | Why |
| --- | --- | --- |
| Guard for protected entities, fencing counter, event type on log entries, entity versions | `grafeno` | must hold for every write path (GQ, REST, batch, transactions, replication) |
| Tasks, leases, resources, knowledge versions, sync, checkpoints, palace sections | `grafeno-memory` (`collab` module) | domain logic on top of `WriteTx`/`ReadTx`, like palace and checkpoints |
| Presence registry, MCP tools and profiles, HTTP exposure, configuration | `grafeno-server` | process state, transports and policy |

No second store, no new process, no periodic task unless a namespace has
collaboration enabled.

## 7. Collaborative graph model

The model reuses labels with the same meaning where Grafeno already has
them (`Checkpoint`, `Decision`, `Evidence`, `Task` as a memory kind,
`supersedes`, `contradicts`, `follows`, `about`, `anchored_at` through
palace anchors) and adds only what is missing. Proposed, to confirm at
the start of each phase:

| Entity | Shape | Identified by |
| --- | --- | --- |
| Agent | node `:Agent` (`agent_id`, provider, model, runtime, capabilities, account) | engine marker (D3) + unique `agent_id` per namespace |
| Agent session | record in `state` (`collab.session`), not a node: many, short-lived | session id bound to the authenticated credential |
| Task | node `:Task` with `status`, `priority`, `requires` (capabilities), `version`, lease fields | engine marker + unique task key |
| Task lease | fields on the task node (`lease`, `owner`, `session`, `fence`, `expires_at`) + history entries | lease id; fencing token |
| Dependency | edge `depends_on` (task → task), `required` or optional | — |
| Resource | record in `state` (`collab.resource`) with its holds; not projected (D12) | unique key per namespace |
| Reservation | a hold in the resource's record, bound to a task's lease (fencing token); listed in the task's projection (`resources`) | resource key + task |
| Knowledge version | existing memory node + `version` + `supersedes` edge | node id + version |
| Conflict | existing `contradicts` edge + resolution properties | edge id |
| Checkpoint | existing `:Checkpoint` node, extended | node id |

Collaborative entities carry an engine-reserved marker so that a user's
own `:Task` or `:Agent` nodes are never mistaken for them and generic
writes cannot forge or alter them (D3).

## 8. Contracts

Compact by default, stable names, `detail` = `compact` | `standard` |
`full`. Examples, to be fixed in each phase:

```json
// task_claim
{"task": "task-001", "lease_seconds": 900, "expected_version": 3}
{"ok": true, "id": "task-001", "lease": "l-7f3a", "fence": 42, "expires_at": "2026-12-02T10:15:00Z", "v": 4}
{"ok": false, "id": "task-001", "error": "unavailable", "owner": "backend-agent", "expires_at": "…"}

// task_release
{"task": "task-001", "lease": "l-7f3a", "fence": 42, "reason": "quota_exhausted", "checkpoint": "…"}
{"ok": true, "id": "task-001", "status": "pending", "v": 5}

// context_sync
{"cursor": "1042", "limit": 20, "scope": {"palace": "Grafeno"}, "known": {"decision-001": 3}}
{"cursor": "1045", "changes": [{"seq": 1043, "type": "knowledge.superseded", "id": "…", "v": 2}], "more": false}
{"cursor": "1045", "changes": []}
```

## 9. Decisions

- **D1. Atomicity from the single writer.** Every protected transition
  (claim, renew, release, complete, fail, block, unblock, cancel, hand
  off, reserve, supersede, resolve) is one function run inside one
  `WriteTx`: it reads the current state, checks identity, session, lease,
  fencing token, expected version, expiry and rights, and writes. redb's
  single writer (and the leader on a cluster) makes it atomic; the
  group-commit writer may run it twice, which is safe because it checks
  before writing. No locks of our own.
- **D2. Fencing tokens from a per-namespace counter in `state`**,
  incremented inside the claiming transaction: monotonic across owners,
  restarts (it is durable) and leader changes (it is replicated as the
  leader computed it).
- **D3. Protected entities.** Collaborative nodes carry an engine marker;
  the engine refuses generic writes (GQ, REST, batch, import) that create,
  change or delete marked nodes or set the marker, unless the write runs
  inside a collaboration transition. GQ can read them like any node.
  _To confirm in Phase 2 (form of the marker)._
- **D4. Expiry is evaluated lazily** on every claim and every protected
  operation, against the server's clock, so correctness never depends on
  a sweeper; a sweeper only emits `task.expired` events and runs only
  while a namespace has active leases.
- **D5. Presence is in memory**, per server process: no node, edge, log
  entry or durable write per heartbeat. Registering an agent or opening
  and closing a session is durable; a heartbeat is not. On a cluster each
  member knows the agents connected to it; `agent_list` asks the members
  (documented, Phase 8). _Decided in Phase 8: every tool call is run by
  the leader, so presence is the leader's; after a change of leader the
  new one knows an agent again at its next heartbeat, from the session's
  replicated record (§11, Phase 8)._
- **D6. Event types travel in change log entries** (an optional `event`
  field and the entity's `v`): no second log. Optional serde fields keep
  old entries, old readers and replication compatible.
- **D7. Versions** are a `version` property maintained by the
  collaboration transitions on protected entities and knowledge versions;
  ordinary nodes are not touched. _Revised in Phase 4: a memory's
  version is read from its line of `supersedes` facts, not stored, so
  facts written by other means count too; protected records (agents,
  tasks) keep a stored version._
- **D8. Task eligibility uses an index**, not a scan: a composite
  property index on (status, priority) of tasks, or a `state` queue,
  whichever the Phase 3 measurement favors. _Decided in Phase 3: the
  `state` queue `collab.ready`, kept by the transitions themselves (§11,
  Phase 3; §13)._
- **D9. MCP profiles** (`memory`, `collaboration`, `admin`, `read-only`,
  combinable) select the tools listed and callable; the default stays all
  current tools for compatibility; new tools only appear in profiles that
  ask for them.
- **D10. Compact JSON for new tools**: `content` text is compact JSON
  (not pretty) and `structuredContent` carries the same object, as MCP
  2025-06-18 asks for compatibility with text-only clients; existing
  tools keep their answers unless asked (`detail`).
- **D11. No server-initiated MCP notifications**: the clients to test do
  not consume them reliably; incremental sync by cursor through tools is
  the portable path. SSE and webhooks stay for HTTP clients.
- **D12. Resources are state records, not graph nodes.** A reservation
  is short-lived and frequent; projecting it would add a node or edge
  write per reservation and per release. The task's projection lists the
  resources it holds (`resources`), which is what GQ and recall need.

## 10. Risks

| # | Risk | Mitigation |
| --- | --- | --- |
| R1 | A lease transition run twice by group commit writes twice | transitions check state first; tests run them through the `Writer` |
| R2 | GQ, REST or batch writes bypass lease rules | D3 guard in the engine, tests for each path |
| R3 | Clock skew between agents and server | server clock only (D4); leases in seconds; tests with expired leases |
| R4 | Leader change during a claim | the claim is one replicated entry; fencing counter replicated; Phase 8 tests |
| R5 | Presence lost on restart | presence is advisory; leases, not presence, give ownership |
| R6 | Change log growth from routine renewals | renewals append no domain event unless audit is asked (spec §14) |
| R7 | Maintenance archives coordination state | maintenance skips protected entities and checkpoints in use (Phase 6) |
| R8 | Memory poisoning or prompt injection through shared memories | memories are data: tools return them as data, with provenance; resolution needs rights |
| R9 | Token estimates presented as counts | every estimate says "estimate (bytes/4)"; real counts only from clients that give them |
| R10 | Windows host blocks new binaries | all builds and measurements in Docker (§4) |

## 11. Phases, tasks and acceptance criteria

### Phase 0 — Audit and baseline — **done 2026-12-02**

Tasks: audit (§2–3), reusable components, technical design (§6–9),
initial benchmarks (§4), contracts (§8).
Acceptance: every capability of the specification classified; the
baseline measured and recorded; this document committed.

### Phase 1 — Identity and presence — **done 2026-12-02**

Tasks: `:Agent` identity bound to the authenticated account; sessions
bound to the credential; declared capabilities; in-memory presence with
configurable expiry; `agent_register`, `agent_heartbeat`, `agent_list`,
`agent_disconnect` (consolidated where it reads well).
Acceptance: one agent, several sessions; an agent cannot register or act
as another account's agent; a heartbeat writes nothing durable
(measured); losing presence keeps identity and contributions; tests.

What was built:

- `grafeno-memory::collab::identity`: `register`, `agent`, `agents`,
  `session`, `check_session`, `end_session`. The authoritative records
  are in `state` (`collab.agent` by `agent_id`, `collab.session` by
  session id); the `:Agent` node (`collab: "agent"`, `agent_id`,
  `account`, provider, model, runtime, capabilities, `version`) is a
  projection, recreated if deleted by hand. An agent is bound to the
  principal that registered it: `account:<name>` for an authenticated
  account (whatever key or session it uses), `as:<name>` for a local MCP
  process started `--as`, `token` for the server's token. Sessions record
  the credential (`key:<name>`, `session:<id>`) and what the agent
  declared when they opened; at most `max_sessions_per_agent` (16) stay
  open per agent, the oldest is closed (`evicted`) for a new one.
- `grafeno-memory::collab::presence`: a bounded in-memory map per
  namespace (`max_present`, 10 000), the server's monotonic clock, expiry
  (`presence_secs`, 60) evaluated when read or written, nothing in the
  background. A heartbeat of a present session takes no transaction; of
  one not present (a restart) it reads the session record once.
- `grafeno-server::collaboration`: `[collaboration]` settings
  (`enabled`, `presence_secs`, `max_present`, `max_sessions_per_agent`;
  settable with `grafeno config set collaboration.<key>`), and the
  process's presence, shared by every request and by the MCP tools.
- MCP tools (compact answers, D10): `agent_register` (also takes up an
  open `session`), `agent_heartbeat`, `agent_list` (present sessions, or
  `all` registered agents), `agent_disconnect`. `agent_status` of the
  specification is `agent_list` with `agent`.
- Tool profiles (first part of D9, needed so the new tools cost nothing
  to clients that do not use them): `memory` (default: the 39 tools as
  before), `collaboration`, `all`, `read-only`; `grafeno mcp --profile`,
  `GRAFENO_MCP_PROFILE`, `GET /v1/{ns}/tools?profile=`. A tool outside
  the server's profile is refused, not run. Over HTTP every tool the
  caller's rights allow can be called; listing without `profile` is
  unchanged.
- Tests: 5 unit tests of identity, 2 of presence
  (`grafeno-memory`), 5 integration tests (`tests/collaboration.rs`:
  profiles, register/beat/resume/disconnect with 0 commits for 200
  heartbeats, another principal refused for the agent and its session,
  presence restored after a restart from the session record, the same
  over HTTP with two keys and the projection read with GQ). All 65 test
  suites of `grafeno-memory` and `grafeno-server` pass.

Not done in Phase 1, on purpose: `agent.connected`/`agent.disconnected`
events (Phase 5, with the other domain events); presence across cluster
members (Phase 8); generic writes to `:Agent` projections are not refused
yet (the D3 guard comes with Phase 2) — they cannot change an identity,
which lives in `state`.

### Phase 2 — Task leasing — **done 2026-12-02**

Tasks: task records, D1–D4, claim, renew, release (with reason and
checkpoint), complete, fail, cancel, expiry, fencing tokens, idempotent
release, history of leases, guard against generic writes.
Acceptance: concurrent claims (1–1 000 agents) never yield two owners;
a stale lease or fence is refused for every protected operation; a late
release does not touch a later lease; every transition tested;
throughput and latency measured against the baseline.

What was built:

- **Engine guard (D3)**: `grafeno::PROTECTED` = `@collab` (properties
  starting with `@` are the engine's own). A node or edge carrying it is
  written only inside `WriteTx::collaborative(..)`; any other write that
  would create one, change one (properties, labels, text, embedding),
  delete one or set the mark is refused with `Forbidden`. The check sits
  in `allow_node`/`guard_node_for` and their edge twins, so it covers GQ,
  REST, `/batch`, explicit transactions and the memory tools alike;
  applying a replicated entry, rebuilding indexes and `restore_node`
  (owner-only imports) are not checked. Reading is not restricted. The
  `:Agent` projections of Phase 1 now carry the same mark.
- **`grafeno-memory::collab::tasks`**: `create`, `get`, `list` (paged by
  key, filtered by status at a given time), `history`, `claim`, `renew`
  (with `start` → `in_progress`), `end` (`Release` → pending, `Complete`,
  `Fail`), `cancel` (creator or administrator), `check_lease` (for later
  phases: checkpoints, resources), `expire_due`, `next_expiry`,
  `last_fence`. Statuses: pending, reserved, in_progress, blocked (used
  from Phase 3), completed, failed, cancelled.
- **State** (`state` table, invisible to GQ, replicated):
  `collab.task` (the record), `collab.task.event` (history, one entry per
  transition), `collab.expiry` (leases by expiry time), `collab.fence`
  (the namespace's last fencing token). The `:Task` node (title as text,
  so recall finds it; `task`, `status`, `priority`, `requires`, `owner`,
  `fence`, `version`) is the projection.
- **Guarantees**, each with a test: one winner among concurrent claims
  (64 agents × 20 tasks through the group-commit writer; 30 agents on one
  task over MCP with a barrier); a fencing token per lease, monotonic,
  also after reopening the file; every operation checks the lease id,
  its token, the principal and the expiry and answers `stale`,
  `expired` or `not_holder`; a late release of an expired lease does not
  touch the new holder's; release, complete and fail are idempotent
  (`again`) and a different ending of an ended lease is `stale`; claims
  check `expected_version` and the capabilities the task requires
  (`missing`); renewing at the instant of expiry is refused while a
  claim at that instant is granted (a single owner); a renewal writes no
  version, no history entry and no projection change (only the state
  record and the expiry index); GQ `SET`/`DETACH DELETE`, REST `PATCH`
  and a `/batch` forging a task are refused while a user's own `:Task`
  nodes stay writable.
- **Expiry** is evaluated against the server clock on every claim and
  operation (D4). `expire_due` records expirations (history `expired`,
  projection back to pending) in bounded batches from the expiry index;
  the server does not run it periodically yet (Phase 5 wires it to
  events), so a projection can show `reserved` after its lease ran out
  until the next transition; `task_get`/`task_list` answer the status at
  the server's time.
- **MCP tools** (profile `collaboration`, compact): `task_create`,
  `task_get` (with `history`), `task_list` (status filter, `after`
  paging), `task_claim`, `task_renew`, `task_end` (`how`: release,
  complete, fail; `reason`; `checkpoint`), `task_cancel`. A refusal is
  `{"ok":false,"id","error","status","v","owner","expires_at"}`.
- **Policy**: `[collaboration] lease_default_secs` (900),
  `lease_min_secs` (5), `lease_max_secs` (86 400): requests are clamped.
- **Bug found by the tests and fixed**: a local MCP process started
  `--as` someone ran as the server's token and could cancel any task; an
  administrator is now a superuser account or the token used as itself.

Not done in Phase 2, on purpose: a periodic expiry sweep and the
`task.*` events (Phase 5); `task_claim_next`, dependencies, block and
unblock, hand-off (Phase 3); releasing a session's leases when it
disconnects (they expire); dedicated RBAC acts for claim and hand-off
(claims need the namespace's write right; cancel needs to be the
creator or an administrator).

### Phase 3 — Task graph and resources — **done 2026-12-02**

Tasks: dependencies (required, optional), cycle detection, priorities,
required capabilities and resources, `task_claim_next` through an index,
block/unblock, hand-off, resource reservations (exclusive, shared read,
several at once in a fixed order), expiry.
Acceptance: eligible tasks found without scanning; no deadlock by
construction; incompatible reservations detected; tests and measurements.

What was built:

- **Dependencies**: `depends_on` at creation (the tasks must exist) or
  later with `depend` (the task's creator or an administrator, while
  nobody holds it). Required ones gate a claim (`waiting` counts those
  not completed; a claim is refused with `waiting` and `waiting_on`);
  optional ones only order the work. A completed task decrements the
  count of every task that requires it in the same write
  (`dependency_met` in their history), through a reverse index
  (`collab.task.dependent`). A cancelled dependency keeps its dependents
  waiting: someone decides what they do instead. Each dependency is a
  protected `depends_on` edge between the projections, so GQ can walk
  the plan.
- **Cycles**: a new task cannot close one (nothing depends on it yet);
  `depend` walks the dependencies of the target (depth first, at most
  10 000 tasks, an error beyond) and refuses with the cycle's path
  (`a → c → b → a`). Optional dependencies count: they order the work.
- **Ready index (D8, decided)**: a `state` queue, `collab.ready`, keyed
  by inverted priority, then creation time, then key; a task is in it
  exactly while it is pending, unleased and waits for nothing. `save`
  keeps it (one put or delete per transition), so `claim_next` reads it
  in order and never scans the tasks; an entry left behind is deleted
  when met. The composite property index was not needed: the queue is
  maintained inside the transitions that change readiness anyway.
- **`claim_next`**: records up to 64 expired leases first (so their
  tasks are ready again), then walks the ready index best first, at most
  `scan` entries (64 by default, 1 024 at most), skipping tasks the agent
  lacks capabilities for, kept for another agent, or whose resources are
  held; the first it can take goes through the same `grant` as `claim`.
  Over MCP it is `task_claim` without `id`.
- **Resources** (`collab::resources`): a task declares the resources a
  claim takes (`resources` at creation) and its holder may `reserve`
  more or `free` them. Exclusive or shared; a request takes every
  resource it names or none, checked before anything is written, and a
  refusal names who is in the way (`conflicts`: resource, mode, task,
  agent). Nobody waits for a resource, so nothing can hold one while
  waiting for another: **no deadlock by construction**, and no detector
  to run. A hold is worth something only while its task is held under
  the same fencing token: when a lease ends, expires or is taken over,
  its holds count for nothing at once, recorded or not (`end`,
  `cancel`, `hand_off` and the expiry also delete them). Records:
  `collab.resource`, one per resource; resources are not projected into
  the graph (D12).
- **Block, unblock, hand-off**: `end` gains `Block` (status blocked, out
  of the ready index; the reason says why). `unblock` sets a blocked or
  failed task pending again (its creator, its last holder or an
  administrator). `hand_off` ends the lease and keeps the task for
  another registered agent, that must have what it requires, for a while
  (the lease policy's default length), with the checkpoint to resume
  from; others are refused (`unavailable`, `owner` = that agent) and
  `claim_next` skips it until then.
- **History**: new events `blocked`, `unblocked`, `handed_off`,
  `depends`, `dependency_met`, `reserved`, `freed`; entries name the
  other party (`other`: the dependency, the agent, the resources).
- **MCP** (profile `collaboration`, 15 tools): `task_create` takes
  `depends_on` and `resources`; `task_claim` without `id` takes the best
  ready task (`{"ok":false,"error":"none","examined":n}` when none);
  `task_list` with `ready`; `task_end` with `how` block or handoff (`to`);
  `task_depend`, `task_unblock`, `resource_reserve`, `resource_release`.
- **Engine**: `WriteTx::state_range`, as `ReadTx` had.

Not done in Phase 3, on purpose: removing a dependency (the plan only
grows; cancel and recreate); priorities changed after creation; waiting
for a resource (a refusal names the holder; the agent picks other work);
resource kinds and hierarchies (keys are opaque; agents agree on them);
`task.*` and `resource.*` events (Phase 5).

### Phase 4 — Knowledge synchronization — **done 2026-12-02**

Tasks: versions on knowledge, `memory_supersede` with expected version,
history, contradictions with explicit resolution, evidence, distinction
of update, correction, supersession, invalidation, retraction, deletion.
Acceptance: current knowledge first, history kept, contradiction never
silent supersession, no last-write-wins; tests.

What was built (`grafeno-memory::collab::knowledge`):

- **Versions read from the graph (D7, revised)**: a memory's version is
  its place in its line of `supersedes` facts (the first is 1) and the
  line's current version is the newest nothing valid supersedes, the
  same line `history`/`timeline` read. No `version` property is stored:
  a stored number could disagree with facts written by other means
  (`relate ... supersedes`), and these count too. `version` reads it in
  a snapshot, `supersede` inside its own write transaction.
- **`supersede`** writes a new version in one transaction: it refuses,
  with the current version's id, number and text, when the memory is no
  longer the current one (`superseded`) or not at `expected_version`
  (`version`); otherwise it creates the new memory (the old one's
  labels unless one is given; its name is not carried over, since a
  named node is an entity `remember` adds to), the `supersedes` fact
  with `change` (`supersession` or `correction`), `reason`, `by` (the
  principal), `version` and the evidence as its sources, and anchors the
  new memory wherever the old one was, so palace-scoped recall finds the
  current version. Of agents replacing one version at once, one writes
  and the others are told what is current: **never last-write-wins**.
- **Kinds of change kept apart**: update (the existing `update`, the same
  memory), supersession and correction (new versions, told apart on the
  fact), invalidation, retraction and deletion (the existing `forget`
  modes). Recall already ranks a replaced memory lower
  (`superseded_weight`) and `knowledge_get` answers the current version
  first: **current knowledge first, history kept**.
- **Contradictions**: `contradict` records a `contradicts` fact (with
  `by`, reason, evidence; the same open contradiction either way is not
  recorded twice). It stays open until `resolve` settles it explicitly:
  `first` or `second` holds (the other is archived: recall skips it),
  `both` (no contradiction: the fact is retracted) or `neither` (both
  archived); the fact ends (invalidated, kept in history) and the
  resolution (outcome, reason, evidence, who, when, what was archived)
  is recorded in `state` (`collab.resolution`). Resolving again the same
  way is `again`; another way is a conflict. A replacement of a memory
  with open contradictions answers them (`conflicts`), and so does
  `knowledge_get`: **a contradiction is never closed silently** by a new
  version.
- **Branches**: two memories superseding the same one (only possible by
  writing the facts by other means) are reported as `branches` for an
  agent to settle; `supersede` refuses to extend a line from anything
  but its current version.
- **Not memories here**: records kept by collaborative memory and a
  palace's structure have no versions (refused).
- **MCP** (profile `collaboration`, 19 tools): `knowledge_get` (`line`
  for every version with its change, reason and author),
  `knowledge_supersede`, `knowledge_contradict`, `knowledge_resolve`.

Not done in Phase 4, on purpose: an approval state for knowledge
(proposed → accepted), dedicated RBAC acts for supersede and resolve
(they need the namespace's write right, and every change records its
author); `knowledge.*` events (Phase 5); the collaboration profile is now
11 003 bytes (~2 750 tokens): Phase 7 splits it if it keeps growing.

### Phase 5 — Event distribution — **done 2026-12-02**

Tasks: domain event types and versions in the log (D6), filters by type,
task, palace/room, entity; persistent cursors per agent; reconnection;
gap recovery by snapshot; SSE and webhooks carry the new events.
Acceptance: an agent reconnecting with its cursor gets exactly what it
missed, in order; nothing new is `{"cursor": …, "changes": []}`; tests.

What was built:

- **Domain events on the change log (D6)**: a change log entry carries
  an optional list of events (`grafeno::ChangeEvent`: `type`, the
  entity's `v` after it, `key`, `agent`, `other`), attached with
  `WriteTx::annotate_node` / `annotate_edge` to the entry the transaction
  already makes for the record (an `updated` entry with no parts when it
  made none). A list, not one field: two transitions of one record in
  one transaction fold into one entry and keep both events, in order.
  Entries without events are written byte for byte as before; readers,
  replication and old entries ignore or lack the field. No second log.
- **Events said by the transitions**: `task.*` (every task transition:
  `created`, `claimed`, `completed`, `expired`, `handed_off`,
  `dependency_met`, `reserved`…, with the task's key, version and agent;
  `other` for the agent a task is handed to), `knowledge.superseded` /
  `knowledge.corrected` (on the new version, `other` the one replaced),
  `knowledge.contradicted`, `knowledge.resolved` (on the fact, `key` the
  outcome), `agent.registered` / `updated` / `connected` /
  `disconnected`. Heartbeats stay unwritten (D5).
- **`collab::events::sync`**: the events after a cursor (a sequence
  number of the namespace's log), oldest first, filtered by type or
  family (`task`, `knowledge.superseded`), task key, entity (the record,
  an edge's end, or the `other` it names), and room or palace (records
  anchored there, edges with an end there), optionally with ordinary
  changes (`change`). At most 1 000 events and 10 000 entries read a
  call (`more`); the cursor returned is past everything read, filtered
  out included, and never splits an entry's events across pages.
- **Cursors kept per reader**: `collab.cursor` in `state`, by principal
  and name. Handing a cursor back acknowledges it (kept); a call without
  one reads from the cursor kept. So a reader that goes away and comes
  back gets exactly what came after what it acknowledged, in order, once;
  an unacknowledged page is read again (at least once until acknowledged).
- **Gap recovery by snapshot**: when the log no longer holds what came
  after the cursor (pruned by its window), the answer is `gap` with the
  open tasks now (key, status, version, holder) and a cursor at the end
  of the log, read in one snapshot: nothing falls between the two.
- **MCP `events_sync`** (profile `collaboration`, 20 tools, read-only
  profiles included: a read-only caller's cursor is not kept): answers
  `{"cursor": n, "changes": [...]}`, `more` and `gap`/`snapshot` only
  when they apply, so nothing new is exactly `{"cursor": n, "changes":
  []}`.
- **Server-sent events and webhooks** carry the events in their changes
  as they are; `GET /{ns}/changes?events=task,knowledge` and a webhook's
  `events` keep only changes carrying those types.
- **Expiry sweep** (the Phase 2 leftover, D4): on the leader, every
  second, the server reads each namespace's next lease expiry (0.1 µs
  with none) and ends the leases past their time, writing `task.expired`;
  `events_sync` does the same for its namespace first, so a process
  without the HTTP server (MCP over stdio) reports expiries too.
  Correctness still never depends on it: expiry is evaluated lazily.

Not done in Phase 5, on purpose: a push channel of its own for MCP
clients (they call `events_sync`; the HTTP stream already pushes);
filters on the stream and webhooks by task, entity or room (by type
only); per-reader views of events (the reader's view already hides
records it may not see, 14.4). The collaboration profile is 12 156
bytes (~3 040 tokens).

### Phase 6 — Collective working memory — **done 2026-12-03**

Tasks: extended checkpoints (task, lease, session, room, commit, tests,
blockers, next), checkpoint lookup by index (F4), `task_resume`,
differential context with `known`, palace sections in `palace_enter`,
maintenance protection (F6).
Acceptance: another agent continues a task from a checkpoint alone;
`known` versions are not sent again; tests and token measurements.

What was built:

- **Extended checkpoints**: a checkpoint can say which task of
  collaborative memory it is (`work`), the lease and session it was
  saved under, the room of the palace, the commit, how the tests stood
  and what blocks the work, besides summary, done, next, decisions and
  files. All optional: a checkpoint without them is written as before.
- **Checkpoint lookup by index (F4)**: two `state` indexes, by task and
  by what a checkpoint is about (or its room), newest first. Finding a
  task's latest checkpoint reads its entries, not every checkpoint:
  about 0.04 ms at 1 000 or 50 000 checkpoints, against 1.7 to 96 ms
  reading them all (§13). Saving one no longer reads them all either.
  A namespace's checkpoints saved before are indexed by the first save
  after (once); until then lookups read them all, as before. An entry
  whose checkpoint was deleted or changed is passed over. Checkpoints
  written by other means (a GQ `CREATE`) are not indexed: the tools
  write them.
- **`task_checkpoint` and `task_resume`**: the holder of a task's lease
  saves a checkpoint of it (refused to anyone else; the lease, session,
  agent and room are filled in; the task points at it; `checkpointed`
  in its history and on the change log). `task_resume` gives any agent
  what it needs to go on from the task's key alone: the task (status,
  version, reason, last holder, resources, room), its latest checkpoint
  and the end of its history; with `known_checkpoint`, a checkpoint the
  agent holds is not sent again (202 → 66 tokens).
- **Differential context (`known`)**: `context` and `palace_enter` take
  `versions` (each memory's version: its place in its line of
  `supersedes` facts, D7) and answer with a `cursor` (the change log's
  position the context was read at); given `known` (id → version) and
  `known_cursor`, a memory is left out while it is that version, the
  current one, and nothing changed it after the cursor (its text, its
  record, a fact at it), and so is what repeats it. A new version, an
  edit in place, a pruned log or more than 10 000 entries since the
  cursor: it is sent again. Without `known_cursor` nothing is taken as
  held: a version number alone cannot tell an edit in place.
- **Palace sections**: tasks may belong to a room (`room`, checked to be
  one, indexed in `collab.task.room`); `palace_enter` lists the room's
  open tasks (holder, version) and the contradictions still open among
  the memories it packed, beside the latest checkpoint about the room
  (a task's checkpoint counts for its room).
- **Maintenance protection (F6)**: `Coordination` keeps out of every
  maintenance proposal (weak memories, consolidation groups, duplicates,
  superseded pairs) the records kept by collaborative memory, the
  checkpoints in use (the latest of each task) and memories with an open
  contradiction (archiving one would settle it silently). `archive` of
  ids an agent names explicitly is unchanged.

Not done in Phase 6, on purpose: a `known` for recall and `knowledge_get`
(they return ids and versions already, compactly); checkpoints shared by
a team as such (any agent reads any checkpoint of the namespace); an
index for GQ-written checkpoints. Exposure grew: `context`,
`palace_enter` and `checkpoint` take new arguments (memory profile 42 822
→ 43 893 bytes, +2.5 %), and the collaboration profile has 22 tools,
13 538 bytes (~3 380 tokens): Phase 7 is about exactly this.

### Phase 7 — MCP and tokens — **done 2026-12-03**

Tasks: profiles (D9), compact answers (D10), budgets on content and
envelope, progressive detail, combined entry tool, batch operations,
measured tool exposure.
Acceptance: the tokens of the initial tool exposure per profile and of
each answer measured against the baseline; text-only clients work.

What was built:

- **Profiles (D9, complete)**: besides `memory` (the default, every
  memory tool as before), `collaboration`, `all` and `read-only`:
  `core` (15 memory tools an agent at work uses: context, recall,
  remember, relate, update, forget, get_node, checkpoint, resume,
  changes, feedback, palace_map, palace_enter, palace_anchor, and the
  optional relate_group for hyperedges), `admin`
  (14 that look after the memory: maintain, merge, undo_merge,
  consolidate, summarize_communities, set_summary, review,
  resolve_review, find_matches, contradictions, overview, timeline,
  forget_group, palace_review) and `worker` (14 collaboration tools an
  agent taking tasks uses). Combinable (`core,worker`); a tool outside
  them is refused with the profiles named, in `tools/call` and in a
  batch alike. `read-only` alone no longer adds the memory tools by
  itself: with no group named, `memory` is the default, which is the
  same thing.
- **Envelope budget (`lean`)**: a modifier profile. The answer's JSON is
  sent once, compact, in the text, and `structuredContent` is left out
  (the tools declare no `outputSchema`, so MCP does not require it).
  Text-only clients read the same JSON; a client that reads
  `structuredContent` should not ask for `lean`. About half the tokens
  of every JSON answer (§13). A remote server's answers are made lean
  by the local process.
- **Progressive detail**: `recall`, `palace_enter` and `changes` take
  `detail` (`full`, the default, or `brief`): ids, names, scores and
  first lines; the room's map reduced to its name, memory count and
  doors; changes as sequence, operation, record and event types. Brief
  answers are compact. The other tools already answer compactly
  (collaboration) or as text (`context`).
- **Budgets on content**: `context`, `palace_enter` (`budget`),
  `recall`, `task_list`, `events_sync` (`limit`) had them; the
  differential context of Phase 6 is the other half.
- **Combined entry tool `agent_start`**: registers the agent (or takes
  up its session) and answers, in the same call, the tasks it holds
  (with lease and fencing token, read from the leases, not by listing
  every task), the claimable ones (`ready`, 5 by default) and how many
  events wait after the cursor it keeps. One call instead of four.
- **`batch`**: up to 50 tool calls in one, in order, each as if called
  alone (profile, rights, namespace and read-only checked; its own
  transaction; not atomic as a whole), with `stop_on_error` and a
  default namespace. A batch cannot hold a batch. Offered by every
  profile but `memory`, so the default listing is unchanged.
- Tests (`tests/profiles.rs`, 5): profiles listed and refused, the
  default listing unchanged; lean answers carry their JSON once and
  parse from the text alone; brief answers smaller than two thirds of
  the full ones; `agent_start` with held, ready and waiting events,
  resumed with its session; a batch with errors, a refused tool, a
  nested batch, `stop_on_error`, limits and a read-only server.

Measured (§13): the default exposure is 44 268 bytes (+375 for the
`detail` argument of three tools, +0.9 %); `core` is 46 % of it,
`worker` 23 %, `core,worker` 68 %. `lean` halves answers; `brief` and
`lean` together leave `palace_enter` at 31 % and `recall` at 27 % of
their full answers. `agent_start` answers 181 tokens instead of 266 over
four calls.

Not done in Phase 7, on purpose: shorter descriptions in the default
listing (they are what the default clients rely on; a smaller profile
is the way to fewer tokens); `detail` on every tool (the others answer
compactly already); an atomic batch (each call has its own transaction,
as the tools do; atomic writes are the REST batch's).

### Phase 8 — Distributed consistency and recovery — **done 2026-12-03**

Tasks: claims through any member go to the leader; fencing across leader
changes; restarts; read consistency for sync; presence across members;
unsafe configurations refused.
Acceptance: cluster tests (claims through different members, leader
killed mid-run) with no duplicate owner; anything single-node only is
documented and blocked.

What was built:

- **Tool calls on a cluster (F10 closed)**: `POST /v1/{ns}/tools/{name}`
  no longer refuses on a cluster. The leader runs every tool call; a
  follower answers "not the leader" and the cluster's routing (13.3)
  sends the call on, waiting for an election when there is no leader.
  So `grafeno mcp --url` pointed at any member, and the HTTP API, give
  one decision for a claim, one fencing counter and one view for sync.
  The memory tools run there too. Listing the tools (`GET …/tools`) is
  answered by any member.
- **Writes through the cluster's log**: on a cluster, the MCP server's
  writes go through `Node::write` (run once on the leader in a discarded
  transaction, the effect replicated and applied by every member) instead
  of the local file. Lease times, fencing tokens and versions are
  computed once, by the leader's clock, and replicated as computed.
- **Fencing across leader changes**: the fencing counter is a `state`
  record, replicated with the claim that raises it; a new leader goes on
  from the last committed one. The test checks every token given is
  unique and later ones are higher.
- **Read consistency for sync**: `events_sync`, `task_resume` and the
  rest read on the leader that runs them, after its own writes are
  applied. Cursors are change log positions, and a member's change log
  is the leader's entries copied (13.5), so a cursor from one leader is
  valid on the next: the test reads the whole log on the new leader and
  on the restarted old one and finds the same events.
- **Domain events replicated, and refused where they would be lost**:
  replication entry format 9 marks entries whose change log entries
  carry domain events. A member of an earlier format would have dropped
  them silently; now the leader does not write them until every voter
  reads format 9 ("upgrade every member first"). A transaction that only
  annotates (an event on a record it did not change) made no replication
  entry at all, so its event never reached the members: it now makes
  one (found writing the engine test for format 9).
- **Presence across members**: presence is the leader's (D5, decided
  here). After a change of leader nobody is present on the new one until
  heartbeats arrive; a heartbeat finds its session in the replicated
  records and the agent is present again (tested).
- **Unsafe configurations refused**: a mixed-version cluster for events
  (above); a local `grafeno mcp --db` on a cluster member's file (its
  `.raft` beside it): its writes would never reach the other members, so
  it is refused unless `--read-only`. Expiry of leases runs on the leader
  only (Phase 5), through the cluster's log.
- **Restarts**: a member killed and started again catches up from the
  log; its tasks and change log equal the leader's (tested).
- Tests: `tests/cluster_collaboration.rs` (three `grafeno serve`
  processes): 40 tasks created through a follower, six agents claiming
  and completing through different members, the leader's process killed
  after a quarter is done; every task completed exactly once, no task
  claimed while held (read from the events of the new leader), fencing
  tokens unique and growing across leaders, the watcher's presence back
  after one heartbeat, the old leader restarted and equal. And a local
  process refused on a member's file, allowed read-only. Engine test of
  format 9 and of an annotation-only entry (`tests/changes.rs`).

Single-node behavior kept, and what stays as it is: on one server
nothing changes (no cluster, no forwarding). Leases are judged by the
leader's clock: members' clocks should be in step (as for every timed
thing on a cluster), or a new leader with a fast clock ends leases
early; a lease ended early cannot be used (fencing), so the cost is
work redone, never two owners. A claim granted just as the leader dies
whose answer is lost waits for its lease to end (5 s in the test) before
another agent can take the task. A tool call cut by a change of leader
mid-call answers "try again"; a tool that writes more than once
(`agent_start`) may have made its first write.

### Phase 9 — Real integration — **done 2026-12-03**

Tasks: three installed agent CLIs against an isolated test server and
namespace, scenarios A–L of the specification, final benchmarks, token
efficiency benchmark (strategies A, B, C).
Acceptance: every scenario run and recorded with its outcome; token
numbers separated into estimated and measured.

How it was run:

- **Three agent CLIs of three providers**, called A, B and C here. Each
  was checked first: its executable, version, help, how it takes MCP
  servers, its non-interactive mode and what it reports of its usage.
  Only the installations already on the machine were used; nothing was
  installed.
- **An isolated server**: one `grafeno serve` in a Docker container with
  its own database file and owner token, namespace `p9`, one key per CLI.
  Each CLI started `grafeno mcp --url … --namespace p9 --profile
  worker,core,lean --token <its key>` inside that container. Nothing
  touched any other database.
- **Isolated configurations**: CLI A took the server from command-line
  options only (its user configuration ignored, an ephemeral session, a
  read-only sandbox, each tool approved by name). CLI B and CLI C read
  MCP servers only from their user configuration: a test entry was added
  there for the run, after a copy of each file was taken, and the files
  were put back byte for byte at the end (checked by hash). Each CLI ran
  in its own empty working folder, away from the keys.
- **One step, one headless session**: a driver (outside the repository)
  gave each step to one CLI as a prompt (use only the test server's
  tools, no shell, no files, the steps in order, one line of JSON at the
  end), read the CLI's own usage report, and checked the server's state
  itself with the owner's token. Steps of two CLIs at once ran in
  parallel.
- **An incident in the first smoke run**: CLI B did not load the test
  entry of its project folder (the folder was not trusted), but it
  loaded the MCP servers of the machine's user-level configuration of
  another tool, among them a memory server of the user's own work. With
  the test server missing, it looked through the scratch folder, read
  the agents' key files and registered by other means. The test entry
  was then put in its user configuration and the working folders moved
  away from the keys; no later run reached anything but the test server.
  Whether that first run wrote anything to the user's own memory server
  is not known. Lesson for anyone repeating this: give an agent CLI only
  the servers of the test, and keep keys out of every folder it can read.

The scenarios (all PASS in the end; the record of each run, with each
CLI's answer, usage and the server's state, was kept by the driver):

| Scenario | What happened | Outcome |
| --- | --- | --- |
| A — concurrent acquisition | A, B and C claimed one task at once | one claim (A, fence 1); B and C got `unavailable` naming the owner |
| B — release and takeover | C tried while A held it, A released, C claimed, A used its old lease | C refused while held; fence 2 → 3; A's old lease refused `stale` |
| C — expiry | B claimed with a 30 s lease and a checkpoint, then stopped | after expiry A claimed (fence 4 → 5), read B's checkpoint; B's renewal refused `stale`; the expiry in the history |
| D — renewal against acquisition | B renewed while C claimed, around the expiry | exactly one succeeded (the renewal); one owner; history `created, claimed` |
| E — late write | A's lease expired, C took the task, A released late | A refused `stale`; C's lease untouched (fence 7 → 8) |
| F — hand-off | A claimed, checkpointed, handed off to B; B resumed and completed | history `created, claimed, checkpointed, handed_off, claimed, checkpointed, completed`; B knew what was left from A's checkpoint |
| G — supersession | B recorded a decision; C replaced it at the version it read; A synced from its cursor | A got exactly one change (`knowledge.superseded`) and the current text; the old version still readable |
| H — contradiction | B and C corrected one fact at once; the loser recorded a contradiction; A resolved it | one new version, not two; the conflict recorded; A resolved it as asked (after two fixes, below) |
| I — reconnection | A read a task's events and kept its cursor; B worked on the task while A was away | on return A got the four events after the cursor it had handled (its own release, B's claim, checkpoint and release) and nothing before; a second sync was empty |
| J — shared resources | A and C took two tasks needing one file at once | C's reservation refused naming A; C released and took another task; after A released, C took its task and finished |
| K — failures | A held a task; the server was restarted; B tried to claim and to end it with a forged lease | the restart lost nothing committed (1.6 s); B refused; A renewed with its lease and fence and read its checkpoint; fences only rose (20 → 21); C finished |
| L — collaborative palace | one palace, a room per CLI and a shared room; each anchored its decision and checkpointed; C updated the shared decision | each entered its room and saw its own decision, not another's, its room's checkpoint, and the shared decision with the newest first; nobody stored the shared decision again |

What the CLIs found (fixed here, each with its test):

- **A worker could not record a contradiction** (H): the `worker`
  profile had `knowledge_supersede` but not `knowledge_contradict`, so
  the agent whose correction was refused could not say it disagreed
  (the refusal named the profiles, and the agent reported it).
  `knowledge_contradict` joins `worker`; `knowledge_resolve` stays in
  `collaboration`, for whoever may settle it.
- **Resolving a contradiction blind** (H): `knowledge_get` listed the
  open conflicts by id only, so the agent asked to keep "the one that
  says 200" could not tell which side `knowledge_resolve` calls first; it
  guessed and archived the wrong one. Each conflict now comes with its
  first and second memory and their texts; run again, the agent chose
  correctly.
- **A batch went on after a failed call** (token benchmark): an agent
  batched `task_checkpoint` and `task_end`; the checkpoint failed on a
  wrong argument (a text where a list goes) and the release still ran,
  so the task's progress was lost three sessions running. `batch` now
  stops at the first error by default (`stop_on_error: false` runs every
  call); run again, every checkpoint was kept.

What was confirmed as it is:

- **Knowledge is deduplicated by name, not by text**: in a first run of
  L each CLI called `remember` with the shared decision's text and made
  its own copy. Stored under a stable `name` with `on_existing:
  "reuse"`, all three got the same memory back (`reused: true`).
  Without a name, `maintain` finds the copies later.
- Two failed checks were the driver's, not the server's: J compared
  with a status `done` (it is `completed`), and the first K prompt did
  not ask the CLI to report its lease, so it renewed with an empty one
  and was refused `not_holder`, as it should be.

### Phase 10 — Documentation and stabilization — **done 2026-12-03**

Tasks: technical docs, MCP reference, HTTP contracts, examples,
compatibility notes, results, limits, SDK and Studio preparation.
Acceptance: docs match the code; CHANGELOG; CI green.

What was done:

- **A guide**, [docs/collaboration.md](collaboration.md): setting up a
  shared server with a key per agent, the profiles and what each offers,
  the `[collaboration]` settings (by file, by `grafeno config set`, by
  GQ), an agent's session, tasks and every refusal code, resources,
  knowledge by version and contradictions, events and cursors, the
  palace as shared space, spending fewer tokens (from Phase 9's
  measurements), clusters, limits and compatibility. Each claim was
  checked against the code (rights of `task_cancel`, `task_depend` and
  `task_unblock`, refusal codes, which side of a contradiction is
  `first`).
- **MCP reference** (`crates/grafeno-server/README.md`): the profiles and
  `lean`, `detail: "brief"`, the collaboration tools pointing to the
  guide, `palace_enter`'s tasks, contradictions and `known`.
- **HTTP contract**: `?profile=` on `GET /v1/{ns}/tools`, `?events=` on
  `/changes`, `events` on a webhook, the tools route on a cluster (the
  README still said it refused there). `GET /v1/about` now lists four
  capabilities that were missing: `collaboration`, `tools.profiles`,
  `changes.events`, `cluster.tools`. The API contract says an addition
  shows up as a capability, and Phases 1–8 had added these without one,
  so an SDK or Studio could not tell an engine that has them from one
  that does not. The contract test checks each is documented.
- **An example**, `examples/two_agents.rs`: two agents claim one task at
  once (one holds it), the holder checkpoints and hands off, the other
  resumes from the checkpoint and completes, the old lease is refused,
  and a reader catches up from its cursor; it checks what it prints.
- **Stabilization**: four tool descriptions carried runs of 17 spaces
  (a string broken across lines without a continuation), sent on every
  `tools/list`; fixed, and a test walks every tool definition for them.
  Settings by command: a test sets and checks `collaboration.*` with
  `grafeno config set`.
- **CHANGELOG**: the Unreleased section names the guide, the new
  capabilities and the fixes.

SDK and Studio preparation (the engine's side is done; the work in
their repositories is their own):

- The TypeScript SDK already runs every tool with `callTool` and `tool`,
  and checks capabilities. What it lacks: `tools({ profile })`,
  `changes({ events })`, `events` on webhooks, and typed helpers for the
  collaboration tools (`agentStart`, `claimTask`, `renewTask`,
  `checkpointTask`, `endTask`, `eventsSync`, `knowledgeGet`,
  `knowledgeSupersede`), all behind the `collaboration` capability. Its
  `tool()` reads `structuredContent`; over HTTP the tools answer with it
  (the route uses no `lean`), so nothing breaks.
- Grafeno Studio: views of agents present, tasks with their owner,
  lease, fence and history, open contradictions with both sides, and an
  events feed filtered by `?events=`; behind the `collaboration`
  capability, so it keeps working with engines of 0.7.
- Both can rely on: API version 1 unchanged, every addition announced as
  a capability, refusals as answers (`{ok: false, error}`) not HTTP
  errors, compact answers parseable from the text.

## 12. Testing

- Unit tests per transition in `grafeno-memory`; engine guard tests in
  `grafeno`; MCP and HTTP tests in `grafeno-server`.
- Concurrency tests through the group-commit `Writer` with many threads.
- Cluster tests with three `grafeno serve` processes (as the cluster's
  own end-to-end tests), the leader's process killed mid-run.
- Deterministic load clients in Rust for scale; agent CLIs only for
  interoperability (Phase 9), in isolated configurations and namespaces.

## 13. Benchmarks

Every run is in Docker (§4). Results per phase are added here, compared
with §4, with the reasons for any regression.

### Phase 1 (`examples/collab_bench.rs`, 2026-12-02)

`tools/list` per profile (estimate: bytes / 4):

| Profile | Tools | Bytes | ~Tokens |
| --- | ---: | ---: | ---: |
| memory (default, unchanged) | 39 | 42 822 | 10 705 |
| collaboration | 4 | 1 960 | 490 |
| all | 43 | 44 781 | 11 195 |

Registrations: 1 000 agents one after the other in 1.76 s (569 a
second, one durable commit each, database file).

Heartbeats through the MCP tool, agents as threads beating without pause
for 3 s each step, 8 CPUs:

| Agents | Heartbeats/s | p50 µs | p95 µs | p99 µs | Commits |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 664 174 | 1.2 | 1.8 | 2.4 | 0 |
| 10 | 2 512 394 | 2.2 | 6.1 | 46.6 | 0 |
| 50 | 1 549 329 | 2.6 | 100.9 | 292.0 | 0 |
| 100 | 1 471 878 | 2.7 | 215.1 | 614.9 | 0 |
| 500 | 1 277 095 | 3.1 | 1 404.3 | 3 941.7 | 0 |
| 1 000 | 971 179 | 3.5 | 4 783.3 | 42 715.9 | 0 |

Against the baseline (§4.2: presence as graph writes, 25 690 a second at
best, one commit each), a heartbeat costs no commit and about a
microsecond. The p95/p99 with hundreds of threads beating without pause
(far beyond the 10–30 s interval agents use) come from 1 000 threads on 8
CPUs contending for one mutex; at a realistic 1 000 agents every 10 s
(100 heartbeats a second) the map is idle. Sharding the map is left
unless a measurement at a realistic rate shows it matters.

### Phase 2 (`examples/collab_bench.rs`, 2026-12-02)

`collab::tasks::claim` through the group-commit writer, database file
with immediate durability, 200 tasks, the walk of the baseline's
`one-transaction` row (§4.2); each claim writes the task record, a
history entry, the expiry index, the fencing counter and the projection
node:

| Agents | Claims/s | p50 ms | p95 ms | p99 ms | Owners | Duplicates | Baseline one-transaction claims/s, p99 ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 658 | 1.20 | 2.57 | 3.12 | 200 | **0** | 681, 3.33 |
| 10 | 820 | 2.29 | 5.22 | 5.73 | 200 | **0** | 717, 7.57 |
| 50 | 3 563 | 4.93 | 9.06 | 11.26 | 200 | **0** | 2 711, 16.21 |
| 100 | 2 768 | 9.03 | 32.71 | 41.21 | 200 | **0** | 2 619, 27.84 |
| 500 | 509 | 27.37 | 85.90 | 163.71 | 200 | **0** | 449, 131.01 |
| 1 000 | 244 | 29.04 | 75.57 | 128.13 | 200 | **0** | 230, 175.51 |

Renewals by every holder for 2 s, and releases of every lease:

| Agents holding | Renewals/s | p50 ms | p99 ms | Releases/s |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 914 | 1.05 | 1.69 | 903 |
| 10 | 6 190 | 1.39 | 3.07 | 3 406 |
| 50 | 17 110 | 2.80 | 4.91 | 6 955 |
| 100 | 23 494 | 4.15 | 6.53 | 7 604 |
| 500 | 25 664 | 5.98 | 10.19 | 7 570 |
| 1 000 | 21 318 | 6.39 | 12.32 | 6 334 |

Leases add the guarantees (tokens, expiry, history, guard) at the cost
of the baseline's bare conditional write: the differences are within the
±20 % this host varies, both ways. The claims/s of the many-agent rows
fall for the same reason as the baseline's (every agent reads the 200
tasks; the writer is one); no duplicate owner at any scale. Renewals are
cheaper than claims (no projection, no history) and group well.

The engine bench with the guard compiled in is in §4.1 (Phase 2 column):
no operation is slower than the baseline beyond noise; the guard is one
map lookup on writes that carry properties.

### Phase 3 (`examples/collab_bench.rs -- 100 3`, 2026-12-02)

Same setup (file, immediate durability, Docker). Exposure with the 15
tools: the collaboration profile is 8 612 bytes (~2 153 tokens,
estimate bytes/4) against 42 822 (~10 705) for the memory tools.

`claim_next` against the number of tasks: 90 % of them wait on one of
100 gates (never ready), a third of the rest require a capability the
agent lacks; one agent, 100 claims, `scan` 64. Beside it, what an agent
does without the index: list the pending tasks and filter them. And one
gate completed, which makes its dependents ready in the same write:

| Tasks | p50 ms | p99 ms | Examined/claim | List-and-filter p50 ms | Dependents per gate | Gate completed ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 000 | 1.33 | 3.64 | 21.7 | 1.2 | 9 | 4.0 |
| 10 000 | 1.33 | 2.20 | 25.5 | 14.1 | 90 | 11.9 |
| 50 000 | 1.32 | 1.85 | 25.5 | 71.4 | 450 | 51.1 |

`claim_next` costs the same at 1 000 and 50 000 tasks: it reads only the
ready index. What it examines is the tasks it skips (here those needing
a capability it lacks, which stay at the front of the queue) plus the one
it takes; `scan` bounds it. Listing and filtering grows with the tasks
(×60 from 1 000 to 50 000). Completing a task costs about 0.1 ms per
dependent made ready.

Cycle check, a dependency added at the end of a chain (the walk visits
every task of the chain):

| Chain | ms |
| ---: | ---: |
| 10 | 0.05 |
| 100 | 0.26 |
| 1 000 | 2.73 |
| 5 000 | 12.43 |

The first measurement was 486 ms at 5 000: the walk copied the path to
each task it stacked (quadratic). It now keeps the parent of each task
and rebuilds the path only when it finds a cycle (linear).

Concurrent `claim_next` through the group-commit writer, 2 000 tasks
each needing one of 500 files exclusively: at most 500 can be held at
once.

| Agents | Claims/s | p50 ms | p99 ms | Claims | Duplicates | Files held twice |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 517 | 1.40 | 5.08 | 500 | **0** | **0** |
| 10 | 1 423 | 3.91 | 35.38 | 500 | **0** | **0** |
| 50 | 1 438 | 11.98 | 94.86 | 500 | **0** | **0** |
| 100 | 1 065 | 20.52 | 235.75 | 500 | **0** | **0** |

Exactly 500 claims at every scale (one per file), none twice, no file
held by two tasks. The tail latency grows with the agents because each
`claim_next` that finds every remaining task's file held walks up to 256
entries before answering `none`.

### Phase 4 (`examples/collab_bench.rs -- 100 4`, 2026-12-02)

Same setup. Exposure: the collaboration profile has 19 tools, 11 003
bytes (~2 750 tokens, estimate) against 42 822 (~10 705) for memory.

`supersede` against the length of the line (each call reads the version
from the graph inside its transaction), and reading a version:

| Versions | supersede p50 ms (last 20) | version read ms |
| ---: | ---: | ---: |
| 10 | 1.42 | 0.03 |
| 100 | 2.31 | 0.23 |
| 1 000 | 6.46 | 2.14 |

Linear in the length of the line, about 2 µs a version: a line of a
thousand versions costs a few milliseconds.

Every agent replaces the same version at once (through the group-commit
writer, with a barrier), 20 rounds:

| Agents | Attempts/s | p50 ms | p99 ms | Most new versions in a round | New versions | Branches |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 361 | 1.80 | 6.54 | **1** | 20 | **0** |
| 10 | 1 803 | 3.46 | 7.88 | **1** | 20 | **0** |
| 50 | 3 232 | 5.98 | 7.90 | **1** | 20 | **0** |
| 100 | 3 659 | 7.34 | 12.58 | **1** | 20 | **0** |

One new version per round at every scale, no branch: the others were
refused with the current version.

### Phase 5 (`examples/collab_bench.rs -- 100 5`, 2026-12-02)

Same setup. Exposure: the collaboration profile has 20 tools, 12 156
bytes (~3 040 tokens, estimate) against 42 822 (~10 705) for memory.

`events::sync` against the length of the change log (one entry and one
`task.created` per task): catching up on the last 100 events, and one
task's events filtered out of the last 10 000 entries (a full scan):

| Entries | Last 100 p50 ms | One task in the last 10 000 p50 ms | Entries read | Entries read/s |
| ---: | ---: | ---: | ---: | ---: |
| 10 000 | 0.11 | 9.20 | 10 000 | 1 086 663 |
| 100 000 | 0.13 | 9.97 | 10 000 | 1 002 950 |
| 500 000 | 0.15 | 11.53 | 10 000 | 867 304 |

Catching up costs what is read, not the log's length; a narrow filter
reads about a million entries a second, bounded at 10 000 a call.

The expiry sweep's check of a namespace (`next_expiry`, 10 000 times):

| Leases held | p50 µs | p99 µs |
| ---: | ---: | ---: |
| 0 | 0.1 | 0.1 |
| 1 000 | 0.7 | 1.5 |

Agents complete 1 000 tasks (`claim_next`, then `complete`) while a
reader pages through the events 50 at a time, acknowledging each page
and going away for 20 ms every 5 pages; what it received is compared
with the log read whole afterwards:

| Agents | Completions/s | Events in the log | Events received | Absences | Page p50 ms | Page p99 ms | Missing | Duplicates | Out of order |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 280 | 2 000 | 2 000 | 110 | 0.02 | 0.07 | **0** | **0** | **0** |
| 10 | 1 576 | 2 000 | 2 000 | 16 | 0.06 | 0.16 | **0** | **0** | **0** |
| 50 | 3 495 | 2 000 | 2 000 | 8 | 0.46 | 1.05 | **0** | **0** | **0** |
| 100 | 4 262 | 2 000 | 2 000 | 8 | 0.49 | 1.41 | **0** | **0** | **0** |

Exactly what was missed, in order, once, at every scale. The cost of
the annotations on the transitions themselves was not measured apart
(they add a few dozen bytes to an entry the transition already wrote).

### Phase 6 (`examples/collab_bench.rs -- 100 6`, 2026-12-03)

Same setup. Exposure: memory 39 tools, 43 893 bytes (~10 973 tokens,
was 42 822); collaboration 22 tools, 13 538 bytes (~3 384 tokens).

A task's latest checkpoint against the number of checkpoints in the
namespace (ten a task), through the index and by reading them all (what
`resume` did before), and saving one:

| Checkpoints | Indexed p50 ms | Reading them all p50 ms | Saving one p50 ms |
| ---: | ---: | ---: | ---: |
| 1 000 | 0.037 | 1.69 | 1.55 |
| 10 000 | 0.044 | 18.02 | 1.69 |
| 50 000 | 0.041 | 95.74 | 1.93 |

Flat through the index; saving costs a durable write whatever the count.

Tokens (bytes / 4) of answers, first, then again with what the agent
holds (`known` and `known_cursor`, `known_checkpoint`): nothing changed,
then one memory edited in place:

| Answer | First | Again, nothing changed | Again, one memory changed |
| --- | ---: | ---: | ---: |
| `palace_enter` (30 memories, budget 6 000) | 2 542 (30 sent) | 201 (0 sent, 30 held) | 263 (1 sent, 29 held) |
| `context` (budget 1 500) | 921 (20 sent) | 13 (0 sent, 20 held) | 60 (1 sent, 19 held) |
| `task_resume` | 202 | 66 | – |

What is held is not sent again; what changed is, alone. What remains of
`palace_enter` is the room's map and the answer's frame (Phase 7).

### Phase 7 (`examples/collab_bench.rs -- 100 7`, 2026-12-03)

Exposure (`tools/list`) per profile, against the baseline's 42 822 bytes
for every client:

| Profile | Tools | Bytes | ~Tokens (bytes / 4) |
| --- | ---: | ---: | ---: |
| memory (default) | 39 | 44 268 | 11 067 |
| core | 15 | 20 225 | 5 056 |
| admin | 15 | 10 703 | 2 675 |
| collaboration | 24 | 15 073 | 3 768 |
| worker | 15 | 10 282 | 2 570 |
| core,worker | 29 | 29 929 | 7 482 |
| all | 63 | 59 340 | 14 835 |

(`batch` counts in each profile but `memory`.) An agent that works on
tasks and keeps memories (`core,worker`) is sent 7 482 tokens instead of
the 14 835 of every tool.

Whole `tools/call` results (text, structured content, flags), ~tokens:

| Answer | Full | Lean | Brief | Brief and lean |
| --- | ---: | ---: | ---: | ---: |
| `recall` (10 results) | 2 221 | 965 | 1 135 | 589 |
| `context` (budget 1 500) | 724 | 724 | - | - |
| `palace_enter` (30 memories, budget 1 500) | 3 937 | 1 877 | 2 368 | 1 206 |
| `changes` (20 entries) | 3 333 | 1 271 | 1 281 | 691 |
| `resume` | 85 | 45 | - | - |
| `task_list` (20 tasks) | 851 | 468 | - | - |
| `events_sync` (20 events) | 1 642 | 886 | - | - |

`context` answers text only (no structured copy), so `lean` changes
nothing there. Against the baseline (§4.2), `palace_enter` with 30
memories went from 14 903 bytes (~3 726 tokens) to ~1 206 tokens
brief and lean, its frame now holding the room's tasks and conflicts.

Starting work (50 agents, lean answers, means):

| Way | Calls | ~Tokens of answers | ms |
| --- | ---: | ---: | ---: |
| `agent_register`, `task_list` ×2, `events_sync` | 4 | 266 | 2.16 |
| `agent_start` | 1 | 181 | 2.09 |

Twenty memories (lean answers):

| Way | Calls | ~Tokens sent | ~Tokens of answers | ms |
| --- | ---: | ---: | ---: | ---: |
| `remember` ×20 | 20 | 751 | 670 | 49.50 |
| `batch` | 1 | 919 | 542 | 39.21 |

A batch sends more (each call names its tool) and gets back less; what
it saves is model turns: twenty round trips through the model become
one.

### Phase 8 (`tests/cluster_collaboration.rs`, 2026-12-03)

Three `grafeno serve` processes on one machine (Docker), `tick_ms` 20,
durable files. Medians of 50 calls, release build:

| Call | Through the leader | Through a follower (forwarded) |
| --- | ---: | ---: |
| `task_get` (a read) | 0.60–0.74 ms | 1.26–1.51 ms |
| `task_list` ready (a read) | 0.60–0.86 ms | 1.30–1.67 ms |
| `agent_register` (a write through the cluster's log) | 10.6–11.0 ms | 10.0–10.2 ms |

Forwarding costs about 0.7 ms a call; a write costs the cluster's
durable commit (a majority's fsync), which hides it.

Leader killed after a quarter of 40 tasks, six agents (14 runs, debug and
release): a new leader in 206–311 ms; every task done 0.85–0.97 s after
the kill, or 5.2–5.3 s when a claim granted just before the kill lost its
answer and its 5 s lease had to end first. In every run: 0 tasks claimed
while held, 0 completed twice, 0 fencing tokens given twice, 26–28 claims
after the change of leader with higher tokens.

### Phase 9 (three agent CLIs, 2026-12-03)

**Token efficiency (§26 of the specification).** One piece of work (a
four-step plan, "migrate billing to events") over three sessions, each
session a new headless run of the CLI that must find which step is next
and record that it did it. Every CLI had the same server attached in the
three strategies (the same tool definitions), so what changes is what
the session reads and how many turns it takes:

- **A, full context**: the prompt carries the whole project (80
  decisions, about 3 200 tokens, and the work log); no tool is called.
- **B, memory tools**: `resume` to find where the work stands,
  `checkpoint` to record it.
- **C, collaborative memory**: `agent_start`, `task_claim`,
  `task_resume`, `task_checkpoint`, `task_end` (release); also with
  `batch` (three calls: `agent_start`, then claim and resume, then
  checkpoint and release).

Every strategy did the work right in every session (the right step
each time, the checkpoints in order), after the `batch` fix above.

*Estimated* (characters / 4 of what the session is given to read: the
prompt's project content, or the tools' answers, read back from the
server):

| Strategy | Read per session, ~tokens |
| --- | ---: |
| A, full context | 3 246–3 262 (grows with the project) |
| B, memory tools | 241–267 |
| C, collaborative | 156 |
| C with `batch` | 178 |

*Measured* (each CLI's own usage report, input tokens per session, mean
of three; output in brackets). Numbers are comparable down a column,
never across columns: the three CLIs count with different tokenizers,
send different system prompts, and report caching differently (A counts
its cached input inside its input; B and C report it apart, and are
shown here as their sum).

| Strategy | CLI A | CLI B | CLI C |
| --- | ---: | ---: | ---: |
| No work at all (the CLI's own fixed cost) | 23 427 (13) | 17 671 (1 217) | 10 693 (850) |
| A, full context | 26 393 (34) | 20 715 (3 083) | 14 053 (1 511) |
| B, memory tools | 100 996 (228) | 78 997 (2 834) | 35 251 (4 862) |
| C, collaborative | 165 002 (371) | 159 319 (4 011) | 75 153 (6 023) |
| C with `batch` | 132 135 (369) | 108 127 (5 704) | 77 803 (12 631) |

Of that input, the part not served from the CLI's cache (mean):

| Strategy | CLI A | CLI B | CLI C |
| --- | ---: | ---: | ---: |
| No work at all | 1 027 | 8 711 | 10 693 |
| A, full context | 12 441 | 19 051 | 14 053 |
| B, memory tools | 9 519 | 27 754 | 16 069 |
| C, collaborative | 13 493 | 23 682 | 24 203 |
| C with `batch` | 6 439 | 40 500 | 24 524 |

What this says:

- What the session reads from Grafeno is small and flat: 156–267 tokens
  against 3 250 for the whole project, which grows with it. That part
  of the specification's target holds.
- But the CLIs' measured input is ruled by their turns, not by what the
  tools answer: each model call sends the conversation again (system
  prompt, tool definitions, the turns so far), 10 000–28 000 tokens a
  call here. Five tool calls cost more than reading a 3 200-token
  project once. With these CLIs, full context is the cheapest way in
  measured tokens until the project's context is larger than the
  turns' cost, roughly 60 000–140 000 tokens here; a real project's
  memory passes that, and full context then stops fitting at all.
- Fewer turns is what saves: `batch` took CLI A from 165 002 to 132 135
  and CLI B from 159 319 to 108 127. CLI C runs the tools inside one
  turn of its own, so it gained nothing from `batch` and spent more
  output thinking about it.
- Most of the repeated input is served from the CLIs' caches: the
  uncached part of the collaborative strategy (6 439–24 524) is of the
  same order as full context's (12 441–19 051).
- Strategy A has no coordination: two agents reading the same log both
  take the next step. B and C cost turns and give what A cannot: one
  owner per task, fencing, a checkpoint any agent can take up.

**Scenarios A–L.** Every step was one headless session; the input of one
step, by CLI: A 71 000–198 000 (1–5 tool calls), B 55 000–159 000, C
33 000–87 000; 9.6–59.8 s a step. These are interoperability runs, not
load: load and concurrency are measured below with deterministic
clients.

**Final run of the deterministic benchmarks** (`examples/collab_bench.rs
-- 100`, every phase in one run, release build, Docker, after the fixes
of this phase), against each phase's own run:

| Measure | That phase | Final |
| --- | ---: | ---: |
| Heartbeats/s, 100 agents (Phase 1) | 1 471 878 | 1 492 086 |
| Claims/s, 1 / 10 / 50 / 100 agents (Phase 2) | 658 / 820 / 3 563 / 2 768 | 556 / 888 / 3 003 / 2 301 |
| Duplicate owners (Phase 2) | 0 | 0 |
| `claim_next` p50 at 50 000 tasks (Phase 3) | 1.32 ms | 1.40 ms |
| Cycle check, chain of 5 000 (Phase 3) | 12.43 ms | 15.92 ms |
| Concurrent `claim_next`, 100 agents: claims/s, duplicates, files held twice (Phase 3) | 1 065, 0, 0 | 1 116, 0, 0 |
| `supersede` p50 at 1 000 versions (Phase 4) | 6.46 ms | 5.03 ms |
| Same version replaced by 100 agents: attempts/s, most new versions a round, branches (Phase 4) | 3 659, 1, 0 | 4 192, 1, 0 |
| Last 100 events at 500 000 entries, p50 (Phase 5) | 0.15 ms | 0.14 ms |
| 1 000 completions with a reader coming and going, 100 agents: missing, duplicated, out of order (Phase 5) | 0, 0, 0 | 0, 0, 0 |
| A task's latest checkpoint at 50 000, p50 (Phase 6) | 0.04 ms | 0.041 ms |
| `palace_enter` again, nothing changed (Phase 6) | 201 | 201 |
| `tools/list`, `worker` (Phase 7) | 10 282 bytes, 15 tools | 10 736 bytes, 16 tools |
| `agent_start` against four calls (Phase 7) | 181 against 266 tokens | 181 against 266 tokens |

Every guarantee holds at every scale measured (no duplicate owner, no
file held twice, one new version per round, no event missing). Timings
move within the run-to-run noise of a Docker volume on this machine
(single-agent claims 556–658/s between runs); the
`worker` profile grew by `knowledge_contradict` (+454 bytes).

## 14. Acceptance criteria of the initiative

Those of the specification (§28): shared knowledge; replacement without
losing history; contradictions never lost silently; atomic leases; renew,
release, hand off and recover tasks; expired leases cannot modify; no
duplicate leases; continuation from checkpoints; shared resource
coordination; incremental changes; permissions on every interface; the
palace as shared space; MCP tools working with the available CLI agents;
verifiable token measurements; concurrency and performance benchmarks;
no unjustified regression; can be disabled; no external services; no AI
model in the engine; compatibility kept.

Where each stands at the end (2026-12-03):

| Criterion | Evidence |
| --- | --- |
| Shared knowledge, replacement without losing history | Phase 4 tests; scenario G (§11, Phase 9) |
| Contradictions never lost silently | Phase 4 tests; scenario H, after two fixes found by it |
| Atomic leases, no duplicate leases, expired leases cannot modify | Phase 2 and 3 measurements (0 duplicate owners up to 1 000 agents); Phase 8 cluster runs; scenarios A–E, K |
| Renew, release, hand off and recover tasks; continuation from checkpoints | Phases 2, 3, 6; scenarios B, C, F, K; `examples/two_agents.rs` |
| Shared resource coordination | Phase 3 (0 files held twice); scenario J |
| Incremental changes | Phase 5 (0 missing, duplicated or out of order); scenarios G, I |
| Permissions on every interface | Phases 1 and 2 (agents bound to their principal; GQ, REST and batches refuse collaboration records); rights by namespace on the tools |
| The palace as shared space | Phase 6; scenario L |
| MCP tools working with the available CLI agents | Phase 9: three CLIs of three providers, scenarios A–L |
| Verifiable token measurements | Phases 7 and 9, estimated and measured apart; with these CLIs, the turns' cost rules the measured input (§13, Phase 9) |
| Concurrency and performance benchmarks; no unjustified regression | §13, per phase and the final run of Phase 9 |
| Can be disabled | `[collaboration] enabled = false`: tools neither listed nor run (tested) |
| No external services; no AI model in the engine | nothing added beyond the engine's own dependencies |
| Compatibility kept | default MCP listing unchanged, HTTP API version 1, every addition a capability (Phase 10), replication format 9 refused until every member reads it |

## 15. Progress

| Date | Step | Commit |
| --- | --- | --- |
| 2026-12-02 | Phase 0 started: audit of `dd1a099`, capability classification, design, risks, phases | `3b14f2c` |
| 2026-12-02 | Windows Application Control blocks every newly built binary (os error 4551, also after deleting them): builds, tests and measurements moved to Docker (`rust:1.99.1-bookworm`) | — |
| 2026-12-02 | Engine baseline (`cargo bench -p grafeno --bench engine`, Docker) recorded in §4.1 | `c9772a1` |
| 2026-12-02 | `examples/collab_baseline.rs`: MCP exposure and answer sizes, claims with today's primitives (1–1 000 agents), presence as graph writes; results in §4.2 | `c9772a1` |
| 2026-12-02 | **Phase 0 done**: every capability classified (§3), design (§6–9), contracts (§8), baseline (§4); pushed | `c9772a1` |
| 2026-12-02 | CI's check that docs name no other product failed on §1 (it named three external services): reworded | `57f5ddd` |
| 2026-12-02 | Phase 1: `collab::identity` and `collab::presence` in `grafeno-memory`, 7 unit tests | `16794cf` |
| 2026-12-02 | Phase 1: `[collaboration]` settings, shared presence, `agent_*` MCP tools with compact answers, tool profiles, `grafeno mcp --profile`, `GET /v1/{ns}/tools?profile=`; 5 integration tests; all `grafeno-memory` and `grafeno-server` suites pass | `57f5ddd` |
| 2026-12-02 | Phase 1 measured (`examples/collab_bench.rs`, §13): heartbeats 0 commits, ~1 µs; collaboration profile ~490 tokens against ~10 700 | `57f5ddd` |
| 2026-12-02 | **Phase 1 done**; pushed. CI's server suite failed once on `transactions::a_crash_before_commit_leaves_nothing` (connection reset by the server it starts, a test that predates this work and does not touch collaboration); re-run | `57f5ddd` |
| 2026-12-02 | Phase 2: engine guard for protected records (`@collab`, `WriteTx::collaborative`), `ReadTx::state_range`; `:Agent` projections protected | `de4601e` |
| 2026-12-02 | Phase 2: `collab::tasks` (leases, fencing tokens, expiry index, history), 11 unit tests | `7df179e` |
| 2026-12-02 | Phase 2: `task_*` MCP tools, lease policy settings, 3 integration tests (simultaneous claims, release and stale lease, GQ/REST/batch refused); a privilege bug of local `--as` processes found and fixed; whole workspace passes (154 suites) | `2e87f09` |
| 2026-12-02 | Phase 2 measured (§13): 0 duplicate owners from 1 to 1 000 agents, throughput and latency within noise of the baseline | `2e87f09` |
| 2026-12-02 | Engine bench with the protected-records guard (§4.1, Phase 2 column): every operation within noise of the baseline or faster; no regression | `2e87f09` |
| 2026-12-02 | **Phase 2 done**; pushed | `2e87f09` |
| 2026-12-02 | Phase 3: `WriteTx::state_range`; `collab::tasks` dependencies (cycle check), ready index `collab.ready`, `claim_next`, block, unblock, hand-off; `collab::resources` (exclusive, shared, all or none, bound to the lease's token); 8 unit tests | `339ebc0` |
| 2026-12-02 | Phase 3: MCP `task_claim` without id, `task_list` `ready`, `task_end` block and handoff, `task_depend`, `task_unblock`, `resource_reserve`, `resource_release`; integration test of a task graph with resources over MCP; tests and examples renamed to neutral agent ids | `ab7d22c` |
| 2026-12-02 | Phase 3 measured (§13): `claim_next` flat from 1 000 to 50 000 tasks; 0 duplicates, 0 files held twice up to 100 agents; the cycle check was quadratic (486 ms at 5 000), made linear (12 ms) | `ab7d22c` |
| 2026-12-02 | **Phase 3 done**; pushed (Phase 2 CI and Installers green on `3cb9db0`) | `ab7d22c` |
| 2026-12-02 | Phase 4: `collab::knowledge` (versions read from the line of `supersedes` facts, `supersede` with expected version, `contradict`, `resolve`, `line`), 6 unit tests | `9aa3419` |
| 2026-12-02 | Phase 4: MCP `knowledge_get`, `knowledge_supersede`, `knowledge_contradict`, `knowledge_resolve`; integration test of two agents replacing one version; collaboration profile check relaxed to a third of the memory tools (11 003 bytes) | `8a7975a` |
| 2026-12-02 | Phase 4 measured (§13): one new version per round and no branch with up to 100 agents at once; supersede linear in the line (6.5 ms at 1 000 versions) | `8a7975a` |
| 2026-12-02 | **Phase 4 done**; pushed (Phase 3 CI and Installers green on `7b13b62`) | `8a7975a` |
| 2026-12-02 | Phase 5: `grafeno::ChangeEvent` on change log entries (`WriteTx::annotate_node`, `annotate_edge`); task, knowledge and agent transitions say what they did; `collab::events` (sync with filters, cursors kept per reader, snapshot on a gap), 5 unit tests and one engine test | `a656197` |
| 2026-12-02 | Phase 5: MCP `events_sync`; `events` filter on `/changes` (JSON and stream) and webhooks; periodic expiry sweep on the leader; integration test of a reconnecting agent (claims, completions and an expired lease, then nothing new); whole workspace passes (154 suites) | `30f1f3e` |
| 2026-12-02 | Phase 5 measured (§13): 0 missing, 0 duplicated, 0 out of order with up to 100 agents and a reader coming and going; catching up costs what is read (0.15 ms for 100 events at 500 000 entries) | `bfda4b7` |
| 2026-12-02 | **Phase 5 done**; pushed (Phase 4 CI and Installers green on `a263c72`) | `bfda4b7` |
| 2026-12-03 | Phase 6: extended checkpoints with indexes by task and by what they are about (F4); `collab::tasks::checkpoint` and `resume`; tasks in rooms; `palace_enter` open tasks and contradictions; differential context (`versions`, `known`, `known_cursor`); maintenance leaves coordination state alone (F6); 5 tests | `dc269c0` |
| 2026-12-03 | Phase 6: MCP `task_checkpoint`, `task_resume`; `known` on `context` and `palace_enter`; `checkpoint` takes room, commit, tests, blockers; integration tests of a task taken up from its checkpoint and of a differential context; whole workspace passes (155 suites) | `68c08ea` |
| 2026-12-03 | Phase 6 measured (§13): checkpoint lookup flat at 0.04 ms up to 50 000 (96 ms reading them all); `palace_enter` 2 542 → 201 tokens when nothing changed | `c073c8a` |
| 2026-12-03 | **Phase 6 done**; pushed (Phase 5 CI and Installers green on `9ed55aa`) | `c073c8a` |
| 2026-12-03 | Phase 7: profiles `core`, `admin`, `worker` and the `lean` modifier; `detail: "brief"` on `recall`, `palace_enter`, `changes`; `agent_start` (held tasks read from the leases, `tasks::held_by`); `batch` (up to 50 calls); `tests/profiles.rs` (5); whole workspace passes (156 suites) | `100bf0c` |
| 2026-12-03 | Phase 7 measured (§13): default exposure 44 268 bytes (+0.9 %), `core` 46 %, `worker` 23 % of it; `lean` halves answers; `palace_enter` brief and lean 31 % of full; `agent_start` 1 call instead of 4 | `100bf0c` |
| 2026-12-03 | **Phase 7 done**; pushed (Phase 6 Contribution checks green on `0ba3d64`; its Installers run was cancelled by the next push and covered by Phase 7's, green on `4536024`) | `4536024` |
| 2026-12-03 | Phase 8: replication entry format 9 for change log entries with domain events (refused while a member reads less); an annotation-only transaction replicates its event (it made no entry before); engine test | `df2b6c0` |
| 2026-12-03 | Phase 8: tool calls on a cluster run on the leader (followers forward), MCP writes through `Node::write`; presence the leader's; `grafeno mcp --db` refuses a member's file; process cluster test with the leader killed mid-run; whole workspace passes (157 suites) | `7568469` |
| 2026-12-03 | Phase 8 measured (§13): 14 runs, 0 tasks claimed while held, 0 fencing tokens twice; new leader in ~0.3 s; forwarding ~0.7 ms a call | `7568469` |
| 2026-12-03 | **Phase 8 done**; pushed (Phase 7 CI and Installers green on `4536024`) | `de26946` |
| 2026-12-03 | Phase 9: three agent CLIs of three providers checked (versions, MCP configuration, headless modes, usage reports) and run against an isolated server and namespace in Docker, with temporary configurations backed up and restored; the first smoke run of CLI B reached another tool's user-level MCP servers (see Phase 9) and was isolated | — |
| 2026-12-03 | Phase 9: scenarios A–G, I, J pass with the three CLIs; H found that a worker could not record a contradiction: `knowledge_contradict` added to `worker` | `c4b01bf` |
| 2026-12-03 | Phase 9: H found a contradiction resolved the wrong way round: `knowledge_get` names each side of a conflict with its text; H passes | `a5a1f97` |
| 2026-12-03 | Phase 9: K (server restarted mid-lease) and L (collaborative palace) pass; L confirmed knowledge is deduplicated by `name`, not by text | — |
| 2026-12-03 | Phase 9: token benchmark (strategies A, B, C, C with `batch`, three CLIs, measured and estimated apart) found a batch releasing a task after its checkpoint failed: `batch` stops at the first error by default | `8c47dfa` |
| 2026-12-03 | Phase 9 measured (§13): Grafeno's answers 156–267 tokens a session against 3 250 for full context, but the CLIs' measured input is ruled by their turns; final deterministic run, every guarantee holds | — |
| 2026-12-03 | **Phase 9 done**; pushed (Phase 8 CI and Installers green on `de26946`) | `4caf541` |
| 2026-12-03 | Phase 10: four tool descriptions carried runs of spaces sent on every `tools/list`; fixed, with a test over every tool definition | `34a7984` |
| 2026-12-03 | Phase 10: capabilities `collaboration`, `tools.profiles`, `changes.events`, `cluster.tools` in `/v1/about` (missing since Phases 1–8); HTTP and MCP reference in the server README (it still said the tools route refused on a cluster) | `c4cfd9e` |
| 2026-12-03 | Phase 10: guide [docs/collaboration.md](collaboration.md), `examples/two_agents.rs`, `collaboration.*` set by command (test), CHANGELOG; whole `grafeno-server` suite and the docs names test pass | `3c0a382` |
| 2026-12-03 | **Phase 10 done**; the initiative is complete; pushed (Phase 9 CI and Installers green on `4caf541`) | — |
