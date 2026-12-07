mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use cocodex_proxy::auth::portal::{PortalTokenKind, issue_portal_token};
use cocodex_proxy::db::logs::LogFilters;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct MockUpstream {
    captured: Arc<Mutex<Vec<(String, HeaderMap, Value)>>>,
}

const SSE: &str = concat!(
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
    "event: codex.rate_limits\ndata: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"primary\":{\"used_percent\":12}}}\n\n",
    "event: response.metadata\ndata: {\"type\":\"response.metadata\",\"headers\":{\"x-codex-turn-state\":\"opaque-state\"}}\n\n",
    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hello\"}\n\n",
    "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello\"}]}}\n\n",
    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1000,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens\":100,\"output_tokens_details\":{\"reasoning_tokens\":0},\"total_tokens\":1100}}}\n\n",
);

async fn handle_responses(State(state): State<MockUpstream>, req: Request<Body>) -> Response {
    let headers = req.headers().clone();
    let bytes = req.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    // Upstream does not always label the stream (seen in production).
    let unlabelled = body["model"] == "gpt-6-luna";
    state
        .captured
        .lock()
        .unwrap()
        .push(("/backend-api/codex/responses".into(), headers, body));
    if unlabelled {
        let mut response = Response::new(Body::from(SSE));
        response
            .headers_mut()
            .insert("x-codex-turn-state", "opaque-state".parse().unwrap());
        return response;
    }
    (
        StatusCode::OK,
        [
            ("content-type", "text/event-stream"),
            ("x-codex-turn-state", "opaque-state"),
            ("openai-model", "gpt-5.4"),
        ],
        SSE,
    )
        .into_response()
}

async fn handle_models(State(state): State<MockUpstream>, req: Request<Body>) -> Response {
    state.captured.lock().unwrap().push((
        format!("{}?{}", req.uri().path(), req.uri().query().unwrap_or("")),
        req.headers().clone(),
        Value::Null,
    ));
    axum::Json(json!({
        "models": [
            { "slug": "gpt-5.4", "visibility": "list" },
            { "slug": "internal", "visibility": "hide" },
            { "slug": "gpt-5.4-mini", "visibility": "list" }
        ]
    }))
    .into_response()
}

async fn spawn_mock_upstream() -> (String, MockUpstream) {
    let state = MockUpstream::default();
    let app = Router::new()
        .route("/backend-api/codex/responses", post(handle_responses))
        .route("/backend-api/codex/models", get(handle_models))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, state)
}

fn post_responses(bearer: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/responses")
        .header("authorization", bearer)
        .header("user-agent", "OpenAI/Python 1.99.0")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn read(resp: Response) -> Vec<u8> {
    resp.into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

#[tokio::test]
async fn requires_a_gateway_token() {
    let db = common::test_db().await;
    let (origin, upstream) = spawn_mock_upstream().await;
    let (app, _) = cocodex_proxy::build(common::config(db.settings(), &origin), None);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"model":"gpt-5.4","input":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&read(resp).await).unwrap();
    assert_eq!(body["error"]["code"], "invalid_token");
    assert!(upstream.captured.lock().unwrap().is_empty());
}

#[tokio::test]
async fn standard_client_gets_a_billed_codex_turn() {
    common::pin_codex_version();
    let db = common::test_db().await;
    let (origin, upstream) = spawn_mock_upstream().await;
    let user = db.create_user("sdk-user").await;
    // A non-Codex caller is always served by the Linux login, even when
    // the Windows one was used more recently.
    db.insert_account("up@example.com", "acct-api", "linux", "up-token")
        .await;
    db.insert_account("win@example.com", "acct-api", "windows", "win-token")
        .await;
    db.assign(&user, "acct-api").await;
    let bearer = db.client_bearer(&user).await;
    let (app, runtime) = cocodex_proxy::build(common::config(db.settings(), &origin), None);

    // 1. Non-streaming (the API default): one JSON response object.
    let resp = app
        .clone()
        .oneshot(post_responses(
            &bearer,
            json!({
                "model": "gpt-5.4",
                "input": "Say hello",
                "temperature": 0.3,
                "max_output_tokens": 64,
                "service_tier": "priority",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "application/json");
    assert!(resp.headers().get("x-codex-turn-state").is_none());
    let body: Value = serde_json::from_slice(&read(resp).await).unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "Hello");
    assert_eq!(body["usage"]["total_tokens"], 1100);

    {
        let captured = upstream.captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let (_, headers, sent) = &captured[0];
        assert_eq!(headers["authorization"], "Bearer up-token");
        assert_eq!(headers["chatgpt-account-id"], "acct-api");
        assert_eq!(headers["originator"], "codex-tui");
        assert_eq!(headers["version"], "0.154.0");
        assert_eq!(headers["accept"], "text/event-stream");
        assert_eq!(
            headers["x-codex-routing-hint"],
            "model=gpt-5.4;tier=priority"
        );
        let ua = headers["user-agent"].to_str().unwrap();
        assert!(
            ua.starts_with("codex-tui/0.154.0 (Debian 13.0.0; x86_64)"),
            "{ua}"
        );
        let meta: Value =
            serde_json::from_str(headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        assert_eq!(meta["sandbox"], "seccomp");
        assert!(
            meta["installation_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        assert_eq!(sent["stream"], true);
        assert_eq!(sent["store"], false);
        assert_eq!(sent["instructions"], "");
        assert!(sent.get("temperature").is_none());
        assert!(sent.get("max_output_tokens").is_none());
        assert_eq!(sent["input"][0]["content"][0]["text"], "Say hello");
    }

    // 2. Streaming: the events as upstream sent them, without Codex's own.
    let resp = app
        .clone()
        .oneshot(post_responses(
            &bearer,
            json!({ "model": "gpt-5.4", "input": "Say hello", "stream": true }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("text/event-stream")
    );
    let text = String::from_utf8(read(resp).await).unwrap();
    assert!(text.contains("response.output_text.delta"));
    assert!(text.contains("response.completed"));
    assert!(!text.contains("codex.rate_limits"), "{text}");
    assert!(!text.contains("response.metadata"), "{text}");
    assert!(!text.contains("opaque-state"), "{text}");
    {
        // Neither named a prompt_cache_key: both got the same one, so the
        // second can read what the first cached.
        let captured = upstream.captured.lock().unwrap();
        let key = captured[0].2["prompt_cache_key"].as_str().unwrap();
        assert_eq!(captured[1].2["prompt_cache_key"], key);
        assert_eq!(captured[0].1["session-id"], key);
        assert_eq!(captured[1].1["session-id"], key);
    }

    // 3. Both turns are logged and billed like Codex turns.
    // Settlement is queued once each body is dropped, from a spawned task.
    let ready = runtime.ready().await.unwrap();
    let mut page = None;
    for _ in 0..50 {
        ready.settlements.flush_now().await.unwrap();
        let listed =
            cocodex_proxy::db::logs::list(&db.pool, Some(&user), 10, "", &LogFilters::default())
                .await
                .unwrap()
                .unwrap();
        if listed.items.len() == 2 {
            page = Some(listed);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let page = page.expect("both turns logged");
    // The log shows which cache key each turn used, by fingerprint only.
    let key = upstream.captured.lock().unwrap()[0].2["prompt_cache_key"]
        .as_str()
        .unwrap()
        .to_string();
    for item in &page.items {
        assert_eq!(item["cacheKeySource"], "gateway");
        assert_eq!(item["cacheKey"], page.items[0]["cacheKey"]);
        assert_eq!(item["cacheKey"].as_str().unwrap().len(), 12);
        assert!(!item.to_string().contains(&key));
    }
    let fast = &page.items[1];
    assert_eq!(fast["path"], "/backend-api/codex/responses");
    assert_eq!(fast["modelId"], "gpt-5.4");
    assert_eq!(fast["statusCode"], 200);
    assert_eq!(fast["isFinal"], true);
    assert_eq!(fast["totalTokens"], 1100);
    let standard = page.items[0]["cost"].as_f64().unwrap();
    let priority = fast["cost"].as_f64().unwrap();
    assert!(standard > 0.0);
    assert!(
        (priority - standard * 2.0).abs() < 1e-9,
        "{priority} {standard}"
    );
}

#[tokio::test]
async fn lists_models_in_the_api_shape() {
    common::pin_codex_version();
    let db = common::test_db().await;
    let (origin, upstream) = spawn_mock_upstream().await;
    let user = db.create_user("lister").await;
    db.insert_account("up@example.com", "acct-models", "linux", "up-token")
        .await;
    db.assign(&user, "acct-models").await;
    let bearer = db.client_bearer(&user).await;
    let (app, _) = cocodex_proxy::build(common::config(db.settings(), &origin), None);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header("authorization", &bearer)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&read(resp).await).unwrap();
    assert_eq!(
        body,
        json!({
            "object": "list",
            "data": [
                { "id": "gpt-5.4", "object": "model", "created": 0, "owned_by": "openai" },
                { "id": "gpt-5.4-mini", "object": "model", "created": 0, "owned_by": "openai" },
            ]
        })
    );
    let captured = upstream.captured.lock().unwrap();
    assert_eq!(
        captured[0].0,
        "/backend-api/codex/models?client_version=0.154.0"
    );
    assert_eq!(captured[0].1["authorization"], "Bearer up-token");
}

async fn console(
    app: &Router,
    method: &str,
    uri: &str,
    portal: &str,
    body: Value,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {portal}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    (status, serde_json::from_slice(&read(resp).await).unwrap())
}

#[tokio::test]
async fn api_keys_stand_for_their_owner() {
    common::pin_codex_version();
    let db = common::test_db().await;
    let (origin, upstream) = spawn_mock_upstream().await;
    let user = db.create_user("key-owner").await;
    db.insert_account("up@example.com", "acct-key", "linux", "up-token")
        .await;
    db.assign(&user, "acct-key").await;
    let portal = issue_portal_token(
        common::TEST_SECRET.as_bytes(),
        &user,
        PortalTokenKind::Access,
    )
    .token;
    let (app, runtime) = cocodex_proxy::build(common::config(db.settings(), &origin), None);

    // 1. Create a key in the console; only its hint is listed afterwards.
    let (status, created) = console(
        &app,
        "POST",
        "/api/api-keys",
        &portal,
        json!({ "name": "laptop" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let secret = created["key"]["secret"].as_str().unwrap().to_string();
    let key_id = created["key"]["id"].as_str().unwrap().to_string();
    assert!(secret.starts_with("sk-cocodex-"));
    let (status, listed) = console(&app, "GET", "/api/api-keys", &portal, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["keys"].as_array().unwrap().len(), 1);
    assert_eq!(listed["keys"][0]["name"], "laptop");
    assert!(!listed.to_string().contains(&secret));

    // 2. The key works like the owner's Codex login, even when upstream
    //    leaves the stream unlabelled.
    let bearer = format!("Bearer {secret}");
    let resp = app
        .clone()
        .oneshot(post_responses(
            &bearer,
            json!({ "model": "gpt-6-luna", "input": "hi", "prompt_cache_key": "conv-42" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "application/json");
    let body: Value = serde_json::from_slice(&read(resp).await).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "Hello");
    {
        let captured = upstream.captured.lock().unwrap();
        let (_, headers, _) = captured.last().unwrap();
        assert_eq!(headers["authorization"], "Bearer up-token");
        assert_eq!(headers["chatgpt-account-id"], "acct-key");
    }
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header("authorization", &bearer)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 3. The turn is logged under the key.
    let ready = runtime.ready().await.unwrap();
    let mut logged = None;
    for _ in 0..50 {
        ready.settlements.flush_now().await.unwrap();
        let page =
            cocodex_proxy::db::logs::list(&db.pool, Some(&user), 10, "", &LogFilters::default())
                .await
                .unwrap()
                .unwrap();
        if let Some(item) = page.items.first() {
            logged = Some(item.clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let logged = logged.expect("the turn was logged");
    assert_eq!(logged["keyId"], key_id.as_str());
    // A key the client named is sent as is and logged as the client's.
    assert_eq!(logged["cacheKeySource"], "client");
    assert_eq!(
        logged["cacheKey"],
        cocodex_proxy::interceptor::observe::cache_key_fingerprint("conv-42")
    );
    assert!(logged["cost"].as_f64().is_some());

    // 4. Unknown and revoked keys are refused before anything goes upstream.
    let before = upstream.captured.lock().unwrap().len();
    let resp = app
        .clone()
        .oneshot(post_responses(
            "Bearer sk-cocodex-not-a-real-key",
            json!({ "model": "gpt-5.4", "input": "hi" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&read(resp).await).unwrap();
    assert_eq!(body["error"]["code"], "invalid_api_key");
    let (status, _) = console(
        &app,
        "DELETE",
        &format!("/api/api-keys/{key_id}"),
        &portal,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(post_responses(
            &bearer,
            json!({ "model": "gpt-5.4", "input": "hi" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(upstream.captured.lock().unwrap().len(), before);

    // 5. A disabled owner's keys stop working.
    let (_, created) = console(&app, "POST", "/api/api-keys", &portal, json!({})).await;
    let secret = created["key"]["secret"].as_str().unwrap().to_string();
    sqlx::query("UPDATE portal_users SET enabled = false WHERE id = $1::uuid")
        .bind(&user)
        .execute(&db.pool)
        .await
        .unwrap();
    // The owner check is cached briefly; a fresh gateway reads it now.
    let (app, _) = cocodex_proxy::build(common::config(db.settings(), &origin), None);
    let resp = app
        .oneshot(post_responses(
            &format!("Bearer {secret}"),
            json!({ "model": "gpt-5.4", "input": "hi" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(upstream.captured.lock().unwrap().len(), before);
}
