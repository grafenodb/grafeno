//! A palace a project each, in one namespace, through the server: recall
//! over HTTP and `context` over the memory tools stay in the palace or the
//! room asked for, and a room two palaces have is named as `palace/room`
//! or found by where the memory already is.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use grafeno::Grafeno;
use grafeno_server::http::{AppState, router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A memory tool's answer: its JSON when it gave JSON, or its text.
async fn tool(app: &Router, name: &str, arguments: Value) -> (bool, Value) {
    let (status, body) = post(app, &format!("/v1/agent/tools/{name}"), arguments).await;
    let text = body["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let ok = status.is_success() && body["isError"] != json!(true);
    (
        ok,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

#[tokio::test]
async fn recall_and_context_keep_to_a_palace_and_rooms_resolve() {
    let app = router(AppState::new(Arc::new(Grafeno::in_memory().unwrap()), None));
    for palace in ["alpha", "beta"] {
        let (ok, made) = tool(&app, "palace_create", json!({ "name": palace })).await;
        assert!(ok, "{made}");
        let (ok, made) = tool(
            &app,
            "palace_create_room",
            json!({ "palace": palace, "name": "General" }),
        )
        .await;
        assert!(ok, "{made}");
    }
    let mut ids = Vec::new();
    for (palace, text) in [
        ("alpha", "Alpha deploys the billing service on Tuesdays"),
        (
            "beta",
            "Beta deploys the billing service on Fridays, billing deploy day",
        ),
    ] {
        let (ok, made) = tool(
            &app,
            "remember",
            json!({ "text": text, "labels": ["Decision"] }),
        )
        .await;
        assert!(ok, "{made}");
        let id = made["id"].as_str().unwrap().to_owned();
        // As palace/room: two palaces have a room called General.
        let (ok, anchored) = tool(
            &app,
            "palace_anchor",
            json!({ "memory": id, "room": format!("{palace}/General") }),
        )
        .await;
        assert!(ok, "{anchored}");
        ids.push(id);
    }
    let (alpha, beta) = (&ids[0], &ids[1]);

    // A room by its name alone: refused, saying how to name it.
    let (status, body) = post(
        &app,
        "/v1/agent/recall",
        json!({ "text": "billing deploy day", "room": "General" }),
    )
    .await;
    assert!(!status.is_success(), "{body}");
    assert!(body.to_string().contains("alpha/General"), "{body}");

    // Anchoring a memory already in alpha, in a General by name alone:
    // alpha's, from where the memory already is.
    let (ok, anchored) = tool(
        &app,
        "palace_anchor",
        json!({ "memory": alpha, "room": "General", "locus": "decisions" }),
    )
    .await;
    assert!(ok, "the memory's palace decides: {anchored}");

    // Recall over HTTP, kept to alpha: beta's better match stays out.
    let (status, everywhere) = post(
        &app,
        "/v1/agent/recall",
        json!({ "text": "billing deploy day", "expand": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{everywhere}");
    assert_eq!(everywhere[0]["node"]["id"], json!(beta), "{everywhere}");
    let (status, in_alpha) = post(
        &app,
        "/v1/agent/recall",
        json!({ "text": "billing deploy day", "palace": "alpha" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{in_alpha}");
    let found: Vec<&Value> = in_alpha
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["node"]["id"])
        .collect();
    assert_eq!(found, vec![&json!(alpha)], "{in_alpha}");

    // The context tool, kept to beta's room.
    let (ok, context) = tool(
        &app,
        "context",
        json!({ "query": "billing deploy day", "room": "beta/General" }),
    )
    .await;
    assert!(ok, "{context}");
    let text = context.as_str().unwrap_or_default();
    assert!(
        text.contains("Fridays") && !text.contains("Tuesdays"),
        "{text}"
    );
}
