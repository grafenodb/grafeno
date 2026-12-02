//! Two agents with keys that may change only what they recorded share a
//! project node. `remember` of an existing name updates it by default,
//! which the second agent may not do; `on_existing: "reuse"` gives it the
//! node's id without changing it (and still makes its links), and
//! `"fail"` says the name is taken.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use grafeno::Grafeno;
use grafeno_server::http::{AppState, router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const OWNER: &str = "remember-existing-owner";

async fn post(app: &Router, key: &str, uri: &str, body: Value) -> (bool, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (
        status.is_success() && value["isError"] != json!(true),
        value,
    )
}

async fn key(app: &Router, name: &str) -> String {
    let (ok, body) = post(
        app,
        OWNER,
        "/v1/keys",
        json!({ "name": name, "grants": [{ "namespace": "team", "role": "write" }], "own_only": true }),
    )
    .await;
    assert!(ok, "{body}");
    body["secret"].as_str().unwrap().to_owned()
}

async fn remember(app: &Router, key: &str, arguments: Value) -> (bool, Value) {
    let (ok, body) = post(app, key, "/v1/team/tools/remember", arguments).await;
    let text = body["content"][0]["text"].as_str().unwrap_or_default();
    (ok, serde_json::from_str(text).unwrap_or(body.clone()))
}

#[tokio::test]
async fn a_second_agent_reuses_a_node_it_may_not_change() {
    let app = router(AppState::new(
        Arc::new(Grafeno::in_memory().unwrap()),
        Some(OWNER),
    ));
    let (first, second) = (key(&app, "agent-a").await, key(&app, "agent-b").await);
    let project = json!({ "name": "Grafeno", "labels": ["Project"], "text": "The graph engine." });
    let (ok, made) = remember(&app, &first, project.clone()).await;
    assert!(ok, "{made}");
    let id = made["id"].as_str().unwrap().to_owned();

    // By default the second agent would change it, and may not.
    let (ok, refused) = remember(&app, &second, project.clone()).await;
    assert!(!ok, "{refused}");
    assert!(refused.to_string().contains("recorded"), "{refused}");

    // Reused: the same id, nothing of it changed, its links made.
    let (ok, note) = remember(
        &app,
        &second,
        json!({ "text": "Phase 17 starts next week", "labels": ["Decision"] }),
    )
    .await;
    assert!(ok, "{note}");
    let note = note["id"].as_str().unwrap().to_owned();
    let mut reuse = project.clone();
    reuse["on_existing"] = json!("reuse");
    reuse["text"] = json!("A different description that must not be written.");
    reuse["links"] = json!([{ "label": "has_decision", "to": note }]);
    let (ok, reused) = remember(&app, &second, reuse).await;
    assert!(ok, "{reused}");
    assert_eq!(reused["id"], json!(id));
    assert_eq!(reused["reused"], json!(true));
    assert_eq!(
        reused["edges"].as_array().map(Vec::len),
        Some(1),
        "{reused}"
    );
    let (ok, node) = post(
        &app,
        OWNER,
        &format!("/v1/team/tools/get_node"),
        json!({ "id": id }),
    )
    .await;
    assert!(ok, "{node}");
    let text = node["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("The graph engine."), "{text}");
    assert!(!text.contains("must not be written"), "{text}");

    // Failing: the name is taken, and the answer says how to use it.
    let mut fail = project.clone();
    fail["on_existing"] = json!("fail");
    let (ok, failed) = remember(&app, &first, fail).await;
    assert!(!ok, "{failed}");
    assert!(failed.to_string().contains("reuse"), "{failed}");

    // A new name is made whatever on_existing says.
    let (ok, made) = remember(
        &app,
        &second,
        json!({ "name": "Grafeno Studio", "labels": ["Project"], "text": "The app.", "on_existing": "reuse" }),
    )
    .await;
    assert!(ok, "{made}");
    assert_eq!(made["reused"], json!(false));

    // Anything else is refused.
    let mut odd = project;
    odd["on_existing"] = json!("merge");
    let (ok, refused) = remember(&app, &first, odd).await;
    assert!(!ok, "{refused}");
}
