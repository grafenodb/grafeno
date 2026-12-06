//! Embeddings from a provider outside the engine (`[embeddings]`): the
//! server asks an embeddings endpoint for the vectors of new and changed
//! node texts, in the background, and for the vector of a question that
//! `recall`, `context` or `search` get without one. The engine itself runs
//! no model.
//!
//! The endpoint takes `POST {"model": …, "input": [texts…]}` and answers
//! `{"data": [{"index": 0, "embedding": [numbers…]}, …]}`, the shape most
//! embedding servers, local or hosted, speak. A key, when the endpoint
//! wants one, is read from an environment variable (`key_env`), never from
//! the settings file, and sent as `Authorization: Bearer …`.
//!
//! ```toml
//! [embeddings]
//! url = "http://127.0.0.1:1234/v1/embeddings"
//! model = "an-embedding-model"
//! namespaces = ["docs"]          # or ["*"] for every namespace
//!
//! # Another model for other namespaces: each namespace is embedded by
//! # the provider that names it, and `*` only takes the rest.
//! [embeddings.providers.law]
//! url = "http://127.0.0.1:1235/v1/embeddings"
//! model = "a-legal-model"
//! namespaces = ["laws", "rulings"]
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grafeno::{ChangeOp, NodeId, Part, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::events::RunnerStatus;
use crate::http::AppState;

/// `[embeddings]`. Off unless `url` is given.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingsConfig {
    /// The embeddings endpoint (`http://127.0.0.1:1234/v1/embeddings`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The model the endpoint should use, sent as `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The environment variable that holds the endpoint's key, if it wants
    /// one (`GRAFENO_EMBEDDINGS_KEY` by default; unset: no key is sent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// The namespaces whose texts and questions are embedded; `*` is every
    /// one. None: the provider is not used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<String>,
    /// Embed the node texts of those namespaces in the background (true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texts: Option<bool>,
    /// Embed the question of a `recall`, `context` or `search` that comes
    /// without an embedding (true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queries: Option<bool>,
    /// Put before each question (some models want `search_query: `).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_prefix: Option<String>,
    /// Put before each text (some models want `search_document: `).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_prefix: Option<String>,
    /// Sent as `dimensions`, for a model that can give shorter vectors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<usize>,
    /// Texts per request (32).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<usize>,
    /// Characters of a text sent; the rest is left out (8 000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
    /// How long a request may take, in seconds (30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// More providers, by name, each with its own endpoint, model and
    /// namespaces (`[embeddings.providers.<name>]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, EmbeddingsConfig>,
}

impl EmbeddingsConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Every provider these settings describe (`[embeddings]` itself,
    /// named `default`, and each of `providers`), or `None` while none has
    /// a `url` and a namespace. A namespace named by two providers, or `*`
    /// given by two, is an error.
    pub fn build(&self) -> Result<Option<Arc<Embeddings>>, String> {
        let mut providers = Vec::new();
        if let Some(provider) = self.named("default")? {
            providers.push(provider);
        }
        for (name, config) in &self.providers {
            if name == "default" || name.trim().is_empty() {
                return Err(format!(
                    "[embeddings.providers] {name:?} is not a provider's name: `default` is [embeddings] itself"
                ));
            }
            if !config.providers.is_empty() {
                return Err(format!(
                    "[embeddings.providers.{name}] cannot hold providers of its own"
                ));
            }
            if let Some(provider) = config.named(name)? {
                providers.push(provider);
            }
        }
        let mut owner: BTreeMap<&str, &str> = BTreeMap::new();
        for provider in &providers {
            for ns in &provider.namespaces {
                if let Some(other) = owner.insert(ns, &provider.name) {
                    let what = if ns == "*" {
                        "every other namespace (`*`)".to_owned()
                    } else {
                        format!("namespace {ns:?}")
                    };
                    return Err(format!(
                        "[embeddings] {what} is given to two providers, {other} and {}",
                        provider.name
                    ));
                }
            }
        }
        Ok((!providers.is_empty()).then(|| Arc::new(Embeddings { providers })))
    }

    /// The provider `[embeddings]` itself describes (named `default`), or
    /// `None` while there is no `url` or no namespace; `providers` aside.
    pub fn provider(&self) -> Result<Option<Arc<Provider>>, String> {
        self.named("default")
    }

    fn named(&self, name: &str) -> Result<Option<Arc<Provider>>, String> {
        let section = if name == "default" {
            "[embeddings]".to_owned()
        } else {
            format!("[embeddings.providers.{name}]")
        };
        let Some(url) = self.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
            return Ok(None);
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(format!(
                "{section} url must start with http:// or https://, not {url:?}"
            ));
        }
        if self.namespaces.is_empty() {
            return Ok(None);
        }
        let key_env = self
            .key_env
            .clone()
            .unwrap_or_else(|| "GRAFENO_EMBEDDINGS_KEY".into());
        let timeout = Duration::from_secs(self.timeout_secs.unwrap_or(30).max(1));
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Some(Arc::new(Provider {
            name: name.to_owned(),
            url: url.to_owned(),
            model: self.model.clone(),
            key: std::env::var(&key_env).ok().filter(|k| !k.is_empty()),
            namespaces: self.namespaces.clone(),
            texts: self.texts.unwrap_or(true),
            queries: self.queries.unwrap_or(true),
            query_prefix: self.query_prefix.clone().unwrap_or_default(),
            text_prefix: self.text_prefix.clone().unwrap_or_default(),
            dimensions: self.dimensions,
            batch: self.batch.unwrap_or(32).clamp(1, 2048),
            max_chars: self.max_chars.unwrap_or(8_000).max(1),
            agent,
            queries_status: Mutex::default(),
        })))
    }
}

/// The embeddings providers of a server, and which one embeds each
/// namespace.
#[derive(Debug)]
pub struct Embeddings {
    providers: Vec<Arc<Provider>>,
}

impl Embeddings {
    /// One provider alone.
    pub fn one(provider: Arc<Provider>) -> Arc<Self> {
        Arc::new(Self {
            providers: vec![provider],
        })
    }

    /// The provider that embeds `ns`: the one that names it, or else the
    /// one given `*`.
    pub fn for_namespace(&self, ns: &str) -> Option<&Arc<Provider>> {
        self.providers
            .iter()
            .find(|p| p.namespaces.iter().any(|n| n == ns))
            .or_else(|| {
                self.providers
                    .iter()
                    .find(|p| p.namespaces.iter().any(|n| n == "*"))
            })
    }

    pub fn providers(&self) -> &[Arc<Provider>] {
        &self.providers
    }

    /// The provider named `name` (`default` for `[embeddings]`).
    pub fn named(&self, name: &str) -> Option<&Arc<Provider>> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// What `GET /v1/settings` shows: each provider's view, no key.
    pub fn view(&self) -> Value {
        Value::Array(self.providers.iter().map(|p| p.view()).collect())
    }
}

/// An embeddings endpoint, as `[embeddings]` (or one of its `providers`)
/// describes it.
pub struct Provider {
    /// `default` for `[embeddings]`, else its name under `providers`.
    name: String,
    url: String,
    model: Option<String>,
    /// Read from the environment when the server starts; never shown.
    key: Option<String>,
    namespaces: Vec<String>,
    texts: bool,
    queries: bool,
    query_prefix: String,
    text_prefix: String,
    dimensions: Option<usize>,
    batch: usize,
    max_chars: usize,
    agent: ureq::Agent,
    /// Questions embedded, and the last failure.
    queries_status: Mutex<QueryStatus>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct QueryStatus {
    pub embedded: u64,
    pub failed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("model", &self.model)
            .field("namespaces", &self.namespaces)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Answer {
    data: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    #[serde(default)]
    index: Option<usize>,
    embedding: Vec<f32>,
}

/// At most `max` characters of `text`, cut at a character.
fn cut(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

impl Provider {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the provider's namespaces include `ns` (by name or `*`).
    /// Which provider embeds a namespace is [`Embeddings::for_namespace`]'s.
    pub fn covers(&self, ns: &str) -> bool {
        self.namespaces.iter().any(|n| n == "*" || n == ns)
    }

    /// What `GET /v1/settings` and the status show: no key.
    pub fn view(&self) -> Value {
        json!({
            "name": self.name,
            "url": self.url,
            "model": self.model,
            "namespaces": self.namespaces,
            "texts": self.texts,
            "queries": self.queries,
            "key": self.key.is_some(),
            "dimensions": self.dimensions,
            "batch": self.batch,
            "max_chars": self.max_chars,
        })
    }

    pub fn query_status(&self) -> QueryStatus {
        self.queries_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The vectors of `texts`, in their order, from one request.
    pub fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut body = json!({ "input": texts });
        if let Some(model) = &self.model {
            body["model"] = json!(model);
        }
        if let Some(dimensions) = self.dimensions {
            body["dimensions"] = json!(dimensions);
        }
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("User-Agent", "grafeno-embeddings");
        if let Some(key) = &self.key {
            request = request.header("Authorization", &format!("Bearer {key}"));
        }
        let mut response = request
            .send(serde_json::to_vec(&body).unwrap_or_default().as_slice())
            .map_err(|error| format!("the embeddings endpoint: {error}"))?;
        if !response.status().is_success() {
            let status = response.status();
            let detail = response
                .body_mut()
                .with_config()
                .limit(512)
                .read_to_string()
                .unwrap_or_default();
            return Err(format!(
                "the embeddings endpoint answered {status}: {}",
                detail.trim()
            ));
        }
        let answer: Answer = response
            .body_mut()
            .with_config()
            .limit(256 * 1024 * 1024)
            .read_json()
            .map_err(|error| format!("the embeddings endpoint's answer: {error}"))?;
        if answer.data.len() != texts.len() {
            return Err(format!(
                "the embeddings endpoint gave {} vectors for {} texts",
                answer.data.len(),
                texts.len()
            ));
        }
        let mut out: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
        for (position, item) in answer.data.into_iter().enumerate() {
            let at = item.index.unwrap_or(position);
            match out.get_mut(at) {
                Some(slot @ None) if !item.embedding.is_empty() => *slot = Some(item.embedding),
                _ => return Err("the embeddings endpoint's answer has a wrong index".into()),
            }
        }
        Ok(out.into_iter().map(Option::unwrap_or_default).collect())
    }

    /// The vector of a question in `ns`, or `None` (the search goes on
    /// with the words alone) when the namespace is not covered, the
    /// endpoint fails, or its vector does not fit the namespace's.
    pub fn query(&self, read: &grafeno::ReadTx, ns: &str, text: &str) -> Option<Vec<f32>> {
        if !self.queries || !self.covers(ns) || text.trim().is_empty() {
            return None;
        }
        let question = format!("{}{}", self.query_prefix, cut(text, self.max_chars));
        let outcome = self
            .embed(&[question])
            .and_then(|mut vectors| vectors.pop().ok_or_else(|| "no vector".to_owned()))
            .and_then(|vector| {
                let dimension = read.stats(ns).ok().and_then(|s| s.vector_dimension);
                match dimension {
                    Some(dimension) if dimension != vector.len() => Err(format!(
                        "the question's vector has {} numbers, {ns}'s vectors {dimension}",
                        vector.len()
                    )),
                    _ => Ok(vector),
                }
            });
        let mut status = self
            .queries_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match outcome {
            Ok(vector) => {
                status.embedded += 1;
                Some(vector)
            }
            Err(error) => {
                status.failed += 1;
                status.last_error = Some(error);
                None
            }
        }
    }

    /// `text`, as it is sent for a node.
    fn document(&self, text: &str) -> String {
        format!("{}{}", self.text_prefix, cut(text, self.max_chars))
    }
}

/// Gives a question without an embedding the vector of its text from the
/// provider that embeds the namespace, if one does: `None` leaves the
/// request as it came. Runs off the async threads.
pub async fn question_vector(state: &AppState, ns: &str, text: Option<&str>) -> Option<Vec<f32>> {
    let provider = state.embeddings.as_ref()?.for_namespace(ns)?.clone();
    let text = text?.to_owned();
    let (db, ns) = (state.db.clone(), ns.to_owned());
    tokio::task::spawn_blocking(move || {
        let read = db.begin_read().ok()?;
        provider.query(&read, &ns, &text)
    })
    .await
    .ok()
    .flatten()
}

// ------------------------------------------------------------- texts

/// State kind of the cursor of the text embedder.
const CURSOR: &str = "runner";
const TASK: &str = "embed";

fn cursor(db: &grafeno::Grafeno, ns: &str) -> grafeno::Result<Option<u64>> {
    Ok(db
        .begin_read()?
        .state(ns, CURSOR, TASK)?
        .and_then(|bytes| bytes.try_into().ok().map(u64::from_le_bytes)))
}

/// The nodes of `ns` whose texts need a vector, and where the change log
/// stood: those that changed since the cursor, or, the first time (or
/// after changes were missed), every node with a text and no vector.
fn pending(db: &grafeno::Grafeno, ns: &str) -> grafeno::Result<(Vec<NodeId>, u64)> {
    let read = db.begin_read()?;
    let since = cursor(db, ns)?;
    let head = read.changes(ns, u64::MAX - 1, 1)?.last;
    let scan = match since {
        None => true,
        Some(since) => {
            let page = read.changes(ns, since, 1)?;
            page.gap && since < page.oldest
        }
    };
    if scan {
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = read.nodes_page(ns, None, after, 1024)?;
            let done = page.len() < 1024;
            after = page.last().map(|node| node.id);
            for node in page {
                if read.embedding(ns, node.id)?.is_none() && read.text(ns, node.id)?.is_some() {
                    out.push(node.id);
                }
            }
            if done {
                break;
            }
        }
        return Ok((out, head));
    }
    let mut seen = since.unwrap_or(0);
    let mut wanted: BTreeSet<u128> = BTreeSet::new();
    loop {
        let page = read.changes(ns, seen, 5_000)?;
        for change in &page.changes {
            let Some(node) = change.node else { continue };
            let id = node.as_u128();
            if change.op == ChangeOp::Deleted || change.parts.contains(&Part::Embedding) {
                // Gone, or its writer gave it a vector of its own.
                wanted.remove(&id);
            } else if change.parts.contains(&Part::Text) {
                wanted.insert(id);
            }
        }
        let next = page.next(seen);
        if next == seen {
            break;
        }
        seen = next;
    }
    Ok((wanted.into_iter().map(NodeId::from_u128).collect(), seen))
}

/// One pass over `ns`: embeds the texts that need it, a batch at a time,
/// and moves the cursor. Returns how many vectors it wrote.
pub fn embed_pass(state: &AppState, provider: &Provider, ns: &str) -> Result<usize, String> {
    let db = &state.db;
    let (ids, head) = pending(db, ns).map_err(|e| e.to_string())?;
    let mut written = 0;
    for batch in ids.chunks(provider.batch) {
        let read = db.begin_read().map_err(|e| e.to_string())?;
        let mut texts = Vec::with_capacity(batch.len());
        let mut nodes = Vec::with_capacity(batch.len());
        for id in batch {
            if let Some(text) = read.text(ns, *id).map_err(|e| e.to_string())?
                && !text.trim().is_empty()
            {
                texts.push(provider.document(&text));
                nodes.push(*id);
            }
        }
        drop(read);
        let vectors = provider.embed(&texts)?;
        let pairs: Arc<Vec<(NodeId, Vec<f32>)>> =
            Arc::new(nodes.into_iter().zip(vectors).collect());
        let ns_owned = ns.to_owned();
        written += state
            .writer
            .write(move |tx| {
                let mut written = 0;
                for (id, vector) in pairs.iter() {
                    // Deleted meanwhile: nothing to give a vector.
                    if tx.node(&ns_owned, *id)?.is_some() {
                        tx.set_embedding(&ns_owned, *id, vector)?;
                        written += 1;
                    }
                }
                Ok(written)
            })
            .map_err(|e| e.to_string())?;
    }
    let ns_owned = ns.to_owned();
    state
        .writer
        .write(move |tx| tx.put_state(&ns_owned, CURSOR, TASK, &head.to_le_bytes()))
        .map_err(|e| e.to_string())?;
    Ok(written)
}

/// The namespaces the provider embeds now: those it names, and with `*`
/// those no other provider names.
fn covered(state: &AppState, provider: &Arc<Provider>) -> Vec<String> {
    let (Some(embeddings), Ok(read)) = (state.embeddings.as_ref(), state.db.begin_read()) else {
        return Vec::new();
    };
    read.namespaces()
        .map(|all| {
            all.into_iter()
                .map(|info| info.name)
                .filter(|ns| {
                    embeddings
                        .for_namespace(ns)
                        .is_some_and(|owner| Arc::ptr_eq(owner, provider))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Starts a text embedder per provider, on the leader, when `[embeddings]`
/// asks for it: after each commit (and every 30 seconds) it embeds what
/// changed; after a failure it waits longer each time, up to ten minutes.
pub fn start(state: &AppState) {
    let Some(embeddings) = state.embeddings.clone() else {
        return;
    };
    for provider in embeddings.providers() {
        if provider.texts {
            start_one(state, provider.clone());
        }
    }
}

fn start_one(state: &AppState, provider: Arc<Provider>) {
    let index = {
        let mut runners = state.runners.lock().unwrap_or_else(|e| e.into_inner());
        runners.push(RunnerStatus {
            namespace: provider.namespaces.join(","),
            task: if provider.name == "default" {
                TASK.into()
            } else {
                format!("{TASK}:{}", provider.name)
            },
            ..RunnerStatus::default()
        });
        runners.len() - 1
    };
    let state = state.clone();
    let mut commits = state.events.subscribe();
    tokio::spawn(async move {
        let mut backoff = Duration::ZERO;
        loop {
            if state.leading() {
                let (state2, provider2) = (state.clone(), provider.clone());
                let outcome = tokio::task::spawn_blocking(move || {
                    let mut written = serde_json::Map::new();
                    let mut error = None;
                    for ns in covered(&state2, &provider2) {
                        match embed_pass(&state2, &provider2, &ns) {
                            Ok(0) => {}
                            Ok(n) => {
                                written.insert(ns, json!(n));
                            }
                            Err(e) => error = Some(format!("{ns}: {e}")),
                        }
                    }
                    (written, error)
                })
                .await;
                if let Ok((written, error)) = outcome {
                    let mut runners = state.runners.lock().unwrap_or_else(|e| e.into_inner());
                    let status = &mut runners[index];
                    if !written.is_empty() {
                        status.runs += 1;
                        status.last_run = Some(Timestamp::now());
                        status.last_report = Some(json!({ "embedded": written }));
                    }
                    match error {
                        Some(error) => {
                            status.last_error = Some(error);
                            backoff = (backoff * 2)
                                .clamp(Duration::from_secs(5), Duration::from_secs(600));
                        }
                        None => {
                            status.last_error = None;
                            backoff = Duration::ZERO;
                        }
                    }
                }
            }
            if !backoff.is_zero() {
                tokio::time::sleep(backoff).await;
            }
            tokio::select! {
                changed = commits.changed() => if changed.is_err() { return },
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
            // Let a burst of writes (an ingest) settle first.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_cut_at_a_character() {
        assert_eq!(cut("artículo", 4), "artí");
        assert_eq!(cut("abc", 10), "abc");
    }

    #[test]
    fn no_url_or_no_namespace_is_no_provider() {
        assert!(EmbeddingsConfig::default().provider().unwrap().is_none());
        let config = EmbeddingsConfig {
            url: Some("http://127.0.0.1:1/v1/embeddings".into()),
            ..EmbeddingsConfig::default()
        };
        assert!(config.provider().unwrap().is_none());
        let config = EmbeddingsConfig {
            url: Some("ftp://x".into()),
            namespaces: vec!["a".into()],
            ..EmbeddingsConfig::default()
        };
        assert!(config.provider().is_err());
        let config = EmbeddingsConfig {
            url: Some("http://127.0.0.1:1/v1/embeddings".into()),
            namespaces: vec!["a".into()],
            ..EmbeddingsConfig::default()
        };
        let provider = config.provider().unwrap().unwrap();
        assert!(provider.covers("a") && !provider.covers("b"));
        let every = EmbeddingsConfig {
            namespaces: vec!["*".into()],
            ..config
        };
        assert!(every.provider().unwrap().unwrap().covers("b"));
    }
}
