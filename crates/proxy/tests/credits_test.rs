mod common;

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{
        State,
        ws::{Message, WebSocketUpgrade},
    },
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{Duration, Utc};
use cocodex_proxy::{
    auth::portal::{PortalTokenKind, issue_portal_token},
    billing::usd::Usd,
    db::{self, settlements::Settlement},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower::ServiceExt;

const UA: &str = "codex_cli_rs/0.154.0 (Windows 10.0.22631; x86_64) WindowsTerminal";

fn usd(s: &str) -> Usd {
    Usd::parse(s).unwrap()
}

fn settlement(id: &str, owner: &str, amount: &str, at: chrono::DateTime<Utc>) -> Settlement {
    serde_json::from_value(json!({
        "settlementId": id, "ownerUserId": owner, "path": "/backend-api/codex/responses",
        "modelId": "gpt-6.1-sol", "cost": usd(amount).0.to_string(),
        "creditCharge": usd(amount).0.to_string(), "creditAdmittedAt": at.to_rfc3339(),
        "requestTime": db::iso(at), "statusCode": 200,
    }))
    .unwrap()
}

async fn available(db: &common::TestDb, owner: &str) -> Usd {
    db::credits::balance(&db.pool, owner)
        .await
        .unwrap()
        .unwrap()
        .available()
}

#[tokio::test]
async fn expiring_grants_debt_and_settlement_replay_are_accounted_exactly() {
    let db = common::test_db().await;
    let owner = db.create_user("alice").await;
    let other = db.create_user("bob").await;
    let soon = Utc::now() + Duration::days(1);
    let later = Utc::now() + Duration::days(2);
    let first = db::credits::grant(&db.pool, &owner, &owner, usd("1"), soon)
        .await
        .unwrap();
    let second = db::credits::grant(&db.pool, &owner, &owner, usd("2"), later)
        .await
        .unwrap();
    assert!(
        db::credits::admit(&db.pool, &other)
            .await
            .unwrap()
            .is_none()
    );
    let at = db::credits::admit(&db.pool, &owner).await.unwrap().unwrap();
    // The grant expires while a request runs. Admission, not flush time,
    // decides whether that request may use it.
    sqlx::query("UPDATE portal_user_credit_grants SET expires_at = $2 WHERE id = $1")
        .bind(first.id)
        .bind(at + Duration::milliseconds(1))
        .execute(&db.pool)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let s = settlement("first", &owner, "1.5", at);
    assert_eq!(
        db::settlements::flush(&db.pool, &[s.clone(), s.clone()])
            .await
            .unwrap()
            .accepted,
        vec!["first"]
    );
    assert!(
        db::settlements::flush(&db.pool, &[s])
            .await
            .unwrap()
            .accepted
            .is_empty()
    );
    let grants = db::credits::grants(&db.pool, &owner).await.unwrap();
    assert_eq!(
        usd(&grants.iter().find(|g| g.id == first.id).unwrap().remaining),
        Usd::ZERO
    );
    assert_eq!(
        usd(&grants.iter().find(|g| g.id == second.id).unwrap().remaining),
        usd("1.5")
    );
    assert_eq!(available(&db, &owner).await, usd("1.5"));

    // Already-started requests can cost more than the remaining balance.
    let at = db::credits::admit(&db.pool, &owner).await.unwrap().unwrap();
    db::settlements::flush(&db.pool, &[settlement("over", &owner, "2", at)])
        .await
        .unwrap();
    let balance = db::credits::balance(&db.pool, &owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(balance.available(), Usd::ZERO);
    assert_eq!(usd(&balance.debt), usd("0.5"));
    assert!(
        db::credits::admit(&db.pool, &owner)
            .await
            .unwrap()
            .is_none()
    );
    db::credits::grant(&db.pool, &owner, &owner, usd("0.25"), later)
        .await
        .unwrap();
    assert!(
        db::credits::admit(&db.pool, &owner)
            .await
            .unwrap()
            .is_none()
    );
    db::credits::grant(&db.pool, &owner, &owner, usd("1.25"), later)
        .await
        .unwrap();
    assert_eq!(available(&db, &owner).await, usd("1"));
    let at = db::credits::admit(&db.pool, &owner).await.unwrap().unwrap();
    db::settlements::flush(&db.pool, &[settlement("after-debt", &owner, "0.3", at)])
        .await
        .unwrap();
    let balance = db::credits::balance(&db.pool, &owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(balance.available(), usd("0.7"));
    assert_eq!(usd(&balance.debt), Usd::ZERO);

    // Expired remaining funds cannot pay for a new turn.
    sqlx::query("UPDATE portal_user_credit_grants SET expires_at = now() - interval '1 second'")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(
        db::credits::admit(&db.pool, &owner)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn concurrent_flushes_and_failures_do_not_lose_or_duplicate_debits() {
    let db = common::test_db().await;
    let owner = db.create_user("alice").await;
    db::credits::grant(
        &db.pool,
        &owner,
        &owner,
        usd("10"),
        Utc::now() + Duration::days(1),
    )
    .await
    .unwrap();
    let at = db::credits::admit(&db.pool, &owner).await.unwrap().unwrap();
    let a = vec![settlement("a", &owner, "2", at)];
    let b = vec![settlement("b", &owner, "3", at)];
    let (a_result, b_result) = tokio::join!(
        db::settlements::flush(&db.pool, &a),
        db::settlements::flush(&db.pool, &b)
    );
    a_result.unwrap();
    b_result.unwrap();
    assert_eq!(available(&db, &owner).await, usd("5"));
    let mut invalid = settlement("rollback", &owner, "1", at);
    invalid.credit_admitted_at = Some("invalid timestamp".into());
    assert!(db::settlements::flush(&db.pool, &[invalid]).await.is_err());
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_response_logs WHERE settlement_id = 'rollback'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(available(&db, &owner).await, usd("5"));
    db::settlements::flush(&db.pool, &[settlement("rollback", &owner, "1", at)])
        .await
        .unwrap();
    assert_eq!(available(&db, &owner).await, usd("4"));
}

async fn call(
    app: &Router,
    bearer: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", bearer)
                .header("user-agent", UA)
                .header("content-type", "application/json")
                .header("x-codex-routing-hint", "model=gpt-6.1-sol;tier=priority")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[derive(Clone)]
struct Upstream {
    used: Arc<AtomicU64>,
    reset: Arc<AtomicU64>,
}

fn completed() -> Value {
    json!({ "type": "response.completed", "response": {
        "model": "gpt-6.1-sol", "service_tier": "default",
        "usage": { "input_tokens": 1000, "output_tokens": 500, "total_tokens": 1500 }
    }})
}

async fn ws_turns(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(|mut socket| async move {
        while let Some(Ok(Message::Text(_))) = socket.recv().await {
            if socket
                .send(Message::Text(completed().to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    })
}

async fn upstream() -> (String, Upstream) {
    let up = Upstream {
        used: Arc::new(AtomicU64::new(100)),
        reset: Arc::new(AtomicU64::new(
            cocodex_proxy::auth::jwt::now_secs() + 604800,
        )),
    };
    let app = Router::new()
        .route(
            "/backend-api/codex/responses",
            get(ws_turns).post(|| async {
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {}\n\n", completed()),
                )
            }),
        )
        .route(
            "/backend-api/wham/usage",
            get(|State(up): State<Upstream>| async move {
                Json(json!({ "rate_limit": { "secondary_window": {
                    "used_percent": up.used.load(Ordering::SeqCst), "limit_window_seconds": 604800,
                    "reset_at": up.reset.load(Ordering::SeqCst)
                }}}))
                .into_response()
            }),
        )
        .with_state(up.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, up)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_http_and_websocket_use_credit_then_resume_included_usage() {
    common::pin_codex_version();
    let db = common::test_db().await;
    let admin = db.create_user("root").await;
    sqlx::query("UPDATE portal_users SET role = 'admin' WHERE id = $1::uuid")
        .bind(&admin)
        .execute(&db.pool)
        .await
        .unwrap();
    let owner = db.create_user("alice").await;
    db.insert_account("win@x", "acct-1", "windows", "token")
        .await;
    db.assign(&owner, "acct-1").await;
    let admin_token = format!(
        "Bearer {}",
        issue_portal_token(
            common::TEST_SECRET.as_bytes(),
            &admin,
            PortalTokenKind::Access
        )
        .token
    );
    let user_token = format!(
        "Bearer {}",
        issue_portal_token(
            common::TEST_SECRET.as_bytes(),
            &owner,
            PortalTokenKind::Access
        )
        .token
    );
    let client = db.client_bearer(&owner).await;
    let (origin, up) = upstream().await;
    let (app, runtime) = cocodex_proxy::build(common::config(db.settings(), &origin), None);
    let ready = runtime.ready().await.unwrap();
    ready.quota.sync("acct-1").await.unwrap();
    let (status, _) = call(
        &app,
        &client,
        "POST",
        "/backend-api/codex/responses",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let path = format!("/api/users/{owner}/credits");
    let grant = json!({ "amount": "0.028", "expiresAt": db::iso(Utc::now() + Duration::days(1)) });
    assert_eq!(
        call(&app, &user_token, "POST", &path, grant.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for amount in [
        json!(0),
        json!(-1),
        json!("1e-2147483648"),
        json!("1000000000000"),
    ] {
        let mut bad = grant.clone();
        bad["amount"] = amount;
        assert_eq!(
            call(&app, &admin_token, "POST", &path, bad).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut expired = grant.clone();
    expired["expiresAt"] = json!("2020-01-01T00:00:00Z");
    assert_eq!(
        call(&app, &admin_token, "POST", &path, expired).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, &admin_token, "POST", &path, grant).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            &client,
            "POST",
            "/backend-api/codex/responses",
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    // Read flushes queued settlement: Credit Fast is 2x, included Fast 2.5x.
    let (_, wallet) = call(&app, &user_token, "GET", "/api/my-credits", json!({})).await;
    assert_eq!(
        usd(wallet["credits"]["available"].as_str().unwrap()),
        usd("0.014")
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_app = app.clone();
    tokio::spawn(async move { axum::serve(listener, server_app).await.unwrap() });
    let mut req = format!("ws://{addr}/backend-api/codex/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", client.parse().unwrap());
    req.headers_mut().insert("user-agent", UA.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let frame = tokio_tungstenite::tungstenite::Message::Text(
        json!({
            "type": "response.create", "model": "gpt-6.1-sol", "service_tier": "priority"
        })
        .to_string()
        .into(),
    );
    socket.send(frame.clone()).await.unwrap();
    let event: Value =
        serde_json::from_str(&socket.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(event["type"], "response.completed");
    socket.send(frame.clone()).await.unwrap();
    let event: Value =
        serde_json::from_str(&socket.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(event["status"], 429);
    assert_eq!(available(&db, &owner).await, Usd::ZERO);

    // Weekly reset restores included usage, even on the same live socket.
    up.used.store(0, Ordering::SeqCst);
    up.reset.fetch_add(604800, Ordering::SeqCst);
    ready.quota.sync("acct-1").await.unwrap();
    socket.send(frame).await.unwrap();
    let event: Value =
        serde_json::from_str(&socket.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(event["type"], "response.completed");
    let (_, wallet) = call(&app, &user_token, "GET", "/api/my-credits", json!({})).await;
    assert_eq!(wallet["charges"].as_array().unwrap().len(), 2);
    assert_eq!(
        usd(wallet["credits"]["spent"].as_str().unwrap()),
        usd("0.028")
    );
    let (_, users) = call(&app, &admin_token, "GET", "/api/users", json!({})).await;
    assert!(
        users["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["id"] == owner)
            .unwrap()["credits"]
            .is_object()
    );
    socket.close(None).await.unwrap();
    runtime.shutdown().await;
}

#[tokio::test]
async fn exhausted_personal_share_cannot_reopen_until_reset_or_limit_increase() {
    let db = common::test_db().await;
    let user = db.create_user("alice").await;
    assert!(
        db::quota::share_exhausted(&db.pool, "acct", 1, &user, 25., 25.)
            .await
            .unwrap()
    );
    assert!(
        db::quota::share_exhausted(&db.pool, "acct", 1, &user, 10., 25.)
            .await
            .unwrap()
    );
    assert!(
        !db::quota::share_exhausted(&db.pool, "acct", 1, &user, 10., 50.)
            .await
            .unwrap()
    );
    assert!(
        !db::quota::share_exhausted(&db.pool, "acct", 2, &user, 10., 25.)
            .await
            .unwrap()
    );
}
