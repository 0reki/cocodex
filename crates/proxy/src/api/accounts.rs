//! Upstream (OpenAI) login management for admins.

use std::collections::HashMap;
use std::time::Instant;

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tracing::warn;

use super::{Body, Db, Principal, fail, internal};
use crate::AppState;
use crate::billing::usage;
use crate::db;
use crate::db::accounts::{Account, UpsertInput, normalize_platform, normalize_status};
use crate::upstream::client::{CODEX_OAUTH_REDIRECT_URI, Credentials};
use crate::upstream::sse;
use crate::upstream::usage_summary;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/openai-accounts", get(list).post(upsert))
        .route("/api/openai-accounts/bulk-remove", post(bulk_remove))
        .route("/api/openai-accounts/bulk-disable", post(bulk_disable))
        .route("/api/openai-accounts/oauth/start", post(oauth_start))
        .route("/api/openai-accounts/oauth/exchange", post(oauth_exchange))
        .route("/api/openai-accounts/{email}", get(detail).delete(remove))
        .route("/api/openai-accounts/{email}/disable", post(disable))
        .route("/api/openai-accounts/{email}/activate", post(activate))
        .route("/api/openai-accounts/{email}/usage", get(account_usage))
        .route("/api/openai-accounts/{email}/test", post(test))
}

fn public_account(account: &Account) -> Value {
    json!({
        "id": account.id,
        "email": account.email,
        "accountId": account.account_id,
        "status": account.status(),
        "platform": account.platform(),
        "createdAt": db::iso(account.created_at),
        "updatedAt": db::iso(account.updated_at),
    })
}

/// An upstream call this endpoint could not complete. The detail goes to the
/// console and to the log: a login that fails leaves the admin looking at one
/// message, and whoever reads the server has to see the same one.
fn failure(status: StatusCode, error: &str, detail: impl std::fmt::Display) -> Response {
    let detail = detail.to_string();
    warn!(status = status.as_u16(), %error, %detail, "upstream account call failed");
    (status, Json(json!({ "error": error, "detail": detail }))).into_response()
}

fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

/// `platform` from a body: absent is `Ok(None)`, unknown is an error.
fn parse_platform(body: &Body) -> Result<Option<&'static str>, Response> {
    let raw = body.str("platform");
    if raw.is_empty() {
        return Ok(None);
    }
    normalize_platform(&raw)
        .map(Some)
        .ok_or_else(|| bad_request("platform is invalid"))
}

fn emails(body: &Body) -> Vec<String> {
    body.0
        .get("emails")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn list(Db(ready): Db, Query(query): Query<HashMap<String, String>>) -> Response {
    let number = |key: &str| {
        query
            .get(key)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
    };
    let page = number("page")
        .map(|v| v.floor().max(1.0) as i64)
        .unwrap_or(1);
    let page_size = number("pageSize")
        .or_else(|| number("limit"))
        .map(|v| v.floor().clamp(1.0, 500.0) as i64)
        .unwrap_or(50);
    let status = query.get("status").cloned().unwrap_or_default();
    let keyword = query.get("q").cloned().unwrap_or_default();
    match db::accounts::list_page(&ready.db, page, page_size, &status, &keyword).await {
        Ok(data) => Json(json!({
            "items": data.items.iter().map(public_account).collect::<Vec<_>>(),
            "count": data.total,
            "page": data.page,
            "pageSize": data.page_size,
            "totalPages": ((data.total + data.page_size - 1) / data.page_size).max(1),
        }))
        .into_response(),
        Err(error) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list accounts",
            error,
        ),
    }
}

async fn detail(Db(ready): Db, Path(email): Path<String>) -> Response {
    match db::accounts::get_by_email(&ready.db, &email).await {
        Ok(Some(account)) => Json(public_account(&account)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Account not found" })),
        )
            .into_response(),
        Err(error) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to fetch account",
            error,
        ),
    }
}

async fn remove(Db(ready): Db, Path(email): Path<String>) -> Response {
    match db::accounts::delete_by_email(&ready.db, email.trim()).await {
        Ok(true) => {
            ready.accounts.invalidate_rows().await;
            Json(json!({ "ok": true, "deleted": 1 })).into_response()
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "Account not found"),
        Err(error) => internal(error),
    }
}

async fn bulk_remove(Db(ready): Db, body: Body) -> Response {
    let emails = emails(&body);
    if emails.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "emails is required");
    }
    match db::accounts::delete_many(&ready.db, &emails).await {
        Ok(deleted) => {
            ready.accounts.invalidate_rows().await;
            Json(json!({ "ok": true, "deleted": deleted, "requested": emails.len() }))
                .into_response()
        }
        Err(error) => internal(error),
    }
}

async fn disable(Db(ready): Db, Path(email): Path<String>) -> Response {
    match db::accounts::disable(&ready.db, email.trim()).await {
        Ok(true) => {
            ready.accounts.invalidate_rows().await;
            Json(json!({ "ok": true, "updated": 1, "status": "disabled" })).into_response()
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "Account not found"),
        Err(error) => internal(error),
    }
}

async fn activate(Db(ready): Db, Path(email): Path<String>) -> Response {
    match db::accounts::activate(&ready.db, email.trim()).await {
        Ok(true) => {
            ready.accounts.invalidate_rows().await;
            Json(json!({ "ok": true, "updated": 1, "status": "active" })).into_response()
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "Account not found"),
        Err(error) => internal(error),
    }
}

async fn bulk_disable(Db(ready): Db, body: Body) -> Response {
    let emails = emails(&body);
    if emails.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "emails is required");
    }
    match db::accounts::disable_many(&ready.db, &emails).await {
        Ok(updated) => {
            ready.accounts.invalidate_rows().await;
            Json(json!({
                "ok": true,
                "updated": updated,
                "requested": emails.len(),
                "status": "disabled",
            }))
            .into_response()
        }
        Err(error) => internal(error),
    }
}

async fn upsert(Db(ready): Db, body: Body) -> Response {
    let fields = [
        "email",
        "accountId",
        "idToken",
        "accessToken",
        "refreshToken",
    ];
    let missing: Vec<&str> = fields
        .iter()
        .copied()
        .filter(|f| body.str(f).is_empty())
        .collect();
    if !missing.is_empty() {
        return bad_request(&format!("Missing required fields: {}", missing.join(", ")));
    }
    let status_input = body.str("status");
    let status = if status_input.is_empty() {
        None
    } else {
        match normalize_status(&status_input) {
            Some(status) => Some(status),
            None => return bad_request("status is invalid"),
        }
    };
    let platform = match parse_platform(&body) {
        Ok(platform) => platform,
        Err(response) => return response,
    };
    let result = db::accounts::upsert(
        &ready.db,
        UpsertInput {
            email: body.str("email"),
            account_id: body.str("accountId"),
            status,
            platform,
            id_token: body.str("idToken"),
            access_token: body.str("accessToken"),
            refresh_token: body.str("refreshToken"),
        },
    )
    .await;
    match result {
        Ok(account) => {
            ready.accounts.invalidate_rows().await;
            (StatusCode::CREATED, Json(public_account(&account))).into_response()
        }
        Err(error) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to upsert account",
            error,
        ),
    }
}

async fn oauth_start(Db(ready): Db, body: Body) -> Response {
    let platform = match parse_platform(&body) {
        Ok(platform) => platform,
        Err(response) => return response,
    };
    let start = ready
        .accounts
        .client
        .oauth_authorize_url(platform.unwrap_or("all"));
    (
        StatusCode::CREATED,
        Json(json!({
            "authorizeUrl": start.authorize_url,
            "codeVerifier": start.code_verifier,
            "state": start.state,
            "redirectUri": start.redirect_uri,
            "platform": platform,
        })),
    )
        .into_response()
}

async fn oauth_exchange(Db(ready): Db, body: Body) -> Response {
    let code = extract_authorization_code(&body.str("code"));
    let code_verifier = body.str("codeVerifier");
    if code.is_empty() || code_verifier.is_empty() {
        return bad_request("code and codeVerifier are required");
    }
    let platform = match parse_platform(&body) {
        Ok(platform) => platform,
        Err(response) => return response,
    };
    let redirect_uri = Some(body.str("redirectUri"))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| CODEX_OAUTH_REDIRECT_URI.to_string());
    let result = ready
        .accounts
        .client
        .exchange_oauth_code(
            &code,
            &code_verifier,
            &redirect_uri,
            platform.unwrap_or("all"),
        )
        .await;
    let login = match result {
        Ok(login) => login,
        Err(error) => {
            return failure(
                StatusCode::BAD_GATEWAY,
                "Failed to complete OpenAI OAuth login",
                error,
            );
        }
    };
    save_login(&ready, login, platform, "OAuth login").await
}

/// The console may paste either the raw `code` or the whole redirect URL the
/// browser landed on; pull the `code` query parameter out of a URL.
fn extract_authorization_code(input: &str) -> String {
    let input = input.trim();
    if let Ok(url) = url::Url::parse(input)
        && let Some(code) = url
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
    {
        return code;
    }
    input.to_string()
}

async fn save_login(
    ready: &crate::runtime::Ready,
    login: crate::upstream::client::CompletedLogin,
    platform: Option<&'static str>,
    what: &str,
) -> Response {
    let saved = db::accounts::upsert(
        &ready.db,
        UpsertInput {
            email: login.email,
            account_id: login.account_id,
            status: None,
            platform,
            id_token: login.id_token,
            access_token: login.access_token,
            refresh_token: login.refresh_token,
        },
    )
    .await;
    match saved {
        Ok(account) => {
            ready.accounts.invalidate_rows().await;
            (
                StatusCode::CREATED,
                Json(json!({ "status": "complete", "account": public_account(&account) })),
            )
                .into_response()
        }
        Err(error) => failure(
            StatusCode::BAD_GATEWAY,
            &format!("Failed to complete OpenAI {what}"),
            error,
        ),
    }
}

async fn account_usage(Db(ready): Db, Path(email): Path<String>) -> Response {
    let account = match db::accounts::get_by_email(&ready.db, &email).await {
        Ok(Some(account)) if !account.access_token.trim().is_empty() => account,
        Ok(_) => return fail(StatusCode::NOT_FOUND, "Account not found"),
        Err(error) => return internal(error),
    };
    let captured_at = chrono::Utc::now();
    let result = async {
        let usage = ready.accounts.usage(&account).await?;
        let (start, end) = usage_summary::analytics_range(&usage, captured_at);
        let daily = ready
            .accounts
            .call_with_refresh(&account, |row| {
                let (start, end) = (start.clone(), end.clone());
                let client = ready.accounts.client.clone();
                async move {
                    client
                        .daily_usage(
                            &Credentials {
                                access_token: &row.access_token,
                                account_id: &row.account_id,
                                platform: row.platform(),
                            },
                            &start,
                            &end,
                        )
                        .await
                }
            })
            .await?;
        Ok::<_, crate::upstream::client::UpstreamError>(usage_summary::summarize(
            &usage,
            &daily,
            captured_at,
        ))
    }
    .await;
    match result {
        Ok(summary) => {
            let mut body = json!({ "ok": true });
            if let (Value::Object(target), Value::Object(fields)) = (&mut body, summary) {
                target.extend(fields);
            }
            Json(body).into_response()
        }
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": "Failed to fetch upstream usage", "detail": error.message })),
        )
            .into_response(),
    }
}

/// Sends a small request through the login and reports the reply. Counts
/// against the admin's upstream share like any other request.
async fn test(
    Db(ready): Db,
    principal: Principal,
    Path(email): Path<String>,
    body: Body,
) -> Response {
    let started = Instant::now();
    let account = match db::accounts::get_by_email(&ready.db, &email).await {
        Ok(Some(account)) if !account.access_token.trim().is_empty() => account,
        Ok(_) => return fail(StatusCode::NOT_FOUND, "Account not found"),
        Err(error) => return internal(error),
    };
    let model = Some(body.str("model"))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "gpt-5.6-luna".into());
    let limit_percent = match db::users::find_by_id(&ready.db, &principal.id).await {
        Ok(Some(user)) => user.weekly_share_percent,
        Ok(None) => return fail(StatusCode::NOT_FOUND, "user not found"),
        Err(error) => return internal(error),
    };
    let credit_at = match crate::billing::credits::admit(
        &ready,
        &account.account_id,
        &principal.id,
        limit_percent,
    )
    .await
    {
        Ok(at) => at,
        Err(crate::billing::credits::AdmissionError::Exhausted) => {
            return fail(
                StatusCode::TOO_MANY_REQUESTS,
                "upstream_user_quota_exceeded",
            );
        }
        Err(error) => return internal(format!("Credit admission failed: {error:?}")),
    };
    let text = Some(body.str("text"))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "test".into());
    let settlement_id = uuid::Uuid::new_v4().to_string();
    let payload = json!({
        "model": model,
        "instructions": "",
        "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] }],
        "tools": [],
        "store": false,
        "stream": true,
        "prompt_cache_key": settlement_id,
    });
    let result = ready
        .accounts
        .call_with_refresh(&account, |row| {
            let client = ready.accounts.client.clone();
            let payload = payload.clone();
            async move {
                client
                    .post_responses(
                        &Credentials {
                            access_token: &row.access_token,
                            account_id: &row.account_id,
                            platform: row.platform(),
                        },
                        &payload,
                    )
                    .await
            }
        })
        .await;
    let duration_ms = started.elapsed().as_millis() as u64;
    let (status, text) = match result {
        Ok(reply) => reply,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "durationMs": duration_ms, "error": error.message })),
            )
                .into_response();
        }
    };
    if let Some(usage) = sse::terminal_response(&text).and_then(|response| {
        response
            .get("usage")
            .and_then(Value::as_object)
            .map(usage::extract)
    }) && let Some(cost) = ready.pricing.estimate(Some(&model), &usage.tokens_info)
    {
        if let Some(at) = credit_at {
            let settlement = serde_json::from_value::<crate::db::settlements::Settlement>(json!({
                "settlementId": settlement_id, "ownerUserId": principal.id,
                "path": "/api/openai-accounts/test", "modelId": model,
                "cost": cost.0.to_string(), "creditCharge": cost.0.to_string(),
                "creditAdmittedAt": at.to_rfc3339(), "requestTime": db::iso(at),
                "statusCode": status,
            }));
            match settlement {
                Ok(settlement) => {
                    if let Err(error) = ready.settlements.enqueue(settlement).await {
                        return internal(error);
                    }
                }
                Err(error) => return internal(error),
            }
        }
        ready
            .quota
            .record(&settlement_id, &account.account_id, &principal.id, cost)
            .await;
    }
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    (
        status_code,
        Json(json!({
            "ok": status_code.is_success(),
            "durationMs": duration_ms,
            "upstreamStatus": status,
            "result": sse::output_text(&text),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::extract_authorization_code;

    #[test]
    fn code_is_read_from_a_raw_value_or_the_pasted_redirect_url() {
        assert_eq!(extract_authorization_code("  abc123  "), "abc123");
        assert_eq!(
            extract_authorization_code("http://localhost:1455/auth/callback?code=xyz789&state=s"),
            "xyz789"
        );
        // A URL with no code falls back to the whole string.
        assert_eq!(
            extract_authorization_code("http://localhost:1455/auth/callback"),
            "http://localhost:1455/auth/callback"
        );
    }
}
