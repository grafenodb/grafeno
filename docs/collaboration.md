# Collaborative memory: several agents on one memory

Several AI agents, of any provider, model or runtime, can work at once on
one Grafeno memory: each with its own identity and sessions, taking tasks
one at a time under a lease, reserving the files or modules a task
touches, replacing knowledge without losing what it replaced, keeping
contradictions open until someone settles them, and catching up on what
the others did from a cursor. Grafeno stores and guards that state; it
does not run, plan or schedule the agents.

Everything here is a set of MCP tools, also callable over HTTP
(`POST /v1/{ns}/tools/{name}`). The design, the decisions and the
measurements behind it are in
[ADVANCED_MULTI_AGENT_COLLABORATIVE_MEMORY.md](ADVANCED_MULTI_AGENT_COLLABORATIVE_MEMORY.md).

## Setting it up

One server owns the database; every agent reaches it with its own key:

```bash
grafeno serve --db team.redb --token "$OWNER_TOKEN"
grafeno keys create backend-agent --grant team:write --config grafeno.toml   # one key per agent
```

Each agent's MCP client starts `grafeno mcp` pointed at the server, with
the tools it needs:

```json
{
  "mcpServers": {
    "grafeno": {
      "command": "grafeno",
      "args": ["mcp", "--url", "http://127.0.0.1:7810", "--namespace", "team",
               "--profile", "worker,core,lean", "--token", "<the agent's key>"]
    }
  }
}
```

Without `--profile`, an agent gets the memory tools only (as before this
existed). The profiles, combinable with commas (also
`GRAFENO_MCP_PROFILE`, and `?profile=` on `GET /v1/{ns}/tools`):

| Profile | Tools |
| --- | --- |
| `memory` (default) | every memory tool |
| `core` | the memory tools an agent at work uses: `context`, `recall`, `remember`, `relate`, `update`, `forget`, `get_node`, `checkpoint`, `resume`, `changes`, `feedback`, `palace_map`, `palace_enter`, `palace_anchor`, `used_together` (the memories that helped together, toward engrams), and, when a fact relates several nodes at once, `relate_group` (a hyperedge) |
| `admin` | the memory tools that look after the memory: maintenance, merges, reviews, summaries, contradictions, timelines |
| `worker` | what an agent taking tasks uses: `agent_start`, `agent_heartbeat`, `agent_disconnect`, `task_list`, `task_claim`, `task_renew`, `task_checkpoint`, `task_resume`, `task_end`, `resource_reserve`, `resource_release`, `knowledge_get`, `knowledge_supersede`, `knowledge_contradict`, `events_sync` |
| `collaboration` | every collaboration tool: the above and `agent_register`, `agent_list`, `task_create`, `task_get`, `task_cancel`, `task_depend`, `task_unblock`, `knowledge_resolve`, `goal_join`, `goal_get`, `goal_end` |
| `all` | everything |
| `read-only` | only the tools that read |
| `lean` | a modifier: each answer's JSON once, compact, in its text (about half the tokens) |

`batch` comes with every profile but `memory` alone. A typical split: the
agents that do the work get `worker,core,lean`; whoever plans the work
and settles disputes (a person through Studio or a coordinating agent)
gets `collaboration,core`.

The `[collaboration]` settings (defaults shown), in `grafeno.toml` or by
command (`grafeno config set collaboration.lease_default_secs 600`; GQ:
`ALTER SERVER SET collaboration.lease_default_secs = 600`), taken when
the server restarts:

```toml
[collaboration]
enabled = true                # false: the collaboration tools are neither offered nor run
presence_secs = 60            # present this long after a heartbeat
max_present = 10000           # sessions present at once per namespace
max_sessions_per_agent = 16   # open at once; the oldest closes beyond
lease_default_secs = 900      # a claim that names no length
lease_min_secs = 5
lease_max_secs = 86400        # longer requests get this
```

## An agent's session

```text
agent_start {agent_id: "backend-agent", capabilities: ["rust"]}
  → {session, held: [...], ready: [...], events: {waiting}}
task_claim {session, id?}                     → {id, lease, fence, expires_at}
task_resume {id}                              → the task, its latest checkpoint, its last events
  … work; task_renew {id, lease, fence} before expires_at …
task_checkpoint {id, lease, fence, summary, done, next, files, commit, tests}
task_end {id, lease, fence, how: "complete"}  (or release, fail, block, handoff)
```

- **`agent_start`** registers the agent (or takes up a session still
  open with `session`) and answers in one call with the tasks it holds
  (with their lease and fence: an agent that restarts goes on with them),
  the tasks it can claim now (`ready`, five by default) and how many
  events wait after its kept cursor. An agent is bound to the key, account
  or `--as` name that registered it; nobody else can open its sessions.
- **Presence** is in memory: `agent_heartbeat` writes nothing, and an
  agent is present for `presence_secs` after its last one. `agent_list`
  shows who is present (or, with `all`, every registered agent). An
  agent that stops sending heartbeats without `agent_disconnect` (it
  crashed, hung, or lost the network) is marked `agent.absent` on the
  change log, once, the next time someone reads the events.

## Tasks

`task_create` makes a pending task with an `id` of your own (such as
`task-042`), a `title`, a `priority` (higher first), the `requires`
capabilities a claimant must declare, `depends_on` (tasks that must be
completed first; `{task, optional: true}` only orders), `resources` its
claim takes and the palace `room` it belongs to.

**One holder at a time.** `task_claim` is decided in one write
transaction: of any number of agents claiming at once, one gets
`{lease, fence, expires_at}` and the others a refusal that names the
owner. Without `id`, it takes the best task the agent can claim now
(ready, highest priority, oldest first). Every later call on the task
presents the lease and its **fencing token**, a number that only grows:
a lease that expired or was taken over is refused, so an agent that was
paused, partitioned or slow can never overwrite the work of the one that
took over.

Refusals are answers, not errors (`{ok: false, error, owner?, …}`):

| `error` | Meaning |
| --- | --- |
| `unavailable` | another agent holds it, or it is not claimable now (done, cancelled, blocked) |
| `waiting` | it depends on tasks not completed yet |
| `capabilities` | the agent lacks what it `requires` (`missing` lists them) |
| `resources` | a resource its claim takes is held (`conflicts` names the task and agent) |
| `version` | it changed since the version the agent read (`expected_version`) |
| `stale` | the lease presented is older than the task's current one |
| `expired` | the lease's time is over |
| `not_holder` | the lease is not the agent's |
| `none` | (without `id`) nothing is ready for the agent |

With `none`, the answer says why: `waiting` lists the open tasks, each
with its `owner` and `expires_at` when someone holds it and `blocked_by`
when it waits on tasks not completed, plus `next_expiry` (the first
lease to run out) and a `hint`. To wait for a task to come free, call
`events_sync` with `wait_seconds` rather than claiming again and again.

**Leases expire by the server's clock.** `task_renew` extends one before
`expires_at` (`start: true` marks the task in progress); past it, the
task is pending again and its history says `expired`. On a cluster the
leader's clock decides.

**Ending a lease**: `task_end` with `how`:
`complete`, `fail`, `release` (give it back, pending), `block` (until
`task_unblock`), or `handoff` with `to` (kept for that agent a while).
Name a `checkpoint` to resume from. `task_cancel` (its creator or an
administrator) ends any lease on it.

**Dependencies**: `task_depend {id, on}` adds one; a dependency that
would close a cycle is refused with the cycle's path.

**Checkpoints**: `task_checkpoint` (holder only) saves where the task
stands (summary, done, next, decisions, files, commit, tests, blockers)
so that another agent can go on from it alone; `task_resume` gives
anyone the task, its latest checkpoint and its last events
(`known_checkpoint`: not again if it is still the latest). The memory's
own `checkpoint` and `resume` work as before, and take a `room`.

`task_get` (with `history`) and `task_list` (`status`, `ready`, pages)
read tasks.

## Goals: one piece of work for agents given the same request

Agents of different people, given the same request ("build me a notes
app"), would each do it alone, and the fastest one finishing would not
stop the others. A goal makes it one piece of work:

```text
goal_join {title: "<the request, as the user gave it>"}
  → {id, role: "planner" | "member" | "done", tasks: {...}, open: [...], next}
```

- **The first to ask opens it** (`role: "planner"`) and plans it as tasks:
  `task_create` with `goal` (and `depends_on` between them). Of agents
  asking at once, one opens it and the rest join: it is decided in one
  write transaction.
- **The others join it** (`role: "member"`): they claim its tasks instead
  of starting on their own; with no task yet, they wait for the plan
  (`events_sync` with `wait_seconds`).
- **A goal is found** by `id`, else by the same title (case, accents, spaces
  and punctuation aside), else it is the namespace's one open goal (the same
  request, worded otherwise). Pass an `id` for a separate piece of work
  while another goal is open.
- **Closing it**: `goal_end {id, how: "complete", summary}` once every
  task tied to it is completed or cancelled (otherwise `open_tasks` names
  the rest; with no task, `unplanned`), or `how: "cancel"`. Everyone on it
  sees `goal.completed` in `events_sync`, and an agent asking for it
  afterwards gets `role: "done"` with the summary: there is nothing left
  to do.
- `agent_start` lists the goals (open first) with where their tasks stand,
  and `goal_get` shows one with its open tasks and their holders. A goal
  is a `:Goal` node in the graph; events are `goal.opened`, `goal.joined`,
  `goal.planned`, `goal.completed` and `goal.cancelled`.

## Resources

A task's `resources` are taken with its claim; its holder reserves more
with `resource_reserve` and gives them back with `resource_release`. A
resource is any key (`src/auth/session.rs`, `schema:users`), `exclusive`
by default or `{key, mode: "shared"}`. All or none, never waiting: a
refusal names the task and agent in the way, so the agent can pick other
work instead of blocking. Reservations end with their lease (completed,
released, expired), so a crashed agent never holds a file forever.

## Knowledge by version

A memory replaced by a newer one keeps its place in a line of versions
(`supersedes` facts), with who replaced it and why.

- `knowledge_get {id}` gives the memory's version `v`, the line's
  `current`, `current_v` and current text, and its open contradictions,
  each side with its text; `line: true` lists every version.
- `knowledge_supersede {id, text, expected_version, change, reason}`
  writes the next version only if `id` is still current and, when given,
  at the version the agent read. Otherwise it answers what is current
  (`{ok: false, error: "superseded" | "version", current, v, text}`):
  read it, then decide. Two agents replacing one version at once never
  make two current versions. `change` is `supersession` (things changed)
  or `correction` (it was wrong).
- `knowledge_contradict {id, with, reason}` records that two memories
  disagree; it stays open, and both are kept, until
  `knowledge_resolve {conflict, outcome}` settles it: `first` or
  `second` holds (the other is archived as wrong), `both`, or `neither`.
  `first` is the `id` given to `knowledge_contradict`, `second` its
  `with`; `knowledge_get` shows them.

An agent whose replacement was refused records a contradiction
(`worker` has the tool); settling it is for whoever has
`knowledge_resolve` (`collaboration`).

To store a shared fact once, give it a stable `name` and call
`remember` with `on_existing: "reuse"`: every agent gets the same memory
back (`reused: true`). Without a name, the same text twice makes two
memories, which `maintain` finds later. On a name that exists,
`on_existing: "update"` (the default) adds the new text to the memory's
text and `"replace"` puts the new text in its place.

## Catching up: events

Every task, knowledge and agent change is marked on the change log with
what happened (`task.claimed`, `task.expired`, `knowledge.superseded`,
`knowledge.contradicted`, `agent.connected`, …). A memory an agent
records over MCP with `remember` is marked `memory.recorded`, with its
name as `key`, so the others see what it wrote. Every event names the
agent the way it registered (`agent_register`) when its key or account
has exactly one agent.

`events_sync {name}` returns what happened after the reader's cursor,
oldest first: `{cursor, changes: [{seq, type, id, v, key, agent}], more}`.
Pass the `cursor` back once handled; the server keeps it by `name` for
the caller, so an agent that reconnects gets exactly what it missed.
Until it is handed back, the same events come again, and the answer
carries `ack` saying which cursor to pass. When nothing new is there,
`wait_seconds` (up to 60) makes the call wait for it and answer as soon
as something arrives (a task freed, a lease run out, a teammate's
memory), so an agent waiting for work does not spend its turns asking.
Reading the events also settles what time decided on its own: leases
that ran out end (`task.expired`) and quiet agents show as
`agent.absent`.
Filters: `types` (types or families such as `task`), `task`, `entity`,
`room` (records anchored in a room or palace). A reader the log left
behind gets `gap` and `snapshot`, the open tasks now.

Outside MCP: `GET /v1/{ns}/changes?events=task,knowledge` (pages or a
stream) and a webhook's `events` keep only changes of those types.

## The palace as shared space

A palace with a room per area (or per agent) and a shared room for what
every part follows: agents anchor their memories in their room
(`palace_anchor`), tasks belong to rooms, checkpoints name their room.
`palace_enter {room}` rebuilds a room's context for a session: its
memories (a superseded one after the rest, marked), the latest
checkpoint about it, its open tasks and open contradictions. With
`versions: true` and later `known` and `known_cursor`, it leaves out what
the agent already holds unchanged (2 542 → 201 tokens when nothing
changed); `context` takes the same.

## Spending fewer tokens

- A profile sends only the tools an agent uses (`worker` is about a
  quarter of the default listing); `lean` halves answers;
  `detail: "brief"` on `recall`, `palace_enter` and `changes` sends ids,
  names and scores.
- Turns cost more than answers. A CLI agent sends the whole conversation
  again on each model call, so one call that does two things is worth
  more than two compact answers: `agent_start` instead of four calls,
  `batch` for calls that do not need each other's answers. A batch stops
  at the first error (`stop_on_error: false` runs every call), so a
  release after a failed checkpoint does not run.
- Grafeno's part of a session is small: in the measurements, 156–267
  tokens of answers to take up a task, against 3 250 for handing an
  agent a small project's whole context, which grows with the project.

## On a cluster

The tools work through any member: the leader runs every call (a
follower sends it on), so claims, fencing tokens and cursors are decided
in one place and survive a change of leader; presence comes back with an
agent's next heartbeat. Members must read replication entry format 9
before collaboration events are written (upgrade every member first).
`grafeno mcp --db` refuses a member's database file unless
`--read-only`.

## Limits and what Grafeno does not do

- It coordinates; it does not schedule, assign or run agents, and has no
  AI model of its own. Which agent does what is the agents' (or a
  person's) decision.
- The records it keeps (`:Agent` and `:Task` nodes) are changed only with
  their tools: GQ, the REST API and batches refuse to change them. A
  user's own `:Task` nodes are not affected.
- Leases are judged by the server's (or leader's) clock: keep members'
  clocks in step. A lease ended early cannot be used (fencing), so the
  cost is work done again, never two owners.
- A claim whose answer was lost (the leader died just then) keeps the
  task until the lease ends.
- Deduplication is by `name`, not by text (above).
- Rights are by namespace: an agent with a key that may write the
  namespace may use every collaboration tool its profile offers;
  `task_cancel` and `task_depend` are for a task's creator or an
  administrator (a superuser account, or the server's token);
  `task_unblock` also for its last holder.

## Compatibility

- Nothing changes for clients that do not use it: the default MCP
  listing is the memory tools as before, the HTTP API is still version 1,
  and the file layout does not change. `GET /v1/about` lists
  `collaboration`, `tools.profiles`, `changes.events` and `cluster.tools`
  among its capabilities, so a client can check before offering them.
- A cluster needs every member on a release that reads replication entry
  format 9 before collaboration events are written.
- `[collaboration] enabled = false` turns the tools off.
