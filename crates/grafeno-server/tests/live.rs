//! Live traversal over HTTP: `GET /v1/{ns}/live` streams what reads walk,
//! as they walk it, to whoever administers the namespace; quiet requests
//! and other namespaces stay out; nothing is stored.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use grafeno::Grafeno;
use grafeno_server::http::{AppState, router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const OWNER: &str = "owner-secret";

async fn call(
    app: &Router,
    key: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
    quiet: bool,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {key}"));
    if quiet {
        request = request.header("x-grafeno-quiet", "1");
    }
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
    )
}

async fn owner(app: &Router, method: &str, uri: &str, body: Value) -> Value {
    let (status, value) = call(app, OWNER, method, uri, Some(body), false).await;
    assert!(status.is_success(), "{method} {uri}: {status} {value}");
    value
}

/// A graph a → b → c in `team`, and a key that only reads it.
async fn world(state: AppState) -> (Router, [String; 3], String) {
    let app = router(state);
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        let node = owner(
            &app,
            "POST",
            "/v1/team/nodes",
            json!({ "labels": ["Note"], "props": { "name": name } }),
        )
        .await;
        ids.push(node["id"].as_str().unwrap().to_owned());
    }
    for (from, to) in [(0, 1), (1, 2)] {
        owner(
            &app,
            "POST",
            "/v1/team/edges",
            json!({ "label": "links", "from": ids[from], "to": ids[to] }),
        )
        .await;
    }
    for statement in [
        "CREATE ROLE team_reader",
        "GRANT read ON NAMESPACE team TO team_reader",
        "CREATE SERVICE ACCOUNT rita",
        "GRANT ROLE team_reader TO rita",
    ] {
        owner(
            &app,
            "POST",
            "/v1/default/query",
            json!({ "query": statement }),
        )
        .await;
    }
    let rita = owner(
        &app,
        "POST",
        "/v1/keys",
        json!({ "name": "rita-key", "account": "rita" }),
    )
    .await["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    (app, ids.try_into().unwrap(), rita)
}

fn state() -> AppState {
    AppState::new(Arc::new(Grafeno::in_memory().unwrap()), Some(OWNER))
}

/// Opens the stream and reads its events as they come.
struct Stream {
    body: Body,
    text: String,
}

impl Stream {
    async fn open(app: &Router, key: &str) -> Result<Self, (StatusCode, String)> {
        let request = Request::builder()
            .uri("/v1/team/live")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::ACCEPT, "text/event-stream")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        if response.status() != StatusCode::OK {
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            return Err((status, String::from_utf8_lossy(&bytes).into_owned()));
        }
        Ok(Self {
            body: response.into_body(),
            text: String::new(),
        })
    }

    /// The `batch` events until one comes from `source`.
    async fn batch_from(&mut self, source: &str) -> Vec<Value> {
        loop {
            let batches = self.batches();
            if batches.iter().any(|b| b["activity"]["source"] == source) {
                return batches;
            }
            let frame = tokio::time::timeout(Duration::from_secs(5), self.body.frame())
                .await
                .unwrap_or_else(|_| panic!("a batch from {source} in time: {}", self.text))
                .unwrap()
                .unwrap();
            if let Ok(data) = frame.into_data() {
                self.text.push_str(&String::from_utf8_lossy(&data));
            }
        }
    }

    /// Reads one more frame.
    async fn more(&mut self) {
        let frame = tokio::time::timeout(Duration::from_secs(5), self.body.frame())
            .await
            .unwrap_or_else(|_| panic!("more events in time: {}", self.text))
            .unwrap()
            .unwrap();
        if let Ok(data) = frame.into_data() {
            self.text.push_str(&String::from_utf8_lossy(&data));
        }
    }

    fn batches(&self) -> Vec<Value> {
        self.text
            .split("\n\n")
            .filter(|event| event.contains("event: batch"))
            .filter_map(|event| {
                let data = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .collect::<String>();
                serde_json::from_str(&data).ok()
            })
            .collect()
    }
}

#[tokio::test]
async fn an_administrator_watches_queries_and_tools_walk_the_graph() {
    let (app, [a, b, c], _) = world(state()).await;
    let mut stream = Stream::open(&app, OWNER).await.unwrap();

    // A quiet read (a viewer drawing the graph) is not reported.
    let (status, _) = call(
        &app,
        OWNER,
        "POST",
        "/v1/team/k-hop",
        Some(json!({ "start": a, "depth": 2 })),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A GQ query that walks a → b → c.
    let (status, rows) = call(
        &app,
        OWNER,
        "POST",
        "/v1/team/query",
        Some(json!({ "query": "MATCH (x:Note {name: 'a'})-[:links]->(y)-[:links]->(z) RETURN z.name" })),
        false,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let batches = stream.batch_from("query").await;
    assert!(
        batches
            .iter()
            .all(|b| b["activity"]["source"] != "http:k-hop"),
        "the quiet request is not there: {batches:?}"
    );
    let query: Vec<&Value> = batches
        .iter()
        .filter(|b| b["activity"]["source"] == "query")
        .flat_map(|b| b["events"].as_array().unwrap())
        .collect();
    let edges: Vec<(&str, &str)> = query
        .iter()
        .filter(|e| e["kind"] == "edge")
        .map(|e| (e["from"].as_str().unwrap(), e["to"].as_str().unwrap()))
        .collect();
    assert!(edges.contains(&(a.as_str(), b.as_str())), "{query:?}");
    assert!(edges.contains(&(b.as_str(), c.as_str())), "{query:?}");

    // A write that walks first (MATCH … CREATE) is a query too.
    let (status, wrote) = call(
        &app,
        OWNER,
        "POST",
        "/v1/team/query",
        Some(json!({ "query": "MATCH (x:Note {name: 'c'})<-[:links]-(y) CREATE (y)-[:seen]->(:Note {name: 'd'})" })),
        false,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{wrote}");
    let before = stream.batches().len();
    loop {
        let batches = stream.batch_from("query").await;
        if batches.len() > before {
            break;
        }
        stream.more().await;
    }

    // A traversal route, reported by its route.
    owner(
        &app,
        "POST",
        "/v1/team/k-hop",
        json!({ "start": b, "depth": 1 }),
    )
    .await;
    let batches = stream.batch_from("http:k-hop").await;
    let hop = batches
        .iter()
        .find(|b| b["activity"]["source"] == "http:k-hop")
        .unwrap();
    assert_eq!(hop["ns"], "team");
    assert_eq!(hop["events"][0], json!({ "kind": "node", "id": b }));

    // A memory tool, reported by its name.
    owner(&app, "POST", "/v1/team/tools/get_node", json!({ "id": c })).await;
    stream.batch_from("tool:get_node").await;

    // Nothing of it was kept: the change log has only the writes.
    let changes = owner(&app, "GET", "/v1/team/changes", Value::Null).await;
    assert!(
        changes["changes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|change| change["op"] != "read"),
        "{changes}"
    );
}

#[tokio::test]
async fn a_reader_may_not_watch_and_a_disabled_stream_is_not_found() {
    let (app, _, rita) = world(state()).await;
    let (status, text) = Stream::open(&app, &rita).await.err().unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    let disabled = state().with_live(grafeno_server::live::Settings {
        enabled: false,
        max_watchers: 8,
    });
    let (app, _, _) = world(disabled).await;
    let (status, text) = Stream::open(&app, OWNER).await.err().unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
}

#[tokio::test]
async fn watchers_are_limited() {
    let limited = state().with_live(grafeno_server::live::Settings {
        enabled: true,
        max_watchers: 1,
    });
    let (app, _, _) = world(limited).await;
    let first = Stream::open(&app, OWNER).await.unwrap();
    let (status, _) = Stream::open(&app, OWNER).await.err().unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    drop(first);
    // The engine forgets a watcher once its stream's thread sees the
    // client gone.
    let mut again = None;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(stream) = Stream::open(&app, OWNER).await {
            again = Some(stream);
            break;
        }
    }
    assert!(again.is_some(), "a closed stream frees its place");
}

/// A tool run by the owner, as an agent named in `X-Grafeno-Agent` when given.
async fn tool_as(app: &Router, agent: Option<&str>, name: &str, arguments: Value) -> Value {
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("/v1/team/tools/{name}"))
        .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(agent) = agent {
        request = request.header("x-grafeno-agent", agent);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(arguments.to_string())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_ne!(value["isError"], true, "{name}: {value}");
    value["structuredContent"].clone()
}

#[tokio::test]
async fn agents_are_named_and_the_connections_they_make_are_seen_forming() {
    let (app, [a, b, c], _) = world(state()).await;
    let mut stream = Stream::open(&app, OWNER).await.unwrap();

    // Named by the header an MCP server started --as sends.
    tool_as(&app, Some("codex"), "get_node", json!({ "id": a })).await;
    let batches = stream.batch_from("tool:get_node").await;
    let read = batches
        .iter()
        .find(|b| b["activity"]["source"] == "tool:get_node")
        .unwrap();
    assert_eq!(read["activity"]["agent"], "codex", "{read}");

    // A hyperedge made: one new_hyper per participant, by its agent.
    let made = tool_as(
        &app,
        Some("grok"),
        "relate_group",
        json!({
            "label": "decision",
            "participants": [
                { "node": a, "role": "proposer" },
                { "node": b, "role": "reviewer" },
                { "node": c, "role": "subject" }
            ]
        }),
    )
    .await;
    let hyper = made["id"].as_str().unwrap().to_owned();
    let batches = stream.batch_from("tool:relate_group").await;
    let joined: Vec<&str> = batches
        .iter()
        .filter(|b| b["activity"]["source"] == "tool:relate_group")
        .inspect(|b| assert_eq!(b["activity"]["agent"], "grok", "{b}"))
        .flat_map(|b| b["events"].as_array().unwrap())
        .filter(|e| e["kind"] == "new_hyper" && e["id"] == hyper.as_str())
        .map(|e| e["node"].as_str().unwrap())
        .collect();
    assert_eq!(joined.len(), 3, "{batches:?}");
    for node in [&a, &b, &c] {
        assert!(joined.contains(&node.as_str()));
    }

    // Reading it back walks to each participant.
    tool_as(&app, None, "find_group", json!({ "id": hyper })).await;
    let batches = stream.batch_from("tool:find_group").await;
    let walked = batches
        .iter()
        .filter(|b| b["activity"]["source"] == "tool:find_group")
        .flat_map(|b| b["events"].as_array().unwrap())
        .filter(|e| e["kind"] == "hyper" && e["id"] == hyper.as_str())
        .count();
    assert!(walked >= 3, "{batches:?}");

    // A collaboration tool names its agent in agent_id; the agent's node
    // it makes is seen made.
    tool_as(&app, None, "agent_start", json!({ "agent_id": "agy" })).await;
    let batches = stream.batch_from("tool:agent_start").await;
    let start: Vec<&Value> = batches
        .iter()
        .filter(|b| b["activity"]["source"] == "tool:agent_start")
        .collect();
    assert!(
        start.iter().all(|b| b["activity"]["agent"] == "agy"),
        "{start:?}"
    );
    assert!(
        start
            .iter()
            .flat_map(|b| b["events"].as_array().unwrap())
            .any(|e| e["kind"] == "new_node"),
        "{start:?}"
    );

    // An edge made: from and to as recorded.
    tool_as(
        &app,
        Some("codex"),
        "relate",
        json!({ "from": a, "label": "reviews", "to": c }),
    )
    .await;
    let batches = stream.batch_from("tool:relate").await;
    assert!(
        batches
            .iter()
            .filter(|b| b["activity"]["source"] == "tool:relate")
            .flat_map(|b| b["events"].as_array().unwrap())
            .any(|e| e["kind"] == "new_edge" && e["from"] == a.as_str() && e["to"] == c.as_str()),
        "{batches:?}"
    );
}
