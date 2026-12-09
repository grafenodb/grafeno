//! `[engrams]`: a touch `together` learns engrams in the same write.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use grafeno::{Grafeno, NewNode, NodeId, Timestamp};
use grafeno_memory::engram::{Dynamics, LearnOptions, Origin, engrams_of};
use grafeno_server::engrams::Settings;
use grafeno_server::http::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const NS: &str = "agent";

fn setup(settings: Settings) -> (Router, Arc<Grafeno>, Vec<NodeId>) {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let ids = db
        .write(|tx| {
            (0..4)
                .map(|i| tx.create_node(NS, NewNode::new("Memory").text(format!("memory {i}"))))
                .collect()
        })
        .unwrap();
    let app = router(AppState::new(db.clone(), None).with_engrams(settings));
    (app, db, ids)
}

async fn touch(app: &Router, body: Value) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/{NS}/touch"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

fn learning() -> Settings {
    Settings {
        learn: true,
        learning: LearnOptions {
            form_after: 2,
            ..LearnOptions::default()
        },
        ..Settings::default()
    }
}

fn engrams(db: &Grafeno, node: NodeId) -> Vec<grafeno_memory::engram::Engram> {
    let read = db.begin_read().unwrap();
    engrams_of(&read, NS, node, Timestamp::now(), &Dynamics::default()).unwrap()
}

#[tokio::test]
async fn memories_touched_together_form_an_engram() {
    let (app, db, ids) = setup(learning());
    let used = json!({ "ids": [ids[0], ids[1], ids[2]], "together": true });
    assert_eq!(touch(&app, used.clone()).await, StatusCode::NO_CONTENT);
    assert!(engrams(&db, ids[0]).is_empty());
    assert_eq!(touch(&app, used.clone()).await, StatusCode::NO_CONTENT);
    let formed = engrams(&db, ids[0]);
    assert_eq!(formed.len(), 1);
    let mut members = vec![ids[0], ids[1], ids[2]];
    members.sort();
    assert_eq!(formed[0].members, members);
    assert_eq!(formed[0].origin, Origin::Coactivation);
    // The touch still counted as accesses.
    let read = db.begin_read().unwrap();
    let node = read.node(NS, ids[0]).unwrap().unwrap();
    assert_eq!(read.memory(NS, &node).unwrap().accesses, 2);
    drop(read);

    // Used together again: the engram is activated, not repeated.
    assert_eq!(touch(&app, used).await, StatusCode::NO_CONTENT);
    let again = engrams(&db, ids[0]);
    assert_eq!(again.len(), 1);
    assert!(again[0].strength > formed[0].strength);
}

#[tokio::test]
async fn touches_learn_nothing_unless_together_and_learning_is_on() {
    let (app, db, ids) = setup(learning());
    for _ in 0..3 {
        let status = touch(&app, json!({ "ids": [ids[0], ids[1]] })).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert!(engrams(&db, ids[0]).is_empty());

    let (app, db, ids) = setup(Settings::default());
    for _ in 0..3 {
        let status = touch(&app, json!({ "ids": [ids[0], ids[1]], "together": true })).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert!(engrams(&db, ids[0]).is_empty());

    // An unknown field is still refused.
    let (app, _, ids) = setup(learning());
    let status = touch(&app, json!({ "ids": [ids[0]], "togther": true })).await;
    assert!(status.is_client_error());
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    use http_body_util::BodyExt;
    let request = Request::builder().method(method).uri(uri);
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
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

#[tokio::test]
async fn engrams_are_stated_read_completed_and_dissolved_over_http() {
    let (app, _db, ids) = setup(Settings::default());
    let uri = format!("/v1/{NS}/engrams");
    let members = json!([ids[0], ids[1], ids[2]]);
    let (status, written) = call(
        &app,
        "POST",
        &uri,
        Some(json!({ "members": members, "reason": "one incident" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{written}");
    assert_eq!(written["created"], true);
    let engram = written["engram"]["id"].as_str().unwrap().to_owned();
    // Stated again: activated, not repeated.
    let (status, again) = call(&app, "POST", &uri, Some(json!({ "members": members }))).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["engram"]["activations"], 2);

    let (status, of) = call(&app, "GET", &format!("{uri}?node={}", ids[1]), None).await;
    assert_eq!(status, StatusCode::OK, "{of}");
    assert_eq!(of.as_array().unwrap().len(), 1);
    assert_eq!(of[0]["reason"], "one incident");

    let (status, completed) = call(
        &app,
        "POST",
        &format!("{uri}/complete"),
        Some(json!({ "nodes": [ids[0]] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed.as_array().unwrap().len(), 2);

    let (status, weak) = call(&app, "GET", &format!("{uri}/weak"), None).await;
    assert_eq!(status, StatusCode::OK, "{weak}");
    assert!(weak["weak"].as_array().unwrap().is_empty());
    assert!(weak["overlapping"].as_array().unwrap().is_empty());

    let (status, refused) = call(&app, "POST", &uri, Some(json!({ "members": [ids[0]] }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    let (status, _) = call(&app, "DELETE", &format!("{uri}/{engram}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&app, "DELETE", &format!("{uri}/{engram}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn recall_and_context_follow_engrams_when_asked() {
    let db = Arc::new(Grafeno::in_memory().unwrap());
    let (incident, runbook) = db
        .write(|tx| {
            let incident = tx.create_node(NS, NewNode::new("Experience").text("Orion outage"))?;
            let runbook = tx.create_node(
                NS,
                NewNode::new("Document").text("Runbook basalt: drain the queue"),
            )?;
            Ok((incident, runbook))
        })
        .unwrap();
    let app = router(AppState::new(db.clone(), None));
    let (status, _) = call(
        &app,
        "POST",
        &format!("/v1/{NS}/engrams"),
        Some(json!({ "members": [incident, runbook], "strength": 0.9 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let ids = |results: &Value| -> Vec<String> {
        results
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["node"]["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let recall = format!("/v1/{NS}/recall");
    let (_, plain) = call(&app, "POST", &recall, Some(json!({ "text": "orion" }))).await;
    assert!(!ids(&plain).contains(&runbook.to_string()));
    let (status, followed) = call(
        &app,
        "POST",
        &recall,
        Some(json!({ "text": "orion", "engrams": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{followed}");
    assert_eq!(
        ids(&followed),
        vec![incident.to_string(), runbook.to_string()]
    );
    assert!(
        followed[1]["signals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["kind"] == "engram")
    );
    // Weaker than asked: not followed.
    let (_, strict) = call(
        &app,
        "POST",
        &recall,
        Some(json!({ "text": "orion", "engrams": { "min_strength": 0.95 } })),
    )
    .await;
    assert!(!ids(&strict).contains(&runbook.to_string()));
    let (status, _) = call(
        &app,
        "POST",
        &recall,
        Some(json!({ "text": "orion", "engrams": { "min_strength": 2 } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, context) = call(
        &app,
        "POST",
        &format!("/v1/{NS}/context"),
        Some(json!({ "text": "orion", "engrams": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{context}");
    assert!(
        context["rendered"].as_str().unwrap().contains("basalt"),
        "{context}"
    );
}

#[tokio::test]
async fn recall_marks_what_an_engram_alone_brought_back_only_when_learning() {
    for learn in [false, true] {
        let db = Arc::new(Grafeno::in_memory().unwrap());
        let (incident, runbook) = db
            .write(|tx| {
                Ok((
                    tx.create_node(NS, NewNode::new("Experience").text("Orion outage"))?,
                    tx.create_node(NS, NewNode::new("Document").text("Runbook basalt"))?,
                ))
            })
            .unwrap();
        let state = AppState::new(db.clone(), None).with_engrams(Settings {
            learn,
            ..Settings::default()
        });
        let app = router(state);
        let (status, _) = call(
            &app,
            "POST",
            &format!("/v1/{NS}/engrams"),
            Some(json!({ "members": [incident, runbook] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, results) = call(
            &app,
            "POST",
            &format!("/v1/{NS}/recall"),
            Some(json!({ "text": "orion", "engrams": true })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(results[1]["node"]["id"], runbook.to_string());
        let marks = db
            .begin_read()
            .unwrap()
            .state_entries(NS, grafeno_memory::engram::BROUGHT, "", 10)
            .unwrap();
        assert_eq!(marks.len(), usize::from(learn), "learn {learn}");
    }
}

#[tokio::test]
async fn experiences_are_consolidated_over_http() {
    let (app, _db, ids) = setup(Settings::default());
    let status = touch(
        &app,
        json!({ "ids": [ids[0], ids[1], ids[2]], "task": "release 0.10" }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, written) = call(
        &app,
        "POST",
        &format!("/v1/{NS}/experiences"),
        Some(json!({ "task": "release 0.10" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{written}");
    assert_eq!(written["engram"]["origin"], "experience");
    assert_eq!(written["engram"]["members"].as_array().unwrap().len(), 3);
    let (status, _) = call(
        &app,
        "POST",
        &format!("/v1/{NS}/experiences"),
        Some(json!({ "task": "release 0.10" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
