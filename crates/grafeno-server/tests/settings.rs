//! A server's settings, changed with GQ (`SHOW SETTINGS`, `ALTER SERVER
//! SET/RESET`) by its owners, or in the file (`grafeno config set`): the
//! file keeps its comments, a value the server would not take is refused,
//! secrets are never shown, and the maintenance is taken at once.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use grafeno::Grafeno;
use grafeno_server::http::{AppState, router};
use grafeno_server::settings;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const OWNER: &str = "owner-secret";

const FILE: &str = "# The test server.
token = \"owner-secret\"

[storage]
# Kept as it is.
compression = \"auto\"
";

async fn query(app: &Router, key: &str, gq: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/default/query")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "query": gq }).to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[test]
fn the_file_is_edited_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grafeno.toml");
    std::fs::write(&path, FILE).unwrap();
    settings::set(&path, "maintenance.window", &json!("07:00-09:00")).unwrap();
    settings::set(&path, "maintenance.compact", &json!("window")).unwrap();
    settings::set(&path, "indexing", &json!({ "mode": "hybrid" })).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# The test server.") && text.contains("# Kept as it is."),
        "{text}"
    );
    assert_eq!(
        settings::get(&path, "maintenance.window").unwrap(),
        Some(json!("07:00-09:00"))
    );
    assert_eq!(
        settings::get(&path, "indexing.mode").unwrap(),
        Some(json!("hybrid"))
    );
    // Secrets are hidden, and not set here.
    assert_eq!(
        settings::get(&path, "token").unwrap(),
        Some(json!(settings::HIDDEN))
    );
    assert!(
        settings::list(&path)
            .unwrap()
            .contains(&("token".to_owned(), json!(settings::HIDDEN)))
    );
    assert!(settings::set(&path, "token", &json!("other")).is_err());
    // What the server would not take is refused, and the file stays.
    assert!(settings::set(&path, "maintenance.window", &json!("25:00-26:00")).is_err());
    assert!(settings::set(&path, "nonsense", &json!(1)).is_err());
    assert!(settings::set(&path, "maintenance.max_secs", &json!("soon")).is_err());
    assert_eq!(
        settings::get(&path, "maintenance.window").unwrap(),
        Some(json!("07:00-09:00"))
    );
    // Taken out, a section left empty goes too.
    assert!(settings::unset(&path, "indexing.mode").unwrap());
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("[indexing]")
    );
    assert!(!settings::unset(&path, "indexing.mode").unwrap());
}

/// Embeddings providers by name, one per set of namespaces, are set and
/// taken out by command; two providers for one namespace are refused.
#[test]
fn embedding_providers_are_set_by_command() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grafeno.toml");
    std::fs::write(&path, FILE).unwrap();
    settings::set(
        &path,
        "embeddings.url",
        &json!("http://127.0.0.1:1234/v1/embeddings"),
    )
    .unwrap();
    settings::set(&path, "embeddings.namespaces", &json!(["*"])).unwrap();
    for (key, value) in [
        ("url", json!("http://127.0.0.1:1235/v1/embeddings")),
        ("model", json!("a-legal-model")),
        ("namespaces", json!(["laws"])),
    ] {
        settings::set(&path, &format!("embeddings.providers.law.{key}"), &value).unwrap();
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[embeddings.providers.law]"), "{text}");
    assert!(!text.contains("[embeddings.providers]"), "{text}");
    assert_eq!(
        settings::get(&path, "embeddings.providers.law.model").unwrap(),
        Some(json!("a-legal-model"))
    );
    let config: grafeno_server::config::Config = toml::from_str(&text).unwrap();
    let set = config.embeddings.build().unwrap().unwrap();
    assert_eq!(set.for_namespace("laws").unwrap().name(), "law");
    assert_eq!(set.for_namespace("notes").unwrap().name(), "default");
    // A namespace given to two providers is not taken.
    let refused = settings::set(&path, "embeddings.namespaces", &json!(["*", "laws"]));
    assert!(refused.unwrap_err().contains("two providers"));
    // Taken out key by key, the provider's tables go too.
    for key in ["url", "model", "namespaces"] {
        assert!(settings::unset(&path, &format!("embeddings.providers.law.{key}")).unwrap());
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("providers"), "{text}");
    assert!(text.contains("[embeddings]"), "{text}");
}

/// Collaborative memory's settings are set by command like the rest, and
/// checked as the server reads them.
#[test]
fn collaboration_settings_are_set_by_command() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grafeno.toml");
    std::fs::write(&path, FILE).unwrap();
    settings::set(&path, "collaboration.lease_default_secs", &json!(600)).unwrap();
    settings::set(&path, "collaboration.enabled", &json!(false)).unwrap();
    assert_eq!(
        settings::get(&path, "collaboration.lease_default_secs").unwrap(),
        Some(json!(600))
    );
    let config = grafeno_server::config::Config::load(&path).unwrap();
    assert_eq!(config.collaboration.lease_default_secs, Some(600));
    assert_eq!(config.collaboration.enabled, Some(false));
    // A value the server would not take is refused.
    assert!(settings::set(&path, "collaboration.lease_default_secs", &json!("soon")).is_err());
    assert!(settings::set(&path, "collaboration.nonsense", &json!(1)).is_err());
    assert!(settings::unset(&path, "collaboration.enabled").unwrap());
}

#[test]
fn live_settings_are_set_by_command() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grafeno.toml");
    std::fs::write(&path, FILE).unwrap();
    settings::set(&path, "live.enabled", &json!(false)).unwrap();
    settings::set(&path, "live.max_watchers", &json!(2)).unwrap();
    let config = grafeno_server::config::Config::load(&path).unwrap();
    let live = config.live.settings();
    assert!(!live.enabled);
    assert_eq!(live.max_watchers, 2);
    assert!(settings::set(&path, "live.max_watchers", &json!("many")).is_err());
    assert!(settings::set(&path, "live.nonsense", &json!(1)).is_err());
    assert!(settings::unset(&path, "live.enabled").unwrap());
}

#[tokio::test]
async fn owners_change_the_settings_with_gq() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grafeno.toml");
    std::fs::write(&path, FILE).unwrap();
    let state = AppState::new(Arc::new(Grafeno::in_memory().unwrap()), Some(OWNER))
        .with_token_file(Some(path.clone()));
    let app = router(state.clone());

    let (status, shown) = query(&app, OWNER, "SHOW SETTINGS").await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["columns"], json!(["key", "value"]));
    assert!(
        shown["rows"]
            .as_array()
            .unwrap()
            .contains(&json!(["token", settings::HIDDEN]))
    );

    // The maintenance is taken at once.
    let (status, set) = query(
        &app,
        OWNER,
        "ALTER SERVER SET maintenance = {compact: 'window', window: '07:00-09:00', maximum: true}",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["rows"][0][2], "now");
    assert_eq!(state.maintenance().window, Some("07:00-09:00".into()));
    assert!(state.maintenance().maximum);
    let (_, set) = query(
        &app,
        OWNER,
        "ALTER SERVER SET maintenance.window = '01:00-02:00'",
    )
    .await;
    assert_eq!(set["rows"][0][2], "now");
    assert_eq!(state.maintenance().window, Some("01:00-02:00".into()));
    // Anything else when the server restarts; in the file at once.
    let (_, set) = query(&app, OWNER, "ALTER SERVER SET changes.max_age_days = 3").await;
    assert_eq!(set["rows"][0][2], "when the server restarts");
    assert_eq!(
        settings::get(&path, "changes.max_age_days").unwrap(),
        Some(json!(3))
    );
    // Refused values change nothing.
    let (status, _) = query(&app, OWNER, "ALTER SERVER SET maintenance.window = 'never'").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(state.maintenance().window, Some("01:00-02:00".into()));
    // Reset: the default comes back (no section: every night, packed).
    let (_, reset) = query(&app, OWNER, "ALTER SERVER RESET maintenance").await;
    assert_eq!(reset["rows"][0][1], true);
    assert_eq!(state.maintenance().window, Some("03:00-05:00".into()));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# Kept as it is.") && !text.contains("[maintenance]"),
        "{text}"
    );
    // A window alone keeps compaction on, and is checked.
    let (status, _) = query(
        &app,
        OWNER,
        "ALTER SERVER SET maintenance.window = '99:00-03:00'",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = query(
        &app,
        OWNER,
        "ALTER SERVER SET maintenance.window = '04:00-06:00'",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(state.maintenance().window(), Ok(Some((240, 360))));
    let (_, _) = query(&app, OWNER, "ALTER SERVER SET maintenance.compact = 'off'").await;
    assert_eq!(state.maintenance().window(), Ok(None));
    let (status, _) = query(
        &app,
        OWNER,
        "ALTER SERVER SET maintenance.window = '24:00-01:00'",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    query(&app, OWNER, "ALTER SERVER RESET maintenance").await;

    // Only owners.
    let request = Request::builder()
        .method("POST")
        .uri("/v1/keys")
        .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "name": "writer", "grants": [{"namespace": "default", "role": "admin"}] })
                .to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let secret = serde_json::from_slice::<Value>(&bytes).unwrap()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, body) = query(&app, &secret, "SHOW SETTINGS").await;
    assert_ne!(status, StatusCode::OK, "{body}");
    let (status, _) = query(
        &app,
        &secret,
        "ALTER SERVER SET maintenance.window = '05:00-06:00'",
    )
    .await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_server_without_a_settings_file_says_so() {
    let app = router(AppState::new(
        Arc::new(Grafeno::in_memory().unwrap()),
        Some(OWNER),
    ));
    let (status, body) = query(&app, OWNER, "SHOW SETTINGS").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("settings file"), "{body}");
}

#[test]
fn engram_settings_are_set_by_command() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grafeno.toml");
    std::fs::write(&path, FILE).unwrap();
    for (key, value) in [
        ("learn", json!(true)),
        ("window", json!(6)),
        ("form_after", json!(3)),
        ("rate", json!(0.3)),
        ("half_life_days", json!(14)),
        ("min_strength", json!(0.5)),
        ("max_per_memory", json!(4)),
    ] {
        settings::set(&path, &format!("engrams.{key}"), &value).unwrap();
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[engrams]"), "{text}");
    let config: grafeno_server::config::Config = toml::from_str(&text).unwrap();
    let engrams = config.engrams.settings();
    assert!(engrams.learn);
    assert_eq!(engrams.learning.window, 6);
    assert_eq!(engrams.learning.form_after, 3);
    assert_eq!(engrams.min_strength, 0.5);
    assert_eq!(engrams.learning.max_per_memory, 4);
    // A key the section does not have is refused.
    assert!(settings::set(&path, "engrams.learns", &json!(true)).is_err());
}
