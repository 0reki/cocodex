mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use cocodex_proxy::auth::portal::{PortalTokenKind, issue_portal_token};
use cocodex_proxy::db::logs::LogFilters;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

const PNG_BYTES: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
];
const JPEG_BYTES: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    headers: HeaderMap,
    body: Value,
}

#[derive(Clone, Default)]
struct MockUpstream {
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    refreshes: Arc<Mutex<usize>>,
}

async fn handle_upstream_image(State(state): State<MockUpstream>, req: Request<Body>) -> Response {
    let path = req.uri().path().to_string();
    let headers = req.headers().clone();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth == "Bearer stale-token" || auth == "Bearer always-bad" {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "expired", "code": "invalid_api_key" } })),
        )
            .into_response();
    }
    let bytes = req.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("gpt-image-2")
        .to_string();
    state.captured.lock().unwrap().push(CapturedRequest {
        path,
        headers,
        body,
    });
    (
        StatusCode::OK,
        [
            ("content-type", "application/json"),
            ("x-codex-imagegen-request-id", "req-img-999"),
            ("chatgpt-account-id", "acct-upstream-secret"),
            ("set-cookie", "_cfuvid=upstream-cookie; Path=/"),
        ],
        serde_json::to_string(&json!({
            "created": 1778832973u64,
            "model": model,
            "background": "opaque",
            "data": [{ "b64_json": "iVBORw0KGgo=", "generation_id": "gen-1" }],
            "output_format": "png",
            "quality": "high",
            "size": "1024x1024",
            "usage": {
                "input_tokens": 1474,
                "input_tokens_details": { "image_tokens": 1457, "text_tokens": 17 },
                "output_tokens": 1372,
                "output_tokens_details": { "image_tokens": 1372, "text_tokens": 0 },
                "total_tokens": 2846
            }
        }))
        .unwrap(),
    )
        .into_response()
}

async fn handle_oauth_token(State(state): State<MockUpstream>, body: String) -> Response {
    *state.refreshes.lock().unwrap() += 1;
    let next = if body.contains("refresh-always-bad") {
        "always-bad"
    } else {
        "refreshed-token"
    };
    Json(json!({
        "access_token": next,
        "refresh_token": "refresh-next"
    }))
    .into_response()
}

async fn spawn_mock_upstream() -> (String, MockUpstream) {
    let state = MockUpstream::default();
    let app = Router::new()
        .route(
            "/backend-api/codex/images/generations",
            post(handle_upstream_image),
        )
        .route(
            "/backend-api/codex/images/edits",
            post(handle_upstream_image),
        )
        .route("/oauth/token", post(handle_oauth_token))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, state)
}

#[tokio::test]
async fn image_api_auth_boundaries() {
    common::pin_codex_version();
    let db = common::test_db().await;
    let (origin, _) = spawn_mock_upstream().await;
    let (app, _) = cocodex_proxy::build(common::config(db.settings(), &origin), None);

    // 1. Missing bearer token -> 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Portal token (not Codex token) -> 401.
    let user = db.create_user("portal-only").await;
    let portal = issue_portal_token(
        common::TEST_SECRET.as_bytes(),
        &user,
        PortalTokenKind::Access,
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("authorization", format!("Bearer {}", portal.token))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Valid Codex token, unassigned upstream account -> 403.
    let bearer = db.client_bearer(&user).await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("authorization", &bearer)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 4. Unknown API key -> 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("authorization", "Bearer sk-cocodex-unknown")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn image_generations_and_edits_impersonate_codex_and_log_without_billing() {
    common::pin_codex_version();
    let db = common::test_db().await;
    let (origin, upstream) = spawn_mock_upstream().await;
    let user = db.create_user("artist").await;
    db.insert_account("up@example.com", "acct-img", "linux", "up-token")
        .await;
    db.assign(&user, "acct-img").await;

    // Even with exhausted weekly quota and image_gen_limit = 0, /v1/images/* is unrestricted.
    sqlx::query(
        "UPDATE portal_users SET quota_overrides = '{\"imageGenLimit\": 0}'::jsonb WHERE id = $1::uuid",
    )
    .bind(&user)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO upstream_account_quota_windows (account_id, reset_at, used_percent) VALUES ('acct-img', $1, 100)",
    )
    .bind(cocodex_proxy::auth::jwt::now_secs() as i64 + 3600)
    .execute(&db.pool)
    .await
    .unwrap();

    let bearer = db.client_bearer(&user).await;
    let (app, runtime) = cocodex_proxy::build(common::config(db.settings(), &origin), None);

    // 1. JSON generation with non-Codex SDK User-Agent and gpt-image-2.6-flare.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("authorization", &bearer)
                .header("user-agent", "OpenAI/Python 1.99.0")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-image-2.6-flare",
                        "prompt": "a neon fox",
                        "size": "1024x1024",
                        "quality": "high"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("x-codex-imagegen-request-id").unwrap(),
        "req-img-999"
    );
    assert!(resp.headers().get("chatgpt-account-id").is_none());
    assert!(resp.headers().get("set-cookie").is_none());

    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["data"][0]["b64_json"], "iVBORw0KGgo=");

    {
        let captured = upstream.captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let req = &captured[0];
        assert_eq!(req.path, "/backend-api/codex/images/generations");
        assert_eq!(req.headers["authorization"], "Bearer up-token");
        assert_eq!(req.headers["chatgpt-account-id"], "acct-img");
        assert_eq!(req.headers["originator"], "codex-tui");
        let ua = req.headers["user-agent"].to_str().unwrap();
        assert!(
            ua.starts_with("codex-tui/0.154.0 (Debian 13.0.0; x86_64)"),
            "{ua}"
        );
        let turn_id = req.headers["x-codex-image-turn-id"].to_str().unwrap();
        let meta: Value =
            serde_json::from_str(req.headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        assert_eq!(meta["turn_id"], turn_id);
        assert_eq!(meta["sandbox"], "seccomp");
        assert!(
            meta["installation_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(req.body["model"], "gpt-image-2.6-flare");
        assert_eq!(req.body["prompt"], "a neon fox");
    }

    // 2. Multipart edit (OpenAI SDK format) -> converted to Codex JSON and routed to edits.
    let boundary = "----OpenAISdkBoundary";
    let mut mp = Vec::new();
    let add = |buf: &mut Vec<u8>, h: &str, d: &[u8]| {
        buf.extend_from_slice(format!("--{boundary}\r\n{h}\r\n\r\n").as_bytes());
        buf.extend_from_slice(d);
        buf.extend_from_slice(b"\r\n");
    };
    add(
        &mut mp,
        "Content-Disposition: form-data; name=\"model\"",
        b"gpt-image-2.6-sunburst",
    );
    add(
        &mut mp,
        "Content-Disposition: form-data; name=\"prompt\"",
        b"make it watercolor",
    );
    add(&mut mp, "Content-Disposition: form-data; name=\"n\"", b"1");
    add(
        &mut mp,
        "Content-Disposition: form-data; name=\"image[]\"; filename=\"a.png\"\r\nContent-Type: image/png",
        PNG_BYTES,
    );
    add(
        &mut mp,
        "Content-Disposition: form-data; name=\"image[]\"; filename=\"b.jpg\"",
        JPEG_BYTES,
    );
    mp.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/edits")
                .header("authorization", &bearer)
                .header("user-agent", "curl/8.7.1")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(mp))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    {
        let captured = upstream.captured.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let req = &captured[1];
        assert_eq!(req.path, "/backend-api/codex/images/edits");
        // Subsequent call reuses the Cloudflare cookie stored from the first call.
        assert_eq!(req.headers["cookie"], "_cfuvid=upstream-cookie");
        assert_eq!(req.body["model"], "gpt-image-2.6-sunburst");
        assert_eq!(req.body["prompt"], "make it watercolor");
        assert_eq!(req.body["n"], 1);
        assert_eq!(
            req.body["images"],
            json!([
                { "image_url": format!("data:image/png;base64,{}", BASE64_STANDARD.encode(PNG_BYTES)) },
                { "image_url": format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(JPEG_BYTES)) },
            ])
        );
    }

    // 3. Flush logs and verify both calls were logged with usage and NULL cost (unbilled).
    let ready = runtime.ready().await.unwrap();
    ready.settlements.flush_now().await.unwrap();
    let page = cocodex_proxy::db::logs::list(&db.pool, Some(&user), 10, "", &LogFilters::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.items.len(), 2);

    let edit_log = &page.items[0];
    assert_eq!(edit_log["path"], "/v1/images/edits");
    assert_eq!(edit_log["modelId"], "gpt-image-2.6-sunburst");
    assert_eq!(edit_log["statusCode"], 200);
    assert_eq!(edit_log["isFinal"], true);
    assert_eq!(edit_log["totalTokens"], 2846);
    assert_eq!(edit_log["tokensInfo"]["output_image_tokens"], 1372);
    assert!(edit_log["cost"].is_null());

    let gen_log = &page.items[1];
    assert_eq!(gen_log["path"], "/v1/images/generations");
    assert_eq!(gen_log["modelId"], "gpt-image-2.6-flare");
    assert!(gen_log["cost"].is_null());

    // No quota usage or credit charges recorded.
    let quota_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM upstream_account_quota_settlements")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(quota_rows, 0);

    // 4. An API key works here too and is recorded on the log.
    let Ok((key, secret)) = cocodex_proxy::db::api_keys::create(&db.pool, &user, "ci").await else {
        panic!("could not create an API key");
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt":"a keyed fox"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        upstream.captured.lock().unwrap()[2].headers["authorization"],
        "Bearer up-token"
    );
    ready.settlements.flush_now().await.unwrap();
    let page = cocodex_proxy::db::logs::list(&db.pool, Some(&user), 10, "", &LogFilters::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.items.len(), 3);
    assert_eq!(page.items[0]["keyId"], key.id.as_str());
    assert!(page.items[1]["keyId"].is_null());
}

#[tokio::test]
async fn image_api_refreshes_on_upstream_401_and_returns_502_if_still_rejected() {
    common::pin_codex_version();
    let db = common::test_db().await;
    let (origin, upstream) = spawn_mock_upstream().await;
    let user = db.create_user("retry-user").await;
    db.insert_account("stale@example.com", "acct-stale", "linux", "stale-token")
        .await;
    db.assign(&user, "acct-stale").await;
    let bearer = db.client_bearer(&user).await;

    let user2 = db.create_user("bad-up").await;
    db.insert_account("bad@example.com", "acct-bad", "windows", "always-bad")
        .await;
    db.assign(&user2, "acct-bad").await;
    let bearer2 = db.client_bearer(&user2).await;

    let (app, runtime) = cocodex_proxy::build(common::config(db.settings(), &origin), None);

    // 1. Stale token -> refresh -> retry succeeds.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("authorization", &bearer)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt":"retry me"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(*upstream.refreshes.lock().unwrap(), 1);
    assert_eq!(
        upstream.captured.lock().unwrap()[0].headers["authorization"],
        "Bearer refreshed-token"
    );

    // 2. Account whose refresh still fails with 401 -> 502 upstream_unauthorized (not 401).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("authorization", &bearer2)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt":"fail"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["error"]["code"], "upstream_unauthorized");

    runtime
        .ready()
        .await
        .unwrap()
        .settlements
        .flush_now()
        .await
        .unwrap();
    let page =
        cocodex_proxy::db::logs::list(&db.pool, Some(&user2), 10, "", &LogFilters::default())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0]["statusCode"], 502);
    assert_eq!(page.items[0]["errorCode"], "upstream_unauthorized");
}
