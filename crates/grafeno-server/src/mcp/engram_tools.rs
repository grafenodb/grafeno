//! The engram tools (`docs/roadmap/ENGRAMS.md`): groups of memories used
//! together. `used_together` says which memories helped in one task (with
//! `[engrams] learn` they count toward engrams), `engram_create` states a
//! group, `engrams` reads a memory's groups or completes a partial one, and
//! `engram_dissolve` deletes groups that faded.

use grafeno::{NodeId, Timestamp};
use grafeno_memory::engram::{self, CompleteOptions, NewEngram};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{McpServer, ToolOutput, ToolResult, describe, parse_args, round2};
use crate::api::parse_id;

fn ids(texts: &[String]) -> Result<Vec<NodeId>, String> {
    texts
        .iter()
        .map(|text| parse_id(text).map_err(describe))
        .collect()
}

impl McpServer {
    /// An engram as the tools show it: members with their names.
    fn engram_json(&self, ns: &str, read: &grafeno::ReadTx, found: &engram::Engram) -> Value {
        let members: Vec<Value> = found
            .members
            .iter()
            .map(|id| {
                let name = read
                    .node(ns, *id)
                    .ok()
                    .flatten()
                    .map(|node| node.display_name())
                    .unwrap_or_default();
                json!({ "id": id, "name": name })
            })
            .collect();
        let mut out = json!({
            "id": found.id,
            "members": members,
            "strength": round2(found.effective),
            "activations": found.activations,
            "last_activation": found.last_activation.date(),
            "origin": found.origin,
        });
        if let Some(reason) = &found.reason {
            out["reason"] = json!(reason);
        }
        out
    }

    pub(super) fn used_together(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            ids: Vec<String>,
            #[serde(default)]
            task: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let used = ids(&args.ids)?;
        let task = args.task.clone();
        if used.len() < 2 {
            return Err("name at least two memories used together".into());
        }
        let learn = self.engrams.learn.then_some(self.engrams.learning);
        let learned = self
            .write(|tx| {
                let now = Timestamp::now();
                tx.touch(&ns, &used, now)?;
                if let Some(task) = &task {
                    engram::use_in_task(tx, &ns, task, &used, now)?;
                }
                match &learn {
                    Some(options) => {
                        crate::http::learn_from(tx, &ns, &used, now, options).map(Some)
                    }
                    None => Ok(None),
                }
            })
            .map_err(describe)?;
        Ok(ToolOutput::Json(match learned {
            Some(learned) => json!({
                "touched": used.len(),
                "learning": true,
                "activated": learned.activated,
                "formed": learned.formed,
                "joined": learned.joined,
                "counted": !learned.skipped,
                "held_back": learned.held_back,
            }),
            None => json!({ "touched": used.len(), "learning": false }),
        }))
    }

    pub(super) fn engram_create(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            members: Vec<String>,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let members = ids(&args.members)?;
        let dynamics = self.engrams.learning.dynamics;
        let written = self
            .write(|tx| {
                let mut new = NewEngram::stated(members.clone());
                if let Some(reason) = &args.reason {
                    new = new.reason(reason.clone());
                }
                engram::create_engram(tx, &ns, new, Timestamp::now(), &dynamics)
            })
            .map_err(describe)?;
        let read = self.db.begin_read().map_err(describe)?;
        Ok(ToolOutput::Json(json!({
            "created": written.created,
            "engram": self.engram_json(&ns, &read, &written.engram),
        })))
    }

    pub(super) fn engrams(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            #[serde(default)]
            id: Option<String>,
            #[serde(default)]
            nodes: Vec<String>,
            #[serde(default)]
            min_strength: Option<f32>,
            #[serde(default)]
            limit: Option<usize>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let read = self.db.begin_read().map_err(describe)?;
        let now = Timestamp::now();
        let dynamics = self.engrams.learning.dynamics;
        let limit = args.limit.unwrap_or(10).min(200);
        match (&args.id, args.nodes.is_empty()) {
            (Some(id), true) => {
                let id = parse_id(id).map_err(describe)?;
                // The id of an engram itself: that engram.
                let as_engram = grafeno::HyperEdgeId::from_u128(id.as_u128());
                if let Some(found) =
                    engram::engram(&read, &ns, as_engram, now, &dynamics).map_err(describe)?
                {
                    let one = self.engram_json(&ns, &read, &found);
                    return Ok(ToolOutput::Json(json!({ "engrams": [one] })));
                }
                let found: Vec<Value> = engram::engrams_of(&read, &ns, id, now, &dynamics)
                    .map_err(describe)?
                    .iter()
                    .filter(|e| e.effective >= args.min_strength.unwrap_or(0.0))
                    .take(limit)
                    .map(|e| self.engram_json(&ns, &read, e))
                    .collect();
                Ok(ToolOutput::Json(json!({ "engrams": found })))
            }
            (None, false) => {
                let cue = ids(&args.nodes)?;
                let options = CompleteOptions {
                    now,
                    dynamics,
                    min_strength: args.min_strength.unwrap_or(0.0),
                    limit,
                };
                let completed: Vec<Value> = engram::complete(&read, &ns, &cue, &options)
                    .map_err(describe)?
                    .iter()
                    .map(|c| {
                        let name = read
                            .node(&ns, c.node)
                            .ok()
                            .flatten()
                            .map(|node| node.display_name())
                            .unwrap_or_default();
                        json!({
                            "id": c.node,
                            "name": name,
                            "score": round2(c.score),
                            "engrams": c.engrams,
                        })
                    })
                    .collect();
                Ok(ToolOutput::Json(json!({ "completed": completed })))
            }
            _ => Err("give `id` (a memory's engrams) or `nodes` (complete them), not both".into()),
        }
    }

    pub(super) fn engram_dissolve(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            ids: Vec<String>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let found: Vec<grafeno::HyperEdgeId> = args
            .ids
            .iter()
            .map(|text| {
                parse_id(text)
                    .map(|id| grafeno::HyperEdgeId::from_u128(id.as_u128()))
                    .map_err(describe)
            })
            .collect::<Result<_, _>>()?;
        let dissolved = self
            .write(|tx| engram::dissolve(tx, &ns, &found))
            .map_err(describe)?;
        Ok(ToolOutput::Json(json!({ "dissolved": dissolved })))
    }

    pub(super) fn engram_reconsolidate(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            #[serde(default)]
            limit: Option<usize>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let limit = args.limit.unwrap_or(1_000).min(10_000);
        let read = self.db.begin_read().map_err(describe)?;
        let stale = engram::stale_engrams(&read, &ns, Timestamp::now(), limit).map_err(describe)?;
        drop(read);
        let changed = self
            .write(|tx| engram::reconsolidate_stale(tx, &ns, &stale, Timestamp::now()))
            .map_err(describe)?;
        Ok(ToolOutput::Json(json!({ "reconsolidated": changed })))
    }

    pub(super) fn palace_associate(&self, arguments: Value) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            room: String,
            #[serde(default)]
            palace: Option<String>,
            #[serde(default)]
            limit: Option<usize>,
            #[serde(default)]
            namespace: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        let ns = self.ns(&args.namespace).to_owned();
        let read = self.db.begin_read().map_err(describe)?;
        let room = self.room_ref(&read, &ns, args.palace.as_deref(), &args.room, None)?;
        let engrams = grafeno_memory::EngramRecall {
            min_strength: self.engrams.min_strength,
            dynamics: self.engrams.learning.dynamics,
            ..grafeno_memory::EngramRecall::default()
        };
        let found = grafeno_memory::associations(
            &read,
            &ns,
            room,
            &engrams,
            args.limit.unwrap_or(10).clamp(1, 100),
            5,
        )
        .map_err(describe)?;
        let mut out = serde_json::to_value(&found).unwrap_or_default();
        if found.rooms.is_empty() && found.unplaced.is_empty() {
            out["hint"] = json!(
                "No engram leads out of this room yet: they come from used_together (with learning on), engram_create and validated checkpoints."
            );
        }
        Ok(ToolOutput::Json(out))
    }

    /// The engram section of `maintain`: weak and overlapping engrams.
    pub(super) fn engram_health(
        &self,
        read: &grafeno::ReadTx,
        ns: &str,
        limit: usize,
    ) -> Result<Value, String> {
        let now = Timestamp::now();
        let dynamics = self.engrams.learning.dynamics;
        let weak: Vec<Value> = engram::weak_engrams(
            read,
            ns,
            &engram::WeakOptions {
                now,
                dynamics,
                limit,
                ..engram::WeakOptions::default()
            },
        )
        .map_err(describe)?
        .iter()
        .map(|w| {
            let mut value = self.engram_json(ns, read, &w.engram);
            value["weakness"] = json!(w.weakness);
            value
        })
        .collect();
        let overlapping: Vec<Value> =
            engram::overlapping_engrams(read, ns, now, &dynamics, 0.8, limit)
                .map_err(describe)?
                .iter()
                .map(|o| {
                    json!({
                        "a": self.engram_json(ns, read, &o.a),
                        "b": self.engram_json(ns, read, &o.b),
                        "overlap": round2(o.overlap),
                    })
                })
                .collect();
        let stale = engram::stale_engrams(read, ns, now, limit).map_err(describe)?;
        Ok(json!({ "weak": weak, "overlapping": overlapping, "stale": stale }))
    }
}
