//! Request types shared by the HTTP and MCP servers, and how they map to the
//! engine.

use std::collections::HashMap;

use grafeno::MemoryState;
use grafeno::{
    Direction, EdgeFilter, Error, NewEdge, NewNode, Node, NodeId, Props, ReadTx, Result, Timestamp,
};
use grafeno_memory::{ContextOptions, Expansion, Ranking, RecallQuery};
use serde::{Deserialize, Serialize};

/// A point in time: microseconds since the Unix epoch, or an ISO 8601 string.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum TimeInput {
    Micros(i64),
    Iso(String),
}

impl TimeInput {
    pub fn resolve(&self) -> Result<Timestamp> {
        match self {
            Self::Micros(micros) => Ok(Timestamp::from_micros(*micros)),
            Self::Iso(text) => Timestamp::parse(text),
        }
    }
}

fn resolve_time(time: &Option<TimeInput>) -> Result<Option<Timestamp>> {
    time.as_ref().map(TimeInput::resolve).transpose()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeInput {
    /// Only used by upserts: the client's own id.
    #[serde(default)]
    pub id: Option<NodeId>,
    pub labels: Vec<String>,
    #[serde(default)]
    pub props: Props,
    #[serde(default)]
    pub sources: Vec<NodeId>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default, deserialize_with = "embedding::optional")]
    pub embedding: Option<Vec<f32>>,
    /// Indexes its properties should have, declared as `CREATE INDEX`
    /// would where none gives them yet: `{"title": ["exact", "fulltext"]}`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub indexes: std::collections::BTreeMap<String, Vec<grafeno::IndexKind>>,
}

impl NodeInput {
    pub fn into_new(self) -> NewNode {
        NewNode {
            labels: self.labels,
            props: self.props,
            sources: self.sources,
            text: self.text,
            embedding: self.embedding,
        }
    }
}

/// A node id, or (in a batch) a `$name` given to a node created earlier in it.
pub type NodeRef = String;

pub fn resolve_ref(reference: &str, refs: &HashMap<String, NodeId>) -> Result<NodeId> {
    if reference.starts_with('$') {
        return refs
            .get(reference)
            .copied()
            .ok_or_else(|| Error::Invalid(format!("unknown reference {reference:?}")));
    }
    parse_id(reference)
}

pub fn parse_id(text: &str) -> Result<NodeId> {
    text.parse::<uuid::Uuid>()
        .map(NodeId::from)
        .map_err(|_| Error::Invalid(format!("invalid id {text:?}")))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeInput {
    pub from: NodeRef,
    pub label: String,
    pub to: NodeRef,
    #[serde(default)]
    pub props: Props,
    #[serde(default)]
    pub sources: Vec<NodeId>,
    #[serde(default)]
    pub valid_from: Option<TimeInput>,
    #[serde(default)]
    pub valid_to: Option<TimeInput>,
}

impl EdgeInput {
    pub fn into_new(self, refs: &HashMap<String, NodeId>) -> Result<NewEdge> {
        Ok(NewEdge {
            from: resolve_ref(&self.from, refs)?,
            label: self.label,
            to: resolve_ref(&self.to, refs)?,
            props: self.props,
            sources: self.sources,
            valid_from: resolve_time(&self.valid_from)?,
            valid_to: resolve_time(&self.valid_to)?,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterInput {
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub valid_at: Option<TimeInput>,
    #[serde(default)]
    pub known_at: Option<TimeInput>,
}

impl FilterInput {
    pub fn resolve(&self) -> Result<EdgeFilter> {
        let mut filter = EdgeFilter::any();
        for label in &self.labels {
            filter = filter.label(label);
        }
        if let Some(at) = resolve_time(&self.valid_at)? {
            filter = filter.valid_at(at);
        }
        if let Some(at) = resolve_time(&self.known_at)? {
            filter = filter.known_at(at);
        }
        // Traversals see what the caller may (14.4): this runs in the
        // request, where the caller is known.
        Ok(filter.with_view(crate::auth::current().view()))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpandInput {
    #[serde(default = "default_depth")]
    pub depth: usize,
    #[serde(default)]
    pub direction: Direction,
    #[serde(default)]
    pub filter: FilterInput,
    #[serde(default = "default_decay")]
    pub decay: f32,
    #[serde(default = "default_seeds")]
    pub seeds: usize,
    /// How much well-connected nodes are damped (0: not at all).
    #[serde(default = "default_hubs")]
    pub hubs: f32,
    /// Neighbors followed from each node at most (0: all).
    #[serde(default = "default_fanout")]
    pub fanout: usize,
}

fn default_depth() -> usize {
    1
}

fn default_decay() -> f32 {
    0.5
}

fn default_seeds() -> usize {
    5
}

fn default_hubs() -> f32 {
    Expansion::default().hubs
}

fn default_fanout() -> usize {
    Expansion::default().fanout
}

/// `true` (the default) expands with default options, `false` disables it.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum ExpandSetting {
    Enabled(bool),
    Options(ExpandInput),
}

impl Default for ExpandSetting {
    fn default() -> Self {
        Self::Enabled(true)
    }
}

/// `deny_unknown_fields` is left out here and in [`ContextInput`]: serde
/// does not support it together with `flatten`.
#[derive(Clone, Debug, Deserialize)]
pub struct RecallInput {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default, deserialize_with = "embedding::optional")]
    pub embedding: Option<Vec<f32>>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default = "default_candidates")]
    pub candidates: usize,
    #[serde(default)]
    pub expand: ExpandSetting,
    /// Also return archived memories.
    #[serde(default)]
    pub include_archived: bool,
    /// Only the memories anchored in this palace (its name or id), and
    /// what is `around` them.
    #[serde(default)]
    pub palace: Option<String>,
    /// Only the memories anchored in this room: its id, its name with
    /// `palace`, or `palace/room`.
    #[serde(default)]
    pub room: Option<String>,
    /// Relations from the palace's memories that still count as in it (1
    /// by default).
    #[serde(default)]
    pub around: Option<usize>,
    /// What a replaced memory's score is multiplied by (`supersedes`):
    /// 0.2 by default, 1 to leave it as it is.
    #[serde(default)]
    pub superseded_weight: Option<f32>,
    /// `true` (default) weighs importance and recency, `false` ranks by
    /// relevance alone, or `{importance_weight, recency_weight, half_life_days}`.
    #[serde(default)]
    pub ranking: RankingSetting,
    /// Record an access to each returned node (for decay).
    #[serde(default)]
    pub touch: bool,
    /// A full-text index for `text`, with its query language (16.6).
    #[serde(default)]
    pub index: Option<String>,
    /// A vector index for `embedding` (16.7).
    #[serde(default)]
    pub vector_index: Option<String>,
    /// `text`, `vector` or `hybrid` (the default uses what is given).
    #[serde(default)]
    pub mode: Option<grafeno::SearchMode>,
    /// `rank` (default, with `k`) or `weighted` (with `text_weight`).
    #[serde(default)]
    pub fusion: Option<String>,
    #[serde(default)]
    pub k: Option<f32>,
    #[serde(default)]
    pub text_weight: Option<f32>,
    /// Follow engrams: `true` with the server's `[engrams]` settings, or
    /// `{seeds, min_strength, max_members}`. Off when absent or `false`.
    #[serde(default)]
    pub engrams: Option<EngramsSetting>,
}

/// How recall follows engrams (groups of memories used together): `true`,
/// `false`, or the settings to change.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum EngramsSetting {
    On(bool),
    With(EngramsInput),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngramsInput {
    #[serde(default)]
    pub seeds: Option<usize>,
    #[serde(default)]
    pub min_strength: Option<f32>,
    #[serde(default)]
    pub max_members: Option<usize>,
}

impl EngramsSetting {
    /// The completion recall runs, with `settings` for what is not given.
    pub fn resolve(
        &self,
        settings: &crate::engrams::Settings,
    ) -> Result<Option<grafeno_memory::EngramRecall>> {
        let base = grafeno_memory::EngramRecall {
            min_strength: settings.min_strength,
            dynamics: settings.learning.dynamics,
            ..grafeno_memory::EngramRecall::default()
        };
        Ok(match self {
            EngramsSetting::On(false) => None,
            EngramsSetting::On(true) => Some(base),
            EngramsSetting::With(input) => {
                if let Some(strength) = input.min_strength
                    && !(0.0..=1.0).contains(&strength)
                {
                    return Err(Error::Invalid(
                        "engrams.min_strength goes from 0 to 1".into(),
                    ));
                }
                Some(grafeno_memory::EngramRecall {
                    seeds: input.seeds.unwrap_or(base.seeds),
                    min_strength: input.min_strength.unwrap_or(base.min_strength),
                    max_members: input.max_members.unwrap_or(base.max_members),
                    ..base
                })
            }
        })
    }
}

/// The fusion a request names: `default` when it names none, unless it
/// gives a `k` (rank) or a `text_weight` (weighted).
pub fn fusion_of(
    name: Option<&str>,
    k: Option<f32>,
    text_weight: Option<f32>,
    default: grafeno::Fusion,
) -> Result<grafeno::Fusion> {
    let name = name.or(match (k, text_weight) {
        (Some(_), _) => Some("rank"),
        (None, Some(_)) => Some("weighted"),
        (None, None) => None,
    });
    match name {
        None => Ok(default),
        Some("rank") => Ok(grafeno::Fusion::Rank {
            k: k.unwrap_or(60.0),
        }),
        Some("weighted") => Ok(grafeno::Fusion::Weighted {
            text: text_weight.unwrap_or(0.5),
        }),
        Some(other) => Err(Error::Invalid(format!(
            "unknown fusion {other:?}: rank or weighted"
        ))),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankingInput {
    #[serde(default)]
    pub importance_weight: Option<f32>,
    #[serde(default)]
    pub recency_weight: Option<f32>,
    #[serde(default)]
    pub half_life_days: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum RankingSetting {
    Enabled(bool),
    Options(RankingInput),
}

impl Default for RankingSetting {
    fn default() -> Self {
        Self::Enabled(true)
    }
}

impl RankingSetting {
    pub fn resolve(&self) -> Option<Ranking> {
        let base = Ranking::default();
        match self {
            Self::Enabled(false) => None,
            Self::Enabled(true) => Some(base),
            Self::Options(options) => Some(Ranking {
                importance_weight: options.importance_weight.unwrap_or(base.importance_weight),
                recency_weight: options.recency_weight.unwrap_or(base.recency_weight),
                half_life_secs: options
                    .half_life_days
                    .map_or(base.half_life_secs, |days| days * 86_400.0),
            }),
        }
    }
}

fn default_limit() -> usize {
    10
}

fn default_candidates() -> usize {
    50
}

impl RecallInput {
    pub fn resolve(&self) -> Result<RecallQuery> {
        if self.text.is_none() && self.embedding.is_none() {
            return Err(Error::Invalid("recall needs `text` or `embedding`".into()));
        }
        let expand = match &self.expand {
            ExpandSetting::Enabled(false) => None,
            ExpandSetting::Enabled(true) => Some(Expansion::default()),
            ExpandSetting::Options(options)
                if !(options.hubs >= 0.0 && options.hubs.is_finite()) =>
            {
                return Err(Error::Invalid("`expand.hubs` must be 0 or more".into()));
            }
            ExpandSetting::Options(options) => Some(Expansion {
                depth: options.depth,
                direction: options.direction,
                filter: options.filter.resolve()?,
                decay: options.decay,
                seeds: options.seeds,
                hubs: options.hubs,
                fanout: options.fanout,
            }),
        };
        Ok(RecallQuery {
            text: self.text.clone(),
            embedding: self.embedding.clone(),
            limit: self.limit,
            labels: self.labels.clone(),
            candidates: self.candidates,
            expand,
            ranking: self.ranking.resolve(),
            include_archived: self.include_archived,
            superseded_weight: self
                .superseded_weight
                .unwrap_or(grafeno_memory::SUPERSEDED_WEIGHT),
            index: self.index.clone(),
            vector_index: self.vector_index.clone(),
            mode: self.mode,
            fusion: fusion_of(
                self.fusion.as_deref(),
                self.k,
                self.text_weight,
                grafeno::Fusion::default(),
            )?,
            within: None,
            engrams: None,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ContextInput {
    #[serde(flatten)]
    pub query: RecallInput,
    #[serde(default = "default_budget")]
    pub budget: usize,
    #[serde(default = "default_fact_share")]
    pub fact_share: f32,
    #[serde(default = "default_max_facts")]
    pub max_facts: usize,
    #[serde(default)]
    pub facts: FilterInput,
    /// Community summaries that match, put first (0 for none).
    #[serde(default)]
    pub communities: usize,
}

fn default_budget() -> usize {
    2_000
}

fn default_fact_share() -> f32 {
    0.25
}

fn default_max_facts() -> usize {
    50
}

impl ContextInput {
    pub fn resolve(&self) -> Result<(RecallQuery, ContextOptions)> {
        let query = self.query.resolve()?;
        let mut options = ContextOptions::with_budget(self.budget);
        options.fact_share = self.fact_share;
        options.max_facts = self.max_facts;
        options.facts = self.facts.resolve()?;
        options.communities = self.communities;
        Ok((query, options))
    }
}

/// A node with its indexed text.
#[derive(Clone, Debug, Serialize)]
pub struct NodeOutput {
    #[serde(flatten)]
    pub node: Node,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub memory: MemoryState,
}

impl NodeOutput {
    pub fn load(read: &ReadTx, ns: &str, node: Node) -> Result<Self> {
        let text = read.text(ns, node.id)?;
        let memory = read.memory(ns, &node)?;
        Ok(Self { node, text, memory })
    }
}

/// An error with the HTTP status it maps to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    BadRequest,
    NotFound,
    Internal,
    /// Too much work waiting: the client should retry.
    Busy,
    /// What should be created exists already.
    Conflict,
    /// The principal may not do this.
    Forbidden,
}

pub fn error_kind(error: &Error) -> ErrorKind {
    match error {
        Error::NodeNotFound(_)
        | Error::EdgeNotFound(_)
        | Error::HyperEdgeNotFound(_)
        | Error::NamespaceNotFound(_) => ErrorKind::NotFound,
        Error::Conflict(_) => ErrorKind::Conflict,
        Error::Forbidden(_) => ErrorKind::Forbidden,
        Error::Invalid(_) => ErrorKind::BadRequest,
        Error::Storage(_) | Error::Serialization(_) => ErrorKind::Internal,
        Error::Busy(_) => ErrorKind::Busy,
    }
}

/// Embeddings as clients send them: a list of numbers, or a string of
/// base64 holding the little-endian 32-bit floats, which a client writes
/// and the server reads several times faster than numbers in JSON.
pub mod embedding {
    use serde::de::{Deserializer, Error, SeqAccess, Visitor};

    struct Embedding;

    impl<'de> Visitor<'de> for Embedding {
        type Value = Vec<f32>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of numbers or a base64 string of 32-bit floats")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<f32>, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(value) = seq.next_element::<f32>()? {
                out.push(value);
            }
            Ok(out)
        }

        fn visit_str<E: Error>(self, text: &str) -> Result<Vec<f32>, E> {
            decode(text).map_err(E::custom)
        }
    }

    /// For `Option<Vec<f32>>` fields.
    pub fn optional<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<f32>>, D::Error> {
        struct Optional;
        impl<'de> Visitor<'de> for Optional {
            type Value = Option<Vec<f32>>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                Embedding.expecting(f)
            }
            fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                deserializer.deserialize_any(Embedding).map(Some)
            }
        }
        deserializer.deserialize_option(Optional)
    }

    /// For fields that tell "not given" from `null`: `Option<Option<Vec<f32>>>`.
    pub fn patch<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Option<Vec<f32>>>, D::Error> {
        optional(deserializer).map(Some)
    }

    /// For `Option<Vec<Vec<f32>>>` fields: each embedding in either form.
    pub fn optional_list<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<Vec<f32>>>, D::Error> {
        struct Item(Vec<f32>);
        impl<'de> serde::Deserialize<'de> for Item {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer.deserialize_any(Embedding).map(Item)
            }
        }
        let items: Option<Vec<Item>> = serde::Deserialize::deserialize(deserializer)?;
        Ok(items.map(|items| items.into_iter().map(|item| item.0).collect()))
    }

    /// The floats in a base64 string (standard alphabet, padding optional).
    pub fn decode(text: &str) -> Result<Vec<f32>, String> {
        fn sextet(byte: u8) -> Option<u32> {
            Some(match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            } as u32)
        }
        let text = text.trim_end_matches('=').as_bytes();
        let invalid = || "an embedding's base64 is not valid".to_owned();
        if text.len() % 4 == 1 {
            return Err(invalid());
        }
        let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
        for chunk in text.chunks(4) {
            let mut word = 0u32;
            for (at, byte) in chunk.iter().enumerate() {
                word |= sextet(*byte).ok_or_else(invalid)? << (18 - 6 * at);
            }
            let word = word.to_be_bytes();
            bytes.extend_from_slice(&word[1..chunk.len()]);
        }
        if bytes.len() % 4 != 0 {
            return Err("an embedding's base64 must hold whole 32-bit floats".to_owned());
        }
        let floats: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|four| f32::from_le_bytes([four[0], four[1], four[2], four[3]]))
            .collect();
        if floats.iter().any(|value| !value.is_finite()) {
            return Err("an embedding holds a value that is not a finite number".to_owned());
        }
        Ok(floats)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn decodes_little_endian_floats() {
            // 1.0, -2.5 and 0.25 as little-endian floats, in base64.
            assert_eq!(
                super::decode("AACAPwAAIMAAAIA+").unwrap(),
                vec![1.0, -2.5, 0.25]
            );
            assert_eq!(super::decode("AACAPw==").unwrap(), vec![1.0]);
            assert_eq!(super::decode("AACAPw").unwrap(), vec![1.0]);
            assert!(super::decode("AACA").is_err());
            assert!(super::decode("AAC*Pw==").is_err());
            // NaN.
            assert!(super::decode("AADAfw==").is_err());
        }
    }
}
