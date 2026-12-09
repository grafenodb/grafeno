# The associative palace: engrams inside the mental palace

Status: phases 1 to 6 done (engine docs, both SDKs, Studio; the
grafeno-docs guide waits for the 0.10.0 tag).
Builds on [ENGRAMS.md](ENGRAMS.md) (phases 0 to 5 done)
and the mental palace ([mental-palace.md](../mental-palace.md)).

## Goal

The palace is the structure an agent chooses: rooms, loci, anchors.
Engrams are what use teaches: memories that served together, wherever
they are anchored. Today they meet in two places only (a recall scoped to
a room leaves out members outside it; rooms and loci are never members).
This design makes each serve the other, without merging them, and without
the palace changing by itself: everything about the palace's structure is
proposed, never applied.

| Capability | What it means here |
| --- | --- |
| Associative navigation | From a room, the rooms its memories were used with, through engrams, with the memories that bridge them; walks that follow engrams; doors proposed where engrams keep crossing. |
| Experience consolidation | A task that finished and was checked becomes an engram of the memories used in it (origin `experience`), linked to the task's checkpoint. |
| Reconsolidation | When current knowledge changes (a memory is replaced, found obsolete or wrong), the engrams holding it are updated: the newer memory takes its place, or it leaves, and a wrong member weakens the group. |
| Unified context | One MCP call (`palace_enter`) returns the room, the experiences and decisions around it, the memories used with it from other rooms, and the latest checkpoint, packed into one token budget. |
| Plasticity | Engrams change shape with use: members not used with the group for a half-life leave it, a memory holds a bounded number of engrams (the weakest go), on top of strengthening by use and fading without it. |

No model runs in the engine for any of this: counts, decay, index reads.

## What exists

| Piece | Where |
| --- | --- |
| Engrams: strength, decay, activation, learning, completion, recall bundling, brought-back marks | `grafeno-memory/src/engram.rs`, `recall.rs` |
| Palace: rooms, loci, anchors, doors (`leads_to`), `within`, walks, routes, review proposals | `grafeno-memory/src/palace.rs` |
| `enter`: room map, room memories packed into a budget, latest checkpoint about the room, open collaborative tasks, open contradictions | `palace.rs` (`enter`) |
| Checkpoints: task, summary, done, next, decisions, tests, room | `checkpoint.rs` |
| Replaced knowledge (`supersedes`), verdicts (`useful`, `verified`, `obsolete`, `wrong`) | `knowledge.rs`, MCP `feedback` |

## 1. Reconsolidation

A memory's knowledge changes in three ways; each updates the engrams that
hold it, in the same write as the change when the change goes through a
tool that knows (MCP `feedback`, `relate` with `supersedes`, HTTP edge
creation with `supersedes`), and by a sweep for the rest:

| Change | Engram update |
| --- | --- |
| Replaced: a current `supersedes` fact from a newer memory | The newer memory takes the old one's place (or the old one leaves, when the newer is already a member). Strength stays. |
| Obsolete: archived | It leaves the engram. |
| Wrong: verdict `wrong` | It leaves, and the engram's strength halves: the group misled. |

An engram left with fewer than two members goes. Each update stamps
`reconsolidated` (time) on the engram and counts `reconsolidations`.

- Library: `engram::reconsolidate(tx, ns, node, change, at)` for one
  memory; `engram::stale_engrams(read, ns, now, limit)` lists engrams with
  a replaced or archived member; `engram::reconsolidate_all(tx, ns, at,
  limit)` fixes them.
- Surfaces: `maintain` lists stale engrams; MCP `engram_reconsolidate`
  and `POST /v1/{ns}/engrams/reconsolidate` run the sweep.

## 2. Plasticity

- **Per-member use.** The engram keeps, in a prop `member_last`, when
  each member was last used with the group (set at creation and on each
  activation, for the members in the used set).
- **Structural pruning.** When an engram is activated, members not used
  with it for a half-life leave it (an engram keeps at least two).
- **Bounded engrams per memory.** A memory holds at most
  `max_per_memory` engrams (12): when learning would exceed it, the
  weakest engram of that memory is dissolved.
- **Depression.** A wrong member halves its engram's strength
  (reconsolidation, above); a member brought back by an engram and not
  confirmed does not strengthen it (done after phase 5).
- Setting: `[engrams] max_per_memory`.

## 3. Experience consolidation

- **Use within a task.** `used_together` and `touch` take an optional
  `task` (the checkpoint task, matched like checkpoints: case and spacing
  ignored). The memories used count per task (state kind `engram-task`).
- **Consolidation.** When the task is finished and checked
  (`checkpoint` with `validated: true`, or `POST /v1/{ns}/experiences`
  `{task, members?}`), the memories used in it (most used first, up to
  12, plus `members`) form an engram with origin `experience`, strength
  0.7, the task as its reason, and the checkpoint as a participant in the
  role `task`. Stating the same members again strengthens it. The task's
  counts are cleared. A failed task forms nothing.
- `engrams_of`, completion and recall treat it as any engram; the
  checkpoint is not a member.

## 4. Associative navigation

- `palace::associations(read, ns, room, options)`: the other rooms the
  room's memories share engrams with, strongest first, each with its
  bridges (memory here, memory there, engram, strength), and the members
  anchored nowhere.
- MCP `palace_associate {room}` (over HTTP, `POST
  /v1/{ns}/tools/palace_associate`, as every palace tool).
- `palace_walk` with `engrams: true` follows engram members as well as
  relations (one hop each).
- `palace_review` proposes `AssociatedRooms`: two rooms with no door
  between them whose memories share engrams of total strength 1 or more.
- A walk's step through an engram is a `Hop` with no `edge`, its
  `engram` set and the label `engram`.

## 5. Unified context

`palace_enter` gains sections, all packed into its one budget (the
checkpoint's text counts against it):

| Section | What |
| --- | --- |
| room | The room's memories, as today. |
| decisions | Memories labeled `Decision` among, or one engram or relation away from, the room's memories, newest first. |
| experiences | Experience engrams that hold a room memory: their task and the members outside the room. |
| associated | Members of the room memories' engrams anchored in other rooms or nowhere, strongest engram first. |

The answer lists, apart from the packed memories, which were packed as
`decisions` and `associated` (id and name) and the `experiences` (engram,
task, strength, members, checkpoint). Options: `decisions`, `experiences`,
`associated` (how many of each, 0 to leave a section out); MCP defaults 5,
5 and 5.

## Phases

| Phase | Work |
| --- | --- |
| 1 | Reconsolidation: library, hooks in `feedback` and `supersedes`, sweep, `maintain`, tool and route |
| 2 | Plasticity: `member_last`, structural pruning, `max_per_memory` |
| 3 | Experience consolidation: `task` on use, `validated` checkpoints, `/experiences` |
| 4 | Associative navigation: `associations`, `palace_associate`, walks, review |
| 5 | Unified context in `palace_enter` |
| 6 | Docs in both languages; then the SDKs, Studio and grafeno-docs |

## Risks

- **Replacing a member on `supersedes`** assumes the newer memory plays
  the same part in the group. Usually true (a newer runbook replaces the
  old); when not, the next uses decide: an unused member is pruned.
- **Wrong verdicts halve strength**: two wrong members in a group take it
  near the faded line. Intended.
- **Unified context cost**: more sections compete for one budget; the
  room's own memories go first, so entering never returns less of the room
  than the budget allows after the checkpoint.
