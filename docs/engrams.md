# Engrams: memories used together

[Versión en español](engramas.md)

An engram is a group of memories that are used together: an incident,
the runbook that fixed it and the person who knew which flag to flip. They
may share no words, no meaning and no fact, so search and graph expansion
do not lead from one to the others. An engram does: once it exists, a
recall that finds one member can bring the others back right after it.

Engrams grow stronger each time they are used and fade when they are not
(their strength halves every 90 days without a use, computed when read).
No model runs in the engine for any of this: counting, decay and index
reads. The design, its measurements and what is left are in
[roadmap/ENGRAMS.md](roadmap/ENGRAMS.md).

## Where engrams come from

- **Stated.** An agent says some memories belong together:
  `POST /v1/{ns}/engrams` `{members, reason}`, or the MCP tool
  `engram_create`. Stating the same members again strengthens the engram
  instead of repeating it.
- **Learned** (off by default). An agent says which memories it used
  together in one task: `POST /v1/{ns}/touch` `{ids, together: true}`, or
  the MCP tool `used_together`. With `[engrams] learn` on, each pair of
  them counts one use; a pair used 4 times (each within a half-life of the
  last) becomes an engram, or joins one when the newcomer was used that
  often with every member. Engrams that hold two or more of the memories
  are strengthened.

What recall merely returned does not count as a use: measured, it forms
the wrong groups, because results that only matched as well get counted
too ([benchmarks](benchmarks.md#engrams-phase-0-cratesgrafeno-memoryexamplesengram_qualityrs)).
Report the memories you actually used, two to eight at a time.

A memory that recall brought back only through an engram is not evidence
that the engram is right: if it came with the rest, a wrong engram would
strengthen itself each time it is followed. So, with learning on, recall
marks such members for a day; used together within that day, they do not
strengthen that engram or count as used with its members (the answer of
`used_together` lists them as `held_back`) until the agent marks them
useful (MCP `feedback` with `useful`). Their uses with other memories
count as usual.

## Experiences

A task that finished and was checked leaves an engram of the memories
used in it. Name the task when reporting use (`used_together` with
`task`, or `POST /v1/{ns}/touch` with `task`); when the task is done and
checked, save its checkpoint with `validated: true` (or call
`POST /v1/{ns}/experiences` `{task, members?, checkpoint?}`). The
memories used in it, the most used first and up to 12, form an engram
with origin `experience`, strength 0.7 (above a stated one) and the task
as its reason; the checkpoint stands beside it in the role `task`, not as
a member. Doing it again with the same memories strengthens the engram.
When the same memories already make another engram (stated, learned, or
another task's experience), that engram becomes this task's experience:
its origin turns `experience`, the task becomes its reason (a stated
reason is kept as `former_reason`), its strength rises to 0.7 if lower,
and `tasks` lists every task checked with it. A task never validated
forms nothing.

A memory a newer one replaced (a current `supersedes` fact) counts as the
newer one wherever engrams are learned or formed: using the old runbook
strengthens the engram of the new one, and no engram grows back around
what is no longer current.

## Recall that follows them

`engrams` on `recall` and `context` (HTTP and MCP) is off by default:

```json
{ "text": "the orion outage", "engrams": true }
```

The best direct matches (5) bring the other members of their engrams, of
strength 0.3 or more, right after them, up to 5 per match; then the
results are cut to the limit, so members take the places of the weakest
matches. The first result stays first, and results keep their order among
themselves. Each member says why it came back with an `engram` signal (in
MCP, "used together with …"). Archived and replaced memories, memories
outside the labels or palace asked for, and memories the caller cannot
read are left out. `{"min_strength": 0.3, "max_members": 2, "seeds": 3}`
changes the defaults for one request.

## How engrams change

- **With use.** Each use strengthens an engram; without use it fades.
  The engram also remembers when each member was last used with the
  group: a member unused with it for a half-life leaves it the next time
  the group is used (an engram keeps at least the two used last).
- **With what is known.** When a member is replaced by a newer memory (a
  current `supersedes` fact), the newer memory takes its place; when it is
  archived as obsolete, it leaves; when it is found wrong, it leaves and
  the engram's strength halves. MCP `feedback`, `relate` and `remember`
  links, and HTTP edge creation do this as they go; changes made another
  way show up as `stale` in `maintain` and `GET /v1/{ns}/engrams/weak`,
  and `engram_reconsolidate` (`POST /v1/{ns}/engrams/reconsolidate`)
  applies them.
- **Within bounds.** A memory holds at most `max_per_memory` engrams
  (12): learning one more deletes its weakest.

## In the palace

The palace stays the structure the agent chooses; engrams never change
it. They show it the way between rooms:

- `palace_associate {room}`: the rooms the room's memories were used
  with, strongest first, with the memories that bridge them, whether a
  door already joins them, and the members anchored nowhere.
- `palace_walk` with `engrams: true` follows engram members as well as
  relations, one step each (a step through an engram has the label
  `engram`).
- `palace_review` proposes a door (`leads_to`) between two rooms with
  none whose memories share engrams of total strength 1 or more; it
  proposes, it does not apply.
- `palace_enter` packs, after the room's memories and in the same
  budget, the decisions around the room, the experiences that hold its
  memories and the memories from elsewhere used with them (`decisions`,
  `experiences`, `associated`: 5 of each by default, 0 to leave one out).

Rooms, loci and palaces are never members of an engram.

## Reading and cleaning up

| What | HTTP | MCP |
| --- | --- | --- |
| A memory's engrams, strongest first | `GET /v1/{ns}/engrams?node=` | `engrams` with `id` |
| What goes with some memories | `POST /v1/{ns}/engrams/complete` `{nodes}` | `engrams` with `nodes` |
| Faded engrams, engrams with fewer than two live members, overlapping engrams | `GET /v1/{ns}/engrams/weak` | `maintain` (`engrams`) |
| Delete one | `DELETE /v1/{ns}/engrams/{id}` | `engram_dissolve` |

Engrams are hyperedges with the label `Engram` and members in the role
`member`, so GQ reads them too (`MATCH HYPEREDGE (e:Engram) …`), and
exports, replication and the change log carry them. Deleting a memory
detaches it from its engrams (an engram left with one member goes);
merging two memories moves the participation. Counts of pairs not used
for a half-life are pruned a few at a time as memories are used.

## Settings

```toml
[engrams]
learn = false          # true: learn from touches `together` and used_together
window = 8             # larger sets are not counted
form_after = 4         # uses together that form an engram
rate = 0.2             # strength an activation adds, toward 1
half_life_days = 90    # strength halves this often without a use
min_strength = 0.3     # weaker engrams are not followed by recall
max_per_memory = 12    # engrams a memory holds at most (0: no bound)
```

Each is set by command and read when the server starts:

```sh
grafeno config set engrams.learn true
grafeno config set engrams.form_after 3
```

`GET /v1/settings` shows them. `grafeno mcp` on a database file of its
own has no settings file: `--learn-engrams` (or `GRAFENO_LEARN_ENGRAMS`)
turns learning on; with `--url`, the server's `[engrams]` decides.
