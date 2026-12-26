#![allow(clippy::unwrap_used)]
//! Recall options over HTTP: the lanes to run, the phrases a passage must
//! hold or must not, how diverse the answer is and where it may stop.
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use scone::serve::{Role, ServeConfig, SpaceKey, router};
use scone_core::Engine;
use scone_core::embed::HashEmbedder;
use serde_json::{Value, json};
use tower::ServiceExt;

const MATCHING: [&str; 3] = [
    "The crane survey found rust on the jib today",
    "The crane survey found grease missing on the jib today",
    "The crane survey found the jib bolts loose.",
];
const UNRELATED: [&str; 4] = [
    "Lunch was soup and bread.",
    "The harbour board meets on Tuesday.",
    "Invoices go to the second floor.",
    "Parking moved to the east lot.",
];

async fn app_with(notes: &[&str]) -> (tempfile::TempDir, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), Box::new(HashEmbedder::new(64))).unwrap();
    let app = router(
        engine,
        ServeConfig {
            keys: vec![SpaceKey {
                key: "sk-alice".into(),
                space: "alice".into(),
                role: Role::Full,
            }],
        },
    );
    for note in notes {
        let (status, _) = call(&app, "POST", "/v1/episodes", Some(json!({"content": note}))).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    (dir, app)
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer sk-alice");
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

fn texts(body: &Value) -> Vec<String> {
    let mut found: Vec<String> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap().to_owned())
        .collect();
    found.sort_unstable();
    found
}

#[tokio::test]
async fn the_lanes_are_asked_for_and_reported() {
    let notes: Vec<&str> = MATCHING.iter().chain(&UNRELATED).copied().collect();
    let (_dir, app) = app_with(&notes).await;
    let (status, both) = call(&app, "GET", "/v1/recall?q=crane%20survey%20jib", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(both["lanes"], json!(["vector", "text"]));
    let (status, text) = call(
        &app,
        "GET",
        "/v1/recall?q=crane%20survey%20jib&lanes=text",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text["lanes"], json!(["text"]));
    let mut expected: Vec<String> = MATCHING.iter().map(|s| s.to_string()).collect();
    expected.sort_unstable();
    assert_eq!(texts(&text), expected);
    let (status, refused) = call(&app, "GET", "/v1/recall?q=crane&lanes=graph", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("no lane named graph")
    );
    let (_, events) = call(&app, "GET", "/v1/events?kind=recall&limit=1", None).await;
    assert_eq!(events["events"][0]["payload"]["lanes"], json!(["text"]));
}

#[tokio::test]
async fn phrases_repeat_one_per_parameter() {
    let notes: Vec<&str> = MATCHING.iter().chain(&UNRELATED).copied().collect();
    let (_dir, app) = app_with(&notes).await;
    let (status, body) = call(
        &app,
        "GET",
        "/v1/recall?q=crane%20survey&require=crane%20survey&require=JIB&exclude=rust",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut expected = vec![MATCHING[1].to_owned(), MATCHING[2].to_owned()];
    expected.sort_unstable();
    assert_eq!(texts(&body), expected);
    assert_eq!(body["phrases"]["required"], json!(["crane survey", "JIB"]));
    assert_eq!(body["phrases"]["dropped_excluded"], 1);
    let (_, plain) = call(&app, "GET", "/v1/recall?q=crane%20survey", None).await;
    assert!(plain.get("phrases").is_none());
    let (status, refused) = call(
        &app,
        "GET",
        "/v1/recall?q=crane&require=jib&exclude=Jib",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("both required and excluded")
    );
}

#[tokio::test]
async fn diversity_is_asked_for_and_reported() {
    let notes: Vec<&str> = MATCHING.iter().chain(&UNRELATED).copied().collect();
    let (_dir, app) = app_with(&notes).await;
    let (status, body) = call(
        &app,
        "GET",
        "/v1/recall?q=crane%20survey&limit=2&diversity=0.7",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["diversity"]["weight"], 0.7);
    assert_eq!(body["diversity"]["vectors"], "index");
    let (_, plain) = call(&app, "GET", "/v1/recall?q=crane%20survey&limit=2", None).await;
    assert!(plain.get("diversity").is_none());
    let (status, refused) = call(&app, "GET", "/v1/recall?q=crane&diversity=2", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused["error"].as_str().unwrap().contains("from 0 to 1"));
    let (status, _) = call(&app, "GET", "/v1/recall?q=crane&rerank=false", None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_cut_is_asked_for_over_http() {
    let notes: Vec<&str> = MATCHING.iter().chain(&UNRELATED).copied().collect();
    let (_dir, app) = app_with(&notes).await;
    let base = "/v1/recall?q=crane%20survey%20jib&limit=5&lanes=vector";
    let (status, made) = call(&app, "GET", &format!("{base}&cutoff=true"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(made["cutoff"]["dropped"], 2);
    let mut expected: Vec<String> = MATCHING.iter().map(|s| s.to_string()).collect();
    expected.sort_unstable();
    assert_eq!(texts(&made), expected);
    let threshold = made["cutoff"]["threshold"].as_f64().unwrap();
    assert!(
        made["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["similarity"].as_f64().unwrap() >= threshold)
    );
    let (_, plain) = call(&app, "GET", base, None).await;
    assert!(plain.get("cutoff").is_none());
    assert_eq!(plain["items"].as_array().unwrap().len(), 5);
    let (status, _) = call(&app, "GET", "/v1/recall?q=crane&cutoff=true", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn session_turns_bring_what_was_said_either_side() {
    let (_dir, app) = app_with(&UNRELATED).await;
    let talk = [
        "Which month suits you?",
        "The zeppelin hangar opens in June.",
        "June it is, then.",
    ];
    for turn in talk {
        let body = json!({
            "content": turn, "kind": "conversation", "metadata": {"session_id": "s1"}
        });
        let (status, _) = call(&app, "POST", "/v1/episodes", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let base = "/v1/recall?q=zeppelin%20hangar&limit=1&lanes=text";
    let (_, alone) = call(&app, "GET", base, None).await;
    assert_eq!(texts(&alone), [talk[1]]);
    assert!(alone.get("session_turns").is_none());

    let (status, beside) = call(&app, "GET", &format!("{base}&session_turns=1"), None).await;
    assert_eq!(status, StatusCode::OK);
    let shown: Vec<&str> = beside["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert_eq!(shown, [talk[1], talk[0], talk[2]]);
    assert_eq!(beside["session_turns"]["added"], 2);
    let (_, events) = call(&app, "GET", "/v1/events?kind=recall&limit=1", None).await;
    assert_eq!(
        events["events"][0]["payload"]["session_turns"],
        beside["session_turns"]
    );

    let (status, refused) = call(&app, "GET", &format!("{base}&session_turns=5"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused["error"].as_str().unwrap().contains("session_turns"));
}
