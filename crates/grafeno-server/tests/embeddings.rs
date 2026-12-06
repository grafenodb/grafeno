//! `[embeddings]`: an embeddings endpoint gives the vectors of new and
//! changed texts (in the background) and of questions that come without
//! one; a namespace it does not cover, a text with a vector of its own and
//! an endpoint that fails are left as they were. Providers by name embed
//! the namespaces they name, each with its own model.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use grafeno::Grafeno;
use grafeno_server::embeddings::{EmbeddingsConfig, Provider, embed_pass};
use grafeno_server::http::{AppState, router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tower::ServiceExt;

/// Words that mean the same go to the same number: "car" is near
/// "automobile" though they share no letter.
fn toy_vector(text: &str) -> Vec<f32> {
    let mut vector = vec![0.0f32; 8];
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let word = word.to_lowercase();
        let at = match word.as_str() {
            "car" | "automobile" | "vehicle" => 0,
            "doctor" | "physician" | "patient" => 1,
            "tires" | "wheels" => 2,
            "law" | "article" => 3,
            other => 4 + other.len() % 4,
        };
        vector[at] += 1.0;
    }
    vector
}

/// A fake embeddings endpoint on a free port: answers the toy vectors and
/// keeps every text it was sent.
async fn endpoint() -> (String, Arc<Mutex<Vec<String>>>) {
    endpoint_of("toy", 8).await
}

/// The same for a model of its own, whose vectors have `numbers` numbers.
async fn endpoint_of(model: &'static str, numbers: usize) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let kept = seen.clone();
    let app = Router::new().route(
        "/v1/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let kept = kept.clone();
            async move {
                assert_eq!(body["model"], model);
                let texts: Vec<String> = body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t.as_str().unwrap().to_owned())
                    .collect();
                kept.lock().unwrap().extend(texts.iter().cloned());
                let data: Vec<Value> = texts
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        let mut vector = toy_vector(text);
                        vector.resize(numbers, 0.0);
                        vector[numbers - 1] += 1.0;
                        json!({ "index": index, "embedding": vector })
                    })
                    .collect();
                axum::Json(json!({ "data": data }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/v1/embeddings"), seen)
}

fn provider(url: &str, namespaces: &[&str]) -> Arc<Provider> {
    EmbeddingsConfig {
        url: Some(url.into()),
        model: Some("toy".into()),
        namespaces: namespaces.iter().map(|n| (*n).to_owned()).collect(),
        text_prefix: Some("passage: ".into()),
        query_prefix: Some("query: ".into()),
        ..EmbeddingsConfig::default()
    }
    .provider()
    .unwrap()
    .unwrap()
}

async fn call(app: &Router, method: &str, uri: &str, body: Value) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!(status.is_success(), "{method} {uri}: {status} {value}");
    value
}

async fn pass(state: &AppState, provider: &Arc<Provider>, ns: &str) -> usize {
    let (state, provider, ns) = (state.clone(), provider.clone(), ns.to_owned());
    tokio::task::spawn_blocking(move || embed_pass(&state, &provider, &ns))
        .await
        .unwrap()
        .unwrap()
}

async fn node(app: &Router, ns: &str, text: &str) -> String {
    call(
        app,
        "POST",
        &format!("/v1/{ns}/nodes"),
        json!({ "labels": ["Note"], "text": text }),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn ids(found: &Value) -> Vec<String> {
    found
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["node"]["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn texts_and_questions_are_embedded_by_the_endpoint() {
    let (url, seen) = endpoint().await;
    let provider = provider(&url, &["docs"]);
    let state = AppState::new(Arc::new(Grafeno::in_memory().unwrap()), None)
        .with_embeddings(Some(provider.clone()));
    let app = router(state.clone());

    let car = node(&app, "docs", "The automobile needs new tires").await;
    let doctor = node(&app, "docs", "The physician saw her today").await;
    node(&app, "other", "An automobile elsewhere").await;
    // The first pass gives every text without a vector one, a batch at a
    // time, with the text prefix; the next has nothing to do.
    assert_eq!(pass(&state, &provider, "docs").await, 2);
    assert!(
        seen.lock()
            .unwrap()
            .contains(&"passage: The automobile needs new tires".to_owned())
    );
    assert_eq!(pass(&state, &provider, "docs").await, 0);

    // A question shares no word with the text it finds.
    let found = call(
        &app,
        "POST",
        "/v1/docs/recall",
        json!({ "text": "car", "limit": 1 }),
    )
    .await;
    assert_eq!(ids(&found), vec![car.clone()]);
    assert!(seen.lock().unwrap().contains(&"query: car".to_owned()));
    // Words alone find nothing.
    let found = call(
        &app,
        "POST",
        "/v1/docs/recall",
        json!({ "text": "car", "mode": "text" }),
    )
    .await;
    assert!(ids(&found).is_empty());
    // The same through the memory tools and context.
    let found = call(
        &app,
        "POST",
        "/v1/docs/tools/recall",
        json!({ "query": "doctor", "limit": 1 }),
    )
    .await;
    assert!(found.to_string().contains(&doctor), "{found}");
    let context = call(
        &app,
        "POST",
        "/v1/docs/context",
        json!({ "text": "vehicle" }),
    )
    .await;
    assert!(context["rendered"].as_str().unwrap().contains("automobile"));
    // And hybrid search.
    let found = call(
        &app,
        "POST",
        "/v1/docs/search",
        json!({ "text": "wheels", "mode": "hybrid", "limit": 1 }),
    )
    .await;
    assert_eq!(found[0]["node"], car.as_str(), "{found}");

    // A changed text is embedded again; one written with its own vector
    // is not.
    call(
        &app,
        "PATCH",
        &format!("/v1/docs/nodes/{doctor}"),
        json!({ "text": "A law and its article" }),
    )
    .await;
    call(
        &app,
        "POST",
        "/v1/docs/nodes",
        json!({ "labels": ["Note"], "text": "own vector", "embedding": [0, 0, 0, 0, 1, 0, 0, 0] }),
    )
    .await;
    assert_eq!(pass(&state, &provider, "docs").await, 1);
    let found = call(
        &app,
        "POST",
        "/v1/docs/recall",
        json!({ "text": "article", "limit": 1 }),
    )
    .await;
    assert_eq!(ids(&found), vec![doctor]);
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("own vector"))
    );

    // A namespace it does not cover: no vectors, no questions sent.
    let before = seen.lock().unwrap().len();
    call(&app, "POST", "/v1/other/recall", json!({ "text": "car" })).await;
    assert_eq!(seen.lock().unwrap().len(), before);
    let stats = call(&app, "GET", "/v1/other/stats", Value::Null).await;
    assert_eq!(stats["vectors"], 0, "{stats}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_endpoint_leaves_the_words() {
    // Nothing listens on this port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
    drop(listener);
    let provider = provider(&url, &["*"]);
    let state = AppState::new(Arc::new(Grafeno::in_memory().unwrap()), None)
        .with_embeddings(Some(provider.clone()));
    let app = router(state.clone());
    let car = node(&app, "docs", "The automobile needs new tires").await;
    let found = call(
        &app,
        "POST",
        "/v1/docs/recall",
        json!({ "text": "automobile" }),
    )
    .await;
    assert_eq!(ids(&found), vec![car]);
    assert_eq!(provider.query_status().failed, 1);
    // The texts wait for the endpoint: the pass fails and keeps them.
    let (state2, provider2) = (state.clone(), provider.clone());
    let outcome = tokio::task::spawn_blocking(move || embed_pass(&state2, &provider2, "docs"))
        .await
        .unwrap();
    assert!(outcome.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_namespace_is_embedded_by_the_provider_that_names_it() {
    let (general_url, general_seen) = endpoint().await;
    let (law_url, law_seen) = endpoint_of("legal", 6).await;
    let config = EmbeddingsConfig {
        url: Some(general_url),
        model: Some("toy".into()),
        namespaces: vec!["*".into()],
        providers: BTreeMap::from([(
            "law".to_owned(),
            EmbeddingsConfig {
                url: Some(law_url),
                model: Some("legal".into()),
                namespaces: vec!["laws".into()],
                query_prefix: Some("question: ".into()),
                ..EmbeddingsConfig::default()
            },
        )]),
        ..EmbeddingsConfig::default()
    };
    let set = config.build().unwrap().unwrap();
    let general = set.named("default").unwrap().clone();
    let law = set.named("law").unwrap().clone();
    assert!(Arc::ptr_eq(set.for_namespace("laws").unwrap(), &law));
    assert!(Arc::ptr_eq(set.for_namespace("docs").unwrap(), &general));
    let state = AppState::new(Arc::new(Grafeno::in_memory().unwrap()), None)
        .with_embedding_providers(Some(set));
    let app = router(state.clone());

    let article = node(&app, "laws", "The law and its article").await;
    let car = node(&app, "docs", "The automobile needs new tires").await;
    assert_eq!(pass(&state, &law, "laws").await, 1);
    assert_eq!(pass(&state, &general, "docs").await, 1);
    // Each namespace holds the vectors of its own model.
    let laws = call(&app, "GET", "/v1/laws/stats", Value::Null).await;
    let docs = call(&app, "GET", "/v1/docs/stats", Value::Null).await;
    assert_eq!(laws["vector_dimension"], 6, "{laws}");
    assert_eq!(docs["vector_dimension"], 8, "{docs}");

    // A question goes to the namespace's provider, and only to it.
    let (general_before, law_before) = (
        general_seen.lock().unwrap().len(),
        law_seen.lock().unwrap().len(),
    );
    let found = call(
        &app,
        "POST",
        "/v1/laws/recall",
        json!({ "text": "law", "limit": 1 }),
    )
    .await;
    assert_eq!(ids(&found), vec![article]);
    assert!(
        law_seen
            .lock()
            .unwrap()
            .contains(&"question: law".to_owned())
    );
    assert_eq!(general_seen.lock().unwrap().len(), general_before);
    let found = call(
        &app,
        "POST",
        "/v1/docs/recall",
        json!({ "text": "vehicle", "limit": 1 }),
    )
    .await;
    assert_eq!(ids(&found), vec![car]);
    assert_eq!(law_seen.lock().unwrap().len(), law_before + 1);

    // Both show in the background status.
    let status = call(&app, "GET", "/v1/background", Value::Null).await;
    let names: Vec<&str> = status["embedding_providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["provider"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["default", "law"]);
    assert_eq!(status["embeddings"]["provider"]["name"], "default");
}

#[test]
fn two_providers_for_one_namespace_are_refused() {
    let one = |namespaces: &[&str]| EmbeddingsConfig {
        url: Some("http://127.0.0.1:1/v1/embeddings".into()),
        namespaces: namespaces.iter().map(|n| (*n).to_owned()).collect(),
        ..EmbeddingsConfig::default()
    };
    let both = EmbeddingsConfig {
        providers: BTreeMap::from([("b".to_owned(), one(&["laws"]))]),
        ..one(&["laws"])
    };
    assert!(both.build().unwrap_err().contains("two providers"));
    let stars = EmbeddingsConfig {
        providers: BTreeMap::from([("b".to_owned(), one(&["*"]))]),
        ..one(&["*"])
    };
    assert!(stars.build().unwrap_err().contains("two providers"));
    let reserved = EmbeddingsConfig {
        providers: BTreeMap::from([("default".to_owned(), one(&["x"]))]),
        ..EmbeddingsConfig::default()
    };
    assert!(reserved.build().is_err());
    // Named providers alone, no [embeddings] url: fine.
    let named_only = EmbeddingsConfig {
        providers: BTreeMap::from([("b".to_owned(), one(&["laws"]))]),
        ..EmbeddingsConfig::default()
    };
    let set = named_only.build().unwrap().unwrap();
    assert!(set.for_namespace("docs").is_none());
    assert_eq!(set.for_namespace("laws").unwrap().name(), "b");
}
