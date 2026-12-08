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
