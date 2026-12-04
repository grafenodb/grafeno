//! Live traversal over HTTP: `GET /v1/{ns}/live` streams the nodes and
//! edges reads walk in a namespace, as they walk them (server-sent events).
//! Nothing is stored; a client that falls behind is told how many events
//! it lost.
//!
//! Each request carries what its walks are reported as: where they come
//! from (`query`, `tool:recall`, `http:k-hop`…) and who asked. A request
//! with `X-Grafeno-Quiet: 1` is not reported: a viewer's own reads (the
//! graph it draws) would hide what it came to watch. `X-Grafeno-Agent`
//! names the agent a client works as (an MCP server started `--as`), to
//! tell agents apart in a view; a tool's `agent_id` does the same.

use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::http::{ApiError, ApiResult, AppState, Params};

/// The header that keeps a request's walks from being reported.
pub const QUIET: &str = "x-grafeno-quiet";

/// The header that names the agent a client works as.
pub const AGENT: &str = "x-grafeno-agent";

/// Batches a slow client may have waiting before the rest are lost.
const CAPACITY: usize = 256;

/// What a request's walks are reported as.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub source: String,
    pub by: Option<String>,
    /// The agent the client says it works as (not checked).
    pub agent: Option<String>,
    pub quiet: bool,
}

tokio::task_local! {
    /// The live context of the request being served.
    pub static LIVE: Context;
}

impl Context {
    /// From a request under `/v1`: its route without the namespace and
    /// ids (`http:nodes/neighbors`), its caller, and the quiet header.
    pub fn of(path: &str, by: Option<&str>, headers: &HeaderMap) -> Self {
        let parts: Vec<&str> = path
            .trim_start_matches("/v1")
            .trim_matches('/')
            .split('/')
            .skip(1)
            .filter(|part| !looks_like_id(part))
            .collect();
        let quiet = headers
            .get(QUIET)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
        Self {
            // A GQ statement, in a transaction or not, is a query.
            source: if parts.last() == Some(&"query") {
                "query".into()
            } else if parts.is_empty() {
                "http".into()
            } else {
                format!("http:{}", parts.join("/"))
            },
            by: by.map(str::to_owned),
            agent: headers
                .get(AGENT)
                .and_then(|v| v.to_str().ok())
                .and_then(agent_name),
            quiet,
        }
    }
}

/// A name a client gives for its agent, when it is one: short, printable,
/// and without spaces.
pub fn agent_name(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()
        && text.chars().count() <= 64
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':')))
    .then(|| text.to_owned())
}

fn looks_like_id(part: &str) -> bool {
    part.len() == 36 && part.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// The current request's context, to carry to a blocking thread.
pub fn current() -> Option<Context> {
    LIVE.try_with(Clone::clone).ok()
}

/// Held while a request's engine work runs on a blocking thread: its walks
/// are reported as the request's, or not at all when it is quiet.
pub struct Entered {
    _activity: Option<grafeno::live::ActivityGuard>,
    _quiet: Option<grafeno::live::QuietGuard>,
}

/// Enters `context` on this thread (a blocking one).
pub fn enter(context: Option<&Context>) -> Entered {
    match context {
        None => Entered {
            _activity: None,
            _quiet: None,
        },
        Some(context) if context.quiet => Entered {
            _activity: None,
            _quiet: Some(grafeno::live::quiet()),
        },
        Some(context) => Entered {
            _activity: Some(grafeno::live::activity_as(
                context.source.clone(),
                context.by.as_deref(),
                context.agent.as_deref(),
            )),
            _quiet: None,
        },
    }
}

#[derive(Deserialize, Default)]
pub struct LiveParams {
    /// Batches a slow client may have waiting (1–4096, default 256).
    capacity: Option<usize>,
}

/// `GET /v1/{ns}/live` (administering the namespace): the walks of reads
/// in `ns` as they happen. Events: `batch` (`{activity, ns, events}`, each
/// event `{kind: "node", id}` or `{kind: "edge", id, from, to}`) and `lost`
/// (`{count}`, events dropped because the client fell behind). Disabled by
/// `[live] enabled = false`; at most `[live] max_watchers` at once.
pub async fn stream(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Params(params): Params<LiveParams>,
) -> ApiResult<Response> {
    let settings = &state.live;
    if !settings.enabled {
        return Err(ApiError::with_status(
            axum::http::StatusCode::NOT_FOUND,
            "disabled",
            "live traversal is disabled on this server ([live] enabled = false)",
        ));
    }
    if state.db.watchers() >= settings.max_watchers {
        return Err(ApiError::with_status(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "too_many_watchers",
            format!(
                "{} watchers already ([live] max_watchers)",
                settings.max_watchers
            ),
        ));
    }
    let ns = state.db.resolve_alias(&ns)?.unwrap_or(ns);
    let watch = state.db.watch(
        Some(&ns),
        params.capacity.unwrap_or(CAPACITY).clamp(1, 4096),
    );
    // A thread waits on the engine's channel and hands batches to the
    // response; it ends when the client goes (the channel closes).
    let (tx, rx) = tokio::sync::mpsc::channel::<Event>(64);
    std::thread::Builder::new()
        .name("grafeno-live".into())
        .spawn(move || {
            loop {
                let lost = watch.take_lost();
                if lost > 0 {
                    let event = Event::default()
                        .event("lost")
                        .data(serde_json::json!({ "count": lost }).to_string());
                    if tx.blocking_send(event).is_err() {
                        return;
                    }
                }
                match watch.next(Duration::from_millis(500)) {
                    Some(batch) => {
                        let event = Event::default()
                            .event("batch")
                            .data(serde_json::to_string(&batch).unwrap_or_default());
                        if tx.blocking_send(event).is_err() {
                            return;
                        }
                    }
                    None if tx.is_closed() => return,
                    None => {}
                }
            }
        })
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|event| (Ok::<_, Infallible>(event), rx))
    });
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// `[live]` in `grafeno.toml`; missing values take the defaults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveConfig {
    /// Off: `GET /v1/{ns}/live` answers 404 and nothing is watched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Streams open at once on the server (8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_watchers: Option<usize>,
}

impl LiveConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn settings(&self) -> Settings {
        let base = Settings::default();
        Settings {
            enabled: self.enabled.unwrap_or(base.enabled),
            max_watchers: self
                .max_watchers
                .filter(|n| *n > 0)
                .unwrap_or(base.max_watchers),
        }
    }
}

/// The `[live]` settings.
#[derive(Clone, Debug)]
pub struct Settings {
    pub enabled: bool,
    pub max_watchers: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_watchers: 8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_reported_by_its_route_without_ids() {
        let headers = HeaderMap::new();
        let context = Context::of(
            "/v1/team/nodes/0193a5b2-7c1d-7e4f-8a9b-0c1d2e3f4a5b/neighbors",
            Some("ana"),
            &headers,
        );
        assert_eq!(context.source, "http:nodes/neighbors");
        assert_eq!(context.by.as_deref(), Some("ana"));
        assert!(!context.quiet);
        assert_eq!(
            Context::of("/team/k-hop", None, &headers).source,
            "http:k-hop"
        );
        assert_eq!(
            Context::of("/v1/team/query", None, &headers).source,
            "query"
        );
        let in_transaction = "/v1/team/transactions/0193a5b2-7c1d-7e4f-8a9b-0c1d2e3f4a5b/query";
        assert_eq!(Context::of(in_transaction, None, &headers).source, "query");
        let mut quiet = HeaderMap::new();
        quiet.insert(QUIET, "1".parse().unwrap());
        assert!(Context::of("/v1/team/query", None, &quiet).quiet);
    }
}
