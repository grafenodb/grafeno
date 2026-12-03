# Advanced multi-agent collaborative memory

**Status: Phases 0 (audit and baseline) and 1 (identity and presence) done on 2026-12-02; Phase 2 (task leasing) next.**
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

| Operation | Baseline (`dd1a099`) |
| --- | ---: |
| Write 100 nodes with text in one transaction | 11.5 ms (10.7–12.3) |
| Write 1 node with text and a 64-d vector (2k nodes) | 3.34 ms (3.18–3.45) |
| Write 1 edge (own transaction) | 115 µs (109–121) |
| Get a node (10k nodes) | 0.77 µs |
| Neighbors, both directions (10k nodes, 40k edges) | 24.1 µs |
| k-hop, depth 2 | 10.2 µs |
| Shortest path, at most 6 hops | 1.84 ms |
| BM25, 3-word query, top 10 (10k notes) | 223 µs |
| HNSW top 10, 10k × 128-d, `ef` 32 / 64 / 128 | 0.57 / 0.98 / 1.73 ms |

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
| Resource | node `:Resource` (`key`, kind) | unique key per namespace |
| Reservation | record in `state` per resource (`collab.reservation`) + edge `requires` from tasks | resource key |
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
  (documented, Phase 8).
- **D6. Event types travel in change log entries** (an optional `event`
  field and the entity's `v`): no second log. Optional serde fields keep
  old entries, old readers and replication compatible.
- **D7. Versions** are a `version` property maintained by the
  collaboration transitions on protected entities and knowledge versions;
  ordinary nodes are not touched.
- **D8. Task eligibility uses an index**, not a scan: a composite
  property index on (status, priority) of tasks, or a `state` queue,
  whichever the Phase 3 measurement favors.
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

### Phase 2 — Task leasing

Tasks: task records, D1–D4, claim, renew, release (with reason and
checkpoint), complete, fail, cancel, expiry, fencing tokens, idempotent
release, history of leases, guard against generic writes.
Acceptance: concurrent claims (1–1 000 agents) never yield two owners;
a stale lease or fence is refused for every protected operation; a late
release does not touch a later lease; every transition tested;
throughput and latency measured against the baseline.

### Phase 3 — Task graph and resources

Tasks: dependencies (required, optional), cycle detection, priorities,
required capabilities and resources, `task_claim_next` through an index,
block/unblock, hand-off, resource reservations (exclusive, shared read,
several at once in a fixed order), expiry.
Acceptance: eligible tasks found without scanning; no deadlock by
construction; incompatible reservations detected; tests and measurements.

### Phase 4 — Knowledge synchronization

Tasks: versions on knowledge, `memory_supersede` with expected version,
history, contradictions with explicit resolution, evidence, distinction
of update, correction, supersession, invalidation, retraction, deletion.
Acceptance: current knowledge first, history kept, contradiction never
silent supersession, no last-write-wins; tests.

### Phase 5 — Event distribution

Tasks: domain event types and versions in the log (D6), filters by type,
task, palace/room, entity; persistent cursors per agent; reconnection;
gap recovery by snapshot; SSE and webhooks carry the new events.
Acceptance: an agent reconnecting with its cursor gets exactly what it
missed, in order; nothing new is `{"cursor": …, "changes": []}`; tests.

### Phase 6 — Collective working memory

Tasks: extended checkpoints (task, lease, session, room, commit, tests,
blockers, next), checkpoint lookup by index (F4), `task_resume`,
differential context with `known`, palace sections in `palace_enter`,
maintenance protection (F6).
Acceptance: another agent continues a task from a checkpoint alone;
`known` versions are not sent again; tests and token measurements.

### Phase 7 — MCP and tokens

Tasks: profiles (D9), compact answers (D10), budgets on content and
envelope, progressive detail, combined entry tool, batch operations,
measured tool exposure.
Acceptance: the tokens of the initial tool exposure per profile and of
each answer measured against the baseline; text-only clients work.

### Phase 8 — Distributed consistency and recovery

Tasks: claims through any member go to the leader; fencing across leader
changes; restarts; read consistency for sync; presence across members;
unsafe configurations refused.
Acceptance: cluster tests (claims through different members, leader
killed mid-run) with no duplicate owner; anything single-node only is
documented and blocked.

### Phase 9 — Real integration

Tasks: three installed agent CLIs against an isolated test server and
namespace, scenarios A–L of the specification, final benchmarks, token
efficiency benchmark (strategies A, B, C).
Acceptance: every scenario run and recorded with its outcome; token
numbers separated into estimated and measured.

### Phase 10 — Documentation and stabilization

Tasks: technical docs, MCP reference, HTTP contracts, examples,
compatibility notes, results, limits, SDK and Studio preparation.
Acceptance: docs match the code; CHANGELOG; CI green.

## 12. Testing

- Unit tests per transition in `grafeno-memory`; engine guard tests in
  `grafeno`; MCP and HTTP tests in `grafeno-server`.
- Concurrency tests through the group-commit `Writer` with many threads.
- Cluster tests with the existing in-process cluster harness.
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

## 15. Progress

| Date | Step | Commit |
| --- | --- | --- |
| 2026-12-02 | Phase 0 started: audit of `dd1a099`, capability classification, design, risks, phases | `3b14f2c` |
| 2026-12-02 | Windows Application Control blocks every newly built binary (os error 4551, also after deleting them): builds, tests and measurements moved to Docker (`rust:1.99.1-bookworm`) | — |
| 2026-12-02 | Engine baseline (`cargo bench -p grafeno --bench engine`, Docker) recorded in §4.1 | `c9772a1` |
| 2026-12-02 | `examples/collab_baseline.rs`: MCP exposure and answer sizes, claims with today's primitives (1–1 000 agents), presence as graph writes; results in §4.2 | `c9772a1` |
| 2026-12-02 | **Phase 0 done**: every capability classified (§3), design (§6–9), contracts (§8), baseline (§4); pushed | `c9772a1` |
| 2026-12-02 | CI's check that docs name no other product failed on §1 (it named three external services): reworded | _this commit_ |
| 2026-12-02 | Phase 1: `collab::identity` and `collab::presence` in `grafeno-memory`, 7 unit tests | `16794cf` |
| 2026-12-02 | Phase 1: `[collaboration]` settings, shared presence, `agent_*` MCP tools with compact answers, tool profiles, `grafeno mcp --profile`, `GET /v1/{ns}/tools?profile=`; 5 integration tests; all `grafeno-memory` and `grafeno-server` suites pass | _this commit_ |
| 2026-12-02 | Phase 1 measured (`examples/collab_bench.rs`, §13): heartbeats 0 commits, ~1 µs; collaboration profile ~490 tokens against ~10 700 | _this commit_ |
| 2026-12-02 | **Phase 1 done** | _this commit_ |
