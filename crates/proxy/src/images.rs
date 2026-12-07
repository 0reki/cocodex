//! OpenAI-compatible Image generation & edit endpoints (`/v1/images/generations`,
//! `/v1/images/edits`), authenticated with a gateway Codex bearer token and
//! forwarded to upstream `/backend-api/codex/images/{generations,edits}` with
//! the assigned upstream login's Codex identity.
//!
//! Calls are neither rate-limited nor billed against weekly quota / Credit,
//! and every completed or failed upstream call is logged in `model_response_logs`.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, USER_AGENT};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::Bytes;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::{info, warn};
use url::Url;

use crate::AppState;
use crate::auth::jwt::JwtError;
use crate::billing::usage::{self, ResponseUsage};
use crate::client_identity::gateway_installation_id;
use crate::db::accounts::Account;
use crate::db::settlements::Settlement;
use crate::forwarder::copy_client_response_headers;
use crate::interceptor::custom::auth_error;
use crate::interceptor::platform::detect_platform;
use crate::runtime::{NotReady, OwnerStatus, Ready};
use crate::upstream::identity::{
    CLI_ORIGINATOR, os_profile, platform_family, user_agent_for_platform,
};

const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2";
const X_CODEX_IMAGE_TURN_ID_HEADER: &str = "x-codex-image-turn-id";
const X_CODEX_TURN_METADATA_HEADER: &str = "x-codex-turn-metadata";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/images/generations", post(handle_generations))
        .route("/v1/images/edits", post(handle_edits))
}

#[derive(Clone, Copy)]
enum ImageEndpoint {
    Generations,
    Edits,
}

impl ImageEndpoint {
    fn public_path(self) -> &'static str {
        match self {
            Self::Generations => "/v1/images/generations",
            Self::Edits => "/v1/images/edits",
        }
    }

    fn upstream_path(self) -> &'static str {
        match self {
            Self::Generations => "/backend-api/codex/images/generations",
            Self::Edits => "/backend-api/codex/images/edits",
        }
    }
}

async fn handle_generations(State(state): State<AppState>, req: Request<Body>) -> Response {
    handle_image_request(state, req, ImageEndpoint::Generations).await
}

async fn handle_edits(State(state): State<AppState>, req: Request<Body>) -> Response {
    handle_image_request(state, req, ImageEndpoint::Edits).await
}

struct AuthenticatedImageCaller {
    ready: Arc<Ready>,
    owner: String,
    /// The `/v1` API key the caller used, if not a Codex token.
    api_key_id: Option<String>,
    row: Account,
    identity_platform: String,
}

async fn authenticate_codex_caller(
    state: &AppState,
    headers: &HeaderMap,
    request_id: &str,
) -> Result<AuthenticatedImageCaller, (StatusCode, &'static str, &'static str)> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|val| {
            val.strip_prefix("Bearer ")
                .or_else(|| val.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or((
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "Missing Authorization bearer token",
        ))?;

    let ready = state.runtime.ready().await.map_err(|error| {
        warn!(%request_id, %error, "gateway not ready for image request");
        match error {
            NotReady::SetupRequired => (
                StatusCode::SERVICE_UNAVAILABLE,
                "setup_required",
                "Gateway setup has not been completed",
            ),
            NotReady::Database(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "database_unavailable",
                "Failed to verify access token",
            ),
        }
    })?;

    let (owner, api_key_id) = if crate::db::api_keys::is_api_key(token) {
        let caller = crate::responses_api::resolve_api_key(&ready, token).await?;
        (caller.owner, Some(caller.key_id))
    } else {
        let claims = ready
            .sessions
            .jwt()
            .verify_access_token(token)
            .map_err(|error| {
                let message = match error {
                    JwtError::Expired => "Access token has expired",
                    JwtError::Invalid => "Invalid access token",
                };
                (StatusCode::UNAUTHORIZED, "invalid_token", message)
            })?;

        match ready.sessions.is_session_live(&claims.session_id).await {
            Ok(true) => {}
            Ok(false) => {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "invalid_token",
                    "Access token has been revoked",
                ));
            }
            Err(error) => {
                warn!(%request_id, %error, "session lookup failed");
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_unavailable",
                    "Failed to verify access token",
                ));
            }
        }
        (claims.openai_auth.chatgpt_account_id, None)
    };
    match ready.verify_owner(&owner).await {
        Ok(OwnerStatus::Active(_)) => {}
        Ok(OwnerStatus::Unknown) => {
            return Err((
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "Invalid access token",
            ));
        }
        Ok(OwnerStatus::Disabled(_)) => {
            return Err((StatusCode::FORBIDDEN, "user_inactive", "User is disabled"));
        }
        Err(error) => {
            warn!(%request_id, %error, "portal user lookup failed");
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "database_unavailable",
                "Failed to verify access token",
            ));
        }
    }

    let account_id = match ready.accounts.assigned_account(&owner).await {
        Ok(Some(account_id)) => account_id,
        Ok(None) => {
            return Err((
                StatusCode::FORBIDDEN,
                "upstream_account_unassigned",
                "尚未分配上游账号",
            ));
        }
        Err(error) => {
            warn!(%request_id, %error, "assignment lookup failed");
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "database_unavailable",
                "Failed to resolve upstream account",
            ));
        }
    };

    let detected_platform = detect_platform(headers).map(|p| p.served_by());
    let row = match detected_platform {
        Some(platform) => match ready.accounts.resolve(&account_id, platform).await {
            Ok(Some(row)) => Some(row),
            Ok(None) => ready
                .accounts
                .resolve_any(&account_id)
                .await
                .map_err(|error| {
                    warn!(%request_id, %error, "upstream account lookup failed");
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "database_unavailable",
                        "Failed to resolve upstream account",
                    )
                })?,
            Err(error) => {
                warn!(%request_id, %error, "upstream account lookup failed");
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_unavailable",
                    "Failed to resolve upstream account",
                ));
            }
        },
        None => ready
            .accounts
            .resolve_any(&account_id)
            .await
            .map_err(|error| {
                warn!(%request_id, %error, "upstream account lookup failed");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_unavailable",
                    "Failed to resolve upstream account",
                )
            })?,
    };

    let Some(row) = row else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream_account_unavailable",
            "No upstream login available",
        ));
    };

    let identity_platform = match (row.platform(), detected_platform) {
        ("all", Some(platform)) => platform.to_string(),
        ("all", None) => "linux".to_string(),
        (row_platform, _) => platform_family(row_platform).to_string(),
    };

    Ok(AuthenticatedImageCaller {
        ready,
        owner,
        api_key_id,
        row,
        identity_platform,
    })
}

async fn handle_image_request(
    state: AppState,
    req: Request<Body>,
    endpoint: ImageEndpoint,
) -> Response {
    let request_id = uuid::Uuid::new_v4().to_string();
    let started_at = Instant::now();

    let (parts, body) = req.into_parts();
    let caller = match authenticate_codex_caller(&state, &parts.headers, &request_id).await {
        Ok(caller) => caller,
        Err((status, code, message)) => return auth_error(status, code, message),
    };

    let raw_body = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return auth_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Request payload too large",
            );
        }
    };

    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let payload = match build_upstream_json_payload(endpoint, content_type, &raw_body) {
        Ok(payload) => payload,
        Err((status, code, message)) => return auth_error(status, code, &message),
    };

    let requested_model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let encoded_body = match serde_json::to_vec(&payload) {
        Ok(bytes) => Bytes::from(bytes),
        Err(error) => {
            return auth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialization_error",
                &format!("Failed to serialize image request: {error}"),
            );
        }
    };

    let upstream_url_str = format!(
        "{}{}",
        caller.ready.accounts.client.chatgpt_origin,
        endpoint.upstream_path()
    );
    let upstream_url = match Url::parse(&upstream_url_str) {
        Ok(url) => url,
        Err(error) => {
            warn!(%request_id, %error, url = %upstream_url_str, "invalid upstream image URL");
            return auth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid_upstream_url",
                "Invalid upstream URL",
            );
        }
    };

    let turn_id = uuid::Uuid::new_v4().to_string();
    let mut row = caller.row;
    let platform = caller.identity_platform.as_str();

    info!(
        %request_id,
        path = endpoint.public_path(),
        platform,
        email = %row.email,
        model = requested_model.as_deref().unwrap_or(""),
        "forwarding image request to upstream Codex backend"
    );

    let mut upstream_res = send_upstream_image_request(
        &caller.ready,
        &row,
        platform,
        &turn_id,
        &upstream_url,
        &encoded_body,
    )
    .await;

    let is_unauthorized = |res: &Result<reqwest::Response, reqwest::Error>| {
        res.as_ref().is_ok_and(|resp| resp.status().as_u16() == 401)
    };
    if is_unauthorized(&upstream_res) {
        match caller
            .ready
            .accounts
            .refresh(&row.id, &row.access_token)
            .await
        {
            Ok(refreshed) if refreshed.access_token != row.access_token => {
                info!(%request_id, "retrying image request with refreshed upstream token");
                row = refreshed;
                upstream_res = send_upstream_image_request(
                    &caller.ready,
                    &row,
                    platform,
                    &turn_id,
                    &upstream_url,
                    &encoded_body,
                )
                .await;
            }
            Ok(_) => {}
            Err(error) => {
                warn!(%request_id, %error, "upstream token refresh failed for image request");
            }
        }
        if is_unauthorized(&upstream_res) {
            let message = "Upstream rejected the gateway's credentials";
            warn!(%request_id, account_id = %row.account_id, path = endpoint.public_path(), "{message}");
            enqueue_image_log(
                &caller.ready,
                ImageLogRecord {
                    request_id,
                    owner: caller.owner,
                    api_key_id: caller.api_key_id,
                    path: endpoint.public_path().to_string(),
                    requested_model,
                    used_model: None,
                    status_code: 502,
                    is_final: false,
                    stream_end_reason: None,
                    started_at,
                    ttfb_ms: Some(started_at.elapsed().as_millis() as i64),
                    usage: None,
                    error_code: Some("upstream_unauthorized".into()),
                    error_message: Some(message.into()),
                },
            )
            .await;
            return auth_error(StatusCode::BAD_GATEWAY, "upstream_unauthorized", message);
        }
    }

    let upstream_resp = match upstream_res {
        Ok(resp) => resp,
        Err(error) => {
            let message = format!("Failed to connect to upstream ChatGPT: {error}");
            warn!(%request_id, %error, "upstream image request error");
            enqueue_image_log(
                &caller.ready,
                ImageLogRecord {
                    request_id,
                    owner: caller.owner,
                    api_key_id: caller.api_key_id,
                    path: endpoint.public_path().to_string(),
                    requested_model,
                    used_model: None,
                    status_code: 502,
                    is_final: false,
                    stream_end_reason: Some("upstream_error".into()),
                    started_at,
                    ttfb_ms: None,
                    usage: None,
                    error_code: Some("upstream_error".into()),
                    error_message: Some(error.to_string()),
                },
            )
            .await;
            return auth_error(StatusCode::BAD_GATEWAY, "upstream_error", &message);
        }
    };

    let ttfb_ms = started_at.elapsed().as_millis() as i64;
    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let header_model = upstream_resp
        .headers()
        .get("openai-model")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let is_sse = upstream_resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
    let client_headers = copy_client_response_headers(upstream_resp.headers());

    if is_sse {
        return stream_sse_image_response(
            caller.ready,
            caller.owner,
            caller.api_key_id,
            request_id,
            endpoint.public_path().to_string(),
            requested_model,
            header_model,
            started_at,
            ttfb_ms,
            status,
            client_headers,
            upstream_resp,
        );
    }

    let body_bytes = match upstream_resp.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            let message = format!("Failed to read upstream image response: {error}");
            warn!(%request_id, %error, "failed to read upstream image body");
            enqueue_image_log(
                &caller.ready,
                ImageLogRecord {
                    request_id,
                    owner: caller.owner,
                    api_key_id: caller.api_key_id,
                    path: endpoint.public_path().to_string(),
                    requested_model,
                    used_model: header_model,
                    status_code: 502,
                    is_final: false,
                    stream_end_reason: Some("upstream_error".into()),
                    started_at,
                    ttfb_ms: Some(ttfb_ms),
                    usage: None,
                    error_code: Some("upstream_error".into()),
                    error_message: Some(error.to_string()),
                },
            )
            .await;
            return auth_error(StatusCode::BAD_GATEWAY, "upstream_error", &message);
        }
    };

    let summary = parse_image_response_summary(&body_bytes);
    let used_model = summary
        .as_ref()
        .and_then(|s| s.model.clone())
        .or(header_model);
    let extracted_usage = summary
        .as_ref()
        .and_then(|s| s.usage.as_ref())
        .map(usage::extract);
    let (error_code, error_message) = if status.is_success() {
        (None, None)
    } else {
        extract_error_fields(summary.as_ref())
    };

    enqueue_image_log(
        &caller.ready,
        ImageLogRecord {
            request_id,
            owner: caller.owner,
            api_key_id: caller.api_key_id,
            path: endpoint.public_path().to_string(),
            requested_model,
            used_model,
            status_code: status.as_u16(),
            is_final: status.is_success(),
            stream_end_reason: status.is_success().then(|| "completed".to_string()),
            started_at,
            ttfb_ms: Some(ttfb_ms),
            usage: extracted_usage,
            error_code,
            error_message,
        },
    )
    .await;

    let mut response = Response::new(Body::from(body_bytes));
    *response.status_mut() = status;
    *response.headers_mut() = client_headers;
    response
}

async fn send_upstream_image_request(
    ready: &Ready,
    row: &Account,
    platform: &str,
    turn_id: &str,
    url: &Url,
    body: &Bytes,
) -> Result<reqwest::Response, reqwest::Error> {
    let client = &ready.accounts.client;
    let version = client.versions.version();
    let family = platform_family(platform);
    let installation_id = gateway_installation_id(&row.account_id, family);
    let turn_metadata = json!({
        "turn_id": turn_id,
        "installation_id": installation_id,
        "sandbox": os_profile(family).sandbox,
    })
    .to_string();

    let mut headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", row.access_token)) {
        headers.insert(AUTHORIZATION, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&row.account_id) {
        headers.insert(HeaderName::from_static("chatgpt-account-id"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&user_agent_for_platform(family, &version)) {
        headers.insert(USER_AGENT, hv);
    }
    headers.insert(
        HeaderName::from_static("originator"),
        HeaderValue::from_static(CLI_ORIGINATOR),
    );
    if let Ok(hv) = HeaderValue::from_str(turn_id) {
        headers.insert(HeaderName::from_static(X_CODEX_IMAGE_TURN_ID_HEADER), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&turn_metadata) {
        headers.insert(HeaderName::from_static(X_CODEX_TURN_METADATA_HEADER), hv);
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(cookie) = client.cookies.cookie_header(&row.account_id, family, url) {
        headers.insert(http::header::COOKIE, cookie);
    }

    let response = client
        .http
        .post(url.clone())
        .headers(headers)
        .body(body.clone())
        .send()
        .await?;
    client
        .cookies
        .store(&row.account_id, family, url, response.headers());
    Ok(response)
}

#[derive(Deserialize)]
struct ImageResponseSummary {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: Option<Map<String, Value>>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    detail: Option<Value>,
}

fn parse_image_response_summary(body: &[u8]) -> Option<ImageResponseSummary> {
    serde_json::from_slice::<ImageResponseSummary>(body).ok()
}

fn extract_error_fields(
    summary: Option<&ImageResponseSummary>,
) -> (Option<String>, Option<String>) {
    let Some(summary) = summary else {
        return (None, None);
    };
    if let Some(error) = summary.error.as_ref().and_then(Value::as_object) {
        let code = error
            .get("code")
            .or_else(|| error.get("type"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return (code, message);
    }
    if let Some(detail) = summary.detail.as_ref() {
        if let Some(text) = detail.as_str().filter(|s| !s.is_empty()) {
            return (None, Some(text.to_string()));
        }
        if let Some(obj) = detail.as_object() {
            let code = obj
                .get("code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let message = obj
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return (code, message);
        }
    }
    (None, None)
}

struct ImageLogRecord {
    request_id: String,
    owner: String,
    api_key_id: Option<String>,
    path: String,
    requested_model: Option<String>,
    used_model: Option<String>,
    status_code: u16,
    is_final: bool,
    stream_end_reason: Option<String>,
    started_at: Instant,
    ttfb_ms: Option<i64>,
    usage: Option<ResponseUsage>,
    error_code: Option<String>,
    error_message: Option<String>,
}

async fn enqueue_image_log(ready: &Ready, record: ImageLogRecord) {
    let model = record
        .used_model
        .clone()
        .or_else(|| record.requested_model.clone())
        .unwrap_or_else(|| DEFAULT_IMAGE_MODEL.to_string());
    let tokens_info = record
        .usage
        .as_ref()
        .map(|u| u.tokens_info.clone())
        .unwrap_or_default();
    let total_tokens = record
        .usage
        .as_ref()
        .and_then(|u| u.total_tokens)
        .map(|v| v as i64);
    let started_at = chrono::Utc::now()
        - chrono::Duration::from_std(record.started_at.elapsed()).unwrap_or_default();
    let settlement = Settlement {
        settlement_id: uuid::Uuid::new_v4().to_string(),
        intent_id: Some(record.request_id),
        owner_user_id: Some(record.owner),
        api_key_id: record.api_key_id,
        is_final: Some(record.is_final),
        stream_end_reason: record.stream_end_reason,
        path: record.path,
        model_id: Some(model),
        requested_model: record.requested_model,
        used_model: record.used_model,
        turn_state_len: None,
        service_tier: None,
        status_code: Some(record.status_code as i64),
        ttfb_ms: record.ttfb_ms,
        ttft_ms: None,
        latency_ms: Some(record.started_at.elapsed().as_millis() as i64),
        tokens_info: Some(Value::Object(tokens_info)),
        total_tokens,
        // Image requests are logged but never billed.
        cost: None,
        credit_charge: None,
        credit_admitted_at: None,
        error_code: record.error_code,
        error_message: record.error_message,
        request_time: crate::db::iso(started_at),
    };
    if let Err(error) = ready.settlements.enqueue(settlement).await {
        warn!(%error, "failed to queue image request log");
    }
}

#[derive(Default)]
struct SseImageState {
    line_buf: Vec<u8>,
    used_model: Option<String>,
    usage: Option<ResponseUsage>,
    error_code: Option<String>,
    error_message: Option<String>,
    upstream_complete: bool,
    upstream_error: Option<String>,
}

impl SseImageState {
    fn ingest_chunk(&mut self, chunk: &[u8]) {
        for &byte in chunk {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.line_buf);
                self.ingest_line(&line);
            } else if byte != b'\r' {
                self.line_buf.push(byte);
            }
        }
    }

    fn finish(&mut self) {
        let leftover = std::mem::take(&mut self.line_buf);
        if !leftover.is_empty() {
            self.ingest_line(&leftover);
        }
    }

    fn ingest_line(&mut self, line: &[u8]) {
        let Some(rest) = line.strip_prefix(b"data:") else {
            return;
        };
        let rest = trim_ascii(rest);
        if rest.is_empty() || rest == b"[DONE]" {
            return;
        }
        // Skip parsing huge partial image chunks that carry no usage/error/model.
        let interesting = contains_bytes(rest, b"\"usage\"")
            || contains_bytes(rest, b"\"error\"")
            || contains_bytes(rest, b"\"model\"");
        if !interesting {
            return;
        }
        let Some(summary) = parse_image_response_summary(rest) else {
            return;
        };
        if let Some(model) = summary.model.as_deref().filter(|m| !m.is_empty()) {
            self.used_model = Some(model.to_string());
        }
        if let Some(u) = summary.usage.as_ref() {
            self.usage = Some(usage::extract(u));
        }
        if self.error_code.is_none() && self.error_message.is_none() {
            let (code, message) = extract_error_fields(Some(&summary));
            if code.is_some() || message.is_some() {
                self.error_code = code;
                self.error_message = message;
            }
        }
    }
}

struct SseFinishGuard {
    ready: Arc<Ready>,
    owner: String,
    api_key_id: Option<String>,
    request_id: String,
    path: String,
    requested_model: Option<String>,
    header_model: Option<String>,
    started_at: Instant,
    ttfb_ms: i64,
    status: StatusCode,
    state: Arc<Mutex<SseImageState>>,
}

impl Drop for SseFinishGuard {
    fn drop(&mut self) {
        let (
            used_model,
            extracted_usage,
            error_code,
            error_message,
            upstream_complete,
            upstream_error,
        ) = match self.state.lock() {
            Ok(mut state) => {
                state.finish();
                (
                    state
                        .used_model
                        .take()
                        .or_else(|| self.header_model.clone()),
                    state.usage.take(),
                    state.error_code.take(),
                    state.error_message.take(),
                    state.upstream_complete,
                    state.upstream_error.take(),
                )
            }
            Err(_) => return,
        };
        let success = self.status.is_success();
        let (is_final, stream_end_reason) = if !success {
            (false, None)
        } else if upstream_error.is_some() {
            (false, Some("upstream_error".to_string()))
        } else if upstream_complete {
            (true, Some("completed".to_string()))
        } else {
            (false, Some("client_aborted".to_string()))
        };
        let record = ImageLogRecord {
            request_id: self.request_id.clone(),
            owner: self.owner.clone(),
            api_key_id: self.api_key_id.clone(),
            path: self.path.clone(),
            requested_model: self.requested_model.clone(),
            used_model,
            status_code: self.status.as_u16(),
            is_final,
            stream_end_reason,
            started_at: self.started_at,
            ttfb_ms: Some(self.ttfb_ms),
            usage: extracted_usage,
            error_code,
            error_message: error_message.or(upstream_error),
        };
        let ready = Arc::clone(&self.ready);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                enqueue_image_log(&ready, record).await;
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_sse_image_response(
    ready: Arc<Ready>,
    owner: String,
    api_key_id: Option<String>,
    request_id: String,
    path: String,
    requested_model: Option<String>,
    header_model: Option<String>,
    started_at: Instant,
    ttfb_ms: i64,
    status: StatusCode,
    client_headers: HeaderMap,
    upstream_resp: reqwest::Response,
) -> Response {
    let state = Arc::new(Mutex::new(SseImageState::default()));
    let guard = Arc::new(SseFinishGuard {
        ready,
        owner,
        api_key_id,
        request_id,
        path,
        requested_model,
        header_model,
        started_at,
        ttfb_ms,
        status,
        state: Arc::clone(&state),
    });
    let state_chunk = Arc::clone(&state);
    let guard_chunk = Arc::clone(&guard);
    let state_end = Arc::clone(&state);

    let byte_stream = upstream_resp.bytes_stream().map(move |item| {
        let _keep = &guard_chunk;
        match item {
            Ok(bytes) => {
                if let Ok(mut s) = state_chunk.lock() {
                    s.ingest_chunk(&bytes);
                }
                Ok(bytes)
            }
            Err(err) => {
                if let Ok(mut s) = state_chunk.lock() {
                    s.upstream_error = Some(err.to_string());
                }
                Err(std::io::Error::other(err))
            }
        }
    });
    let end_marker = futures_util::stream::once(async move {
        let _keep = guard;
        if let Ok(mut s) = state_end.lock() {
            s.upstream_complete = true;
        }
        None::<Result<Bytes, std::io::Error>>
    })
    .filter_map(|item| async move { item });

    let mut response = Response::new(Body::from_stream(byte_stream.chain(end_marker)));
    *response.status_mut() = status;
    *response.headers_mut() = client_headers;
    response
}

fn build_upstream_json_payload(
    endpoint: ImageEndpoint,
    content_type: &str,
    body: &[u8],
) -> Result<Value, (StatusCode, &'static str, String)> {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let mut map = if matches!(endpoint, ImageEndpoint::Edits) && media_type == "multipart/form-data"
    {
        let boundary = parse_multipart_boundary(content_type).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Missing multipart boundary in Content-Type header".to_string(),
            )
        })?;
        parse_multipart_edit_body(&boundary, body)?
    } else {
        if body.iter().all(u8::is_ascii_whitespace) {
            return Err((
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "Request body must be a JSON object".to_string(),
            ));
        }
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Request body must be a JSON object".to_string(),
                ));
            }
            Err(_) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "invalid_json",
                    "Invalid JSON payload".to_string(),
                ));
            }
        }
    };

    let has_model = map
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|m| !m.trim().is_empty());
    if !has_model {
        map.insert(
            "model".to_string(),
            Value::String(DEFAULT_IMAGE_MODEL.to_string()),
        );
    }

    Ok(Value::Object(map))
}

fn parse_multipart_boundary(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        let Some((name, raw_val)) = param.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let val = raw_val.trim();
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(val)
            .trim();
        if !unquoted.is_empty() {
            return Some(unquoted.to_string());
        }
    }
    None
}

struct MultipartPart<'a> {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    body: &'a [u8],
}

fn parse_multipart_edit_body(
    boundary: &str,
    body: &[u8],
) -> Result<Map<String, Value>, (StatusCode, &'static str, String)> {
    let parts = split_multipart(boundary, body).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "invalid_multipart",
            "Malformed multipart/form-data payload".to_string(),
        )
    })?;

    let mut map = Map::new();
    let mut images: Vec<Value> = Vec::new();

    for part in parts {
        match part.name.as_str() {
            "image" | "image[]" | "images" | "images[]" => {
                let reference = part_to_image_reference(&part)?;
                images.push(reference);
            }
            "mask" => {
                let reference = part_to_image_reference(&part)?;
                map.insert("mask".to_string(), reference);
            }
            "n" | "output_compression" | "frame_count" | "frame_duration_ms" | "partial_images"
            | "complexity" => {
                let text = std::str::from_utf8(part.body).map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        format!("Field '{}' must be valid UTF-8", part.name),
                    )
                })?;
                let trimmed = text.trim();
                let value = if let Ok(num) = trimmed.parse::<u64>() {
                    Value::from(num)
                } else {
                    Value::String(text.to_string())
                };
                map.insert(part.name, value);
            }
            "stream" => {
                let text = std::str::from_utf8(part.body).map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "Field 'stream' must be valid UTF-8".to_string(),
                    )
                })?;
                let value = match text.trim().to_ascii_lowercase().as_str() {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ => Value::String(text.to_string()),
                };
                map.insert(part.name, value);
            }
            _ => {
                let text = std::str::from_utf8(part.body).map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        format!("Field '{}' must be valid UTF-8", part.name),
                    )
                })?;
                map.insert(part.name, Value::String(text.to_string()));
            }
        }
    }

    if !images.is_empty() {
        map.insert("images".to_string(), Value::Array(images));
    }

    Ok(map)
}

fn part_to_image_reference(
    part: &MultipartPart<'_>,
) -> Result<Value, (StatusCode, &'static str, String)> {
    if part.filename.is_none()
        && let Ok(text) = std::str::from_utf8(part.body)
    {
        let trimmed = text.trim();
        if trimmed.starts_with("data:")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
        {
            return Ok(json!({ "image_url": trimmed }));
        }
        if trimmed.starts_with("file-") && !trimmed.chars().any(char::is_whitespace) {
            return Ok(json!({ "file_id": trimmed }));
        }
        if trimmed.starts_with('{')
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed)
            && (obj.contains_key("image_url") || obj.contains_key("file_id"))
        {
            return Ok(Value::Object(obj));
        }
    }

    if part.body.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("Field '{}' must not be empty", part.name),
        ));
    }

    let mime = detect_image_mime(
        part.content_type.as_deref(),
        part.filename.as_deref(),
        part.body,
    );
    let encoded = BASE64_STANDARD.encode(part.body);
    Ok(json!({ "image_url": format!("data:{mime};base64,{encoded}") }))
}

fn detect_image_mime(content_type: Option<&str>, filename: Option<&str>, data: &[u8]) -> String {
    if let Some(ct) = content_type {
        let base = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if base.starts_with("image/") {
            return base;
        }
    }
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return "image/png".to_string();
    }
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg".to_string();
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return "image/webp".to_string();
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return "image/gif".to_string();
    }
    if let Some(name) = filename {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".png") {
            return "image/png".to_string();
        }
        if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
            return "image/jpeg".to_string();
        }
        if lower.ends_with(".webp") {
            return "image/webp".to_string();
        }
        if lower.ends_with(".gif") {
            return "image/gif".to_string();
        }
        if lower.ends_with(".svg") {
            return "image/svg+xml".to_string();
        }
    }
    "image/png".to_string()
}

fn split_multipart<'a>(boundary: &str, body: &'a [u8]) -> Option<Vec<MultipartPart<'a>>> {
    let delimiter = format!("--{boundary}");
    let delim_bytes = delimiter.as_bytes();

    // Locate the first boundary line (either at index 0 or after a newline).
    let mut pos = find_first_boundary(body, delim_bytes)?;
    let mut parts = Vec::new();

    loop {
        pos += delim_bytes.len();
        if body[pos..].starts_with(b"--") {
            // Closing boundary.
            break;
        }
        // Skip optional trailing horizontal whitespace before CRLF/LF.
        while pos < body.len() && (body[pos] == b' ' || body[pos] == b'\t') {
            pos += 1;
        }
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            return None;
        }

        // Find the next boundary preceded by CRLF or LF.
        let (part_end, next_boundary_pos) = find_next_boundary(body, pos, delim_bytes)?;
        let raw_part = &body[pos..part_end];

        let (header_bytes, part_body) = split_headers_and_body(raw_part)?;
        let (name, filename, content_type) = parse_part_headers(header_bytes)?;
        parts.push(MultipartPart {
            name,
            filename,
            content_type,
            body: part_body,
        });

        pos = next_boundary_pos;
    }

    Some(parts)
}

fn find_first_boundary(body: &[u8], delim: &[u8]) -> Option<usize> {
    if body.starts_with(delim) && is_boundary_suffix(&body[delim.len()..]) {
        return Some(0);
    }
    let mut offset = 0;
    while let Some(rel) = find_subslice(&body[offset..], delim) {
        let idx = offset + rel;
        let preceded_by_newline = idx == 0 || body[idx - 1] == b'\n';
        if preceded_by_newline && is_boundary_suffix(&body[idx + delim.len()..]) {
            return Some(idx);
        }
        offset = idx + 1;
    }
    None
}

fn find_next_boundary(body: &[u8], start: usize, delim: &[u8]) -> Option<(usize, usize)> {
    let mut offset = start;
    while let Some(rel) = find_subslice(&body[offset..], delim) {
        let idx = offset + rel;
        if idx >= start + 2
            && &body[idx - 2..idx] == b"\r\n"
            && is_boundary_suffix(&body[idx + delim.len()..])
        {
            return Some((idx - 2, idx));
        }
        if idx > start && body[idx - 1] == b'\n' && is_boundary_suffix(&body[idx + delim.len()..]) {
            return Some((idx - 1, idx));
        }
        offset = idx + 1;
    }
    None
}

fn is_boundary_suffix(after: &[u8]) -> bool {
    if after.starts_with(b"--") {
        return true;
    }
    let trimmed = after
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .map(|i| &after[i..])
        .unwrap_or(&[]);
    trimmed.starts_with(b"\r\n") || trimmed.starts_with(b"\n")
}

fn split_headers_and_body(part: &[u8]) -> Option<(&[u8], &[u8])> {
    let crlf = find_subslice(part, b"\r\n\r\n");
    let lf = find_subslice(part, b"\n\n");
    match (crlf, lf) {
        (Some(a), Some(b)) if a < b => Some((&part[..a], &part[a + 4..])),
        (_, Some(b)) => Some((&part[..b], &part[b + 2..])),
        (Some(a), None) => Some((&part[..a], &part[a + 4..])),
        (None, None) => None,
    }
}

fn parse_part_headers(header_bytes: &[u8]) -> Option<(String, Option<String>, Option<String>)> {
    let headers_str = std::str::from_utf8(header_bytes).ok()?;
    let mut name = None;
    let mut filename = None;
    let mut content_type = None;

    for line in headers_str.lines() {
        let line = line.trim_end_matches('\r');
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.eq_ignore_ascii_case("content-disposition") {
            let (n, f) = parse_content_disposition(value);
            if n.is_some() {
                name = n;
            }
            if f.is_some() {
                filename = f;
            }
        } else if key.eq_ignore_ascii_case("content-type") && !value.is_empty() {
            content_type = Some(value.to_string());
        }
    }

    Some((name?, filename, content_type))
}

fn parse_content_disposition(value: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut filename = None;
    let mut rest = value;

    // Skip disposition type (e.g. "form-data").
    if let Some((_, after)) = rest.split_once(';') {
        rest = after;
    } else {
        return (None, None);
    }

    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';');
        if rest.is_empty() {
            break;
        }
        let Some((param_name, after_eq)) = rest.split_once('=') else {
            break;
        };
        let param_name = param_name.trim();
        let after_eq = after_eq.trim_start();
        let (param_val, remaining) = if let Some(quoted) = after_eq.strip_prefix('"') {
            parse_quoted_string(quoted)
        } else if let Some((token, tail)) = after_eq.split_once(';') {
            (token.trim().to_string(), tail)
        } else {
            (after_eq.trim().to_string(), "")
        };
        rest = remaining;

        if param_name.eq_ignore_ascii_case("name") {
            name = Some(param_val);
        } else if param_name.eq_ignore_ascii_case("filename") {
            filename = Some(param_val);
        }
    }

    (name, filename)
}

fn parse_quoted_string(input: &str) -> (String, &str) {
    let mut out = String::new();
    let mut chars = input.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                if let Some((_, next)) = chars.next() {
                    out.push(next);
                }
            }
            '"' => {
                return (out, &input[idx + 1..]);
            }
            _ => out.push(ch),
        }
    }
    (out, "")
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    find_subslice(haystack, needle).is_some()
}

fn trim_ascii(mut slice: &[u8]) -> &[u8] {
    while let Some(&first) = slice.first() {
        if first.is_ascii_whitespace() {
            slice = &slice[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = slice.last() {
        if last.is_ascii_whitespace() {
            slice = &slice[..slice.len() - 1];
        } else {
            break;
        }
    }
    slice
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];
    const JPEG_BYTES: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];

    #[test]
    fn json_generation_preserves_custom_model_and_defaults_when_missing() {
        let flare = build_upstream_json_payload(
            ImageEndpoint::Generations,
            "application/json",
            br#"{"model":"gpt-image-2.6-flare","prompt":"a sunset","size":"1024x1024"}"#,
        )
        .unwrap();
        assert_eq!(flare["model"], "gpt-image-2.6-flare");
        assert_eq!(flare["prompt"], "a sunset");
        assert_eq!(flare["size"], "1024x1024");

        let defaulted = build_upstream_json_payload(
            ImageEndpoint::Generations,
            "application/json",
            br#"{"prompt":"a cat"}"#,
        )
        .unwrap();
        assert_eq!(defaulted["model"], "gpt-image-2");
        assert_eq!(defaulted["prompt"], "a cat");
    }

    #[test]
    fn multipart_edit_converts_files_and_typed_fields_to_codex_json() {
        let boundary = "----WebKitFormBoundary7MA4YWxkTrZu0gW";
        let mut body = Vec::new();
        let push_part = |buf: &mut Vec<u8>, header: &str, data: &[u8]| {
            buf.extend_from_slice(format!("--{boundary}\r\n{header}\r\n\r\n").as_bytes());
            buf.extend_from_slice(data);
            buf.extend_from_slice(b"\r\n");
        };

        push_part(
            &mut body,
            "Content-Disposition: form-data; name=\"model\"",
            b"gpt-image-2.6-sunburst",
        );
        push_part(
            &mut body,
            "Content-Disposition: form-data; name=\"prompt\"",
            b"add a red hat",
        );
        push_part(
            &mut body,
            "Content-Disposition: form-data; name=\"n\"",
            b"2",
        );
        push_part(
            &mut body,
            "Content-Disposition: form-data; name=\"quality\"",
            b"high",
        );
        push_part(
            &mut body,
            "Content-Disposition: form-data; name=\"image[]\"; filename=\"first.png\"\r\nContent-Type: application/octet-stream",
            PNG_BYTES,
        );
        push_part(
            &mut body,
            "Content-Disposition: form-data; name=\"image[]\"; filename=\"second.jpg\"",
            JPEG_BYTES,
        );
        push_part(
            &mut body,
            "Content-Disposition: form-data; name=\"mask\"; filename=\"mask.png\"\r\nContent-Type: image/png",
            PNG_BYTES,
        );
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let ct = format!("multipart/form-data; boundary=\"{boundary}\"");
        let payload = build_upstream_json_payload(ImageEndpoint::Edits, &ct, &body).unwrap();

        assert_eq!(payload["model"], "gpt-image-2.6-sunburst");
        assert_eq!(payload["prompt"], "add a red hat");
        assert_eq!(payload["n"], 2);
        assert_eq!(payload["quality"], "high");
        assert_eq!(
            payload["images"],
            json!([
                { "image_url": format!("data:image/png;base64,{}", BASE64_STANDARD.encode(PNG_BYTES)) },
                { "image_url": format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(JPEG_BYTES)) },
            ])
        );
        assert_eq!(
            payload["mask"],
            json!({ "image_url": format!("data:image/png;base64,{}", BASE64_STANDARD.encode(PNG_BYTES)) })
        );
    }

    #[test]
    fn multipart_edit_accepts_inline_urls_and_file_ids() {
        let boundary = "abc123";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"prompt\"\r\n\r\n\
             recolor\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"image\"\r\n\r\n\
             data:image/png;base64,Zm9v\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"image\"\r\n\r\n\
             file-abc123\r\n\
             --{boundary}--\r\n"
        );
        let ct = format!("multipart/form-data; boundary={boundary}");
        let payload =
            build_upstream_json_payload(ImageEndpoint::Edits, &ct, body.as_bytes()).unwrap();
        assert_eq!(payload["model"], "gpt-image-2");
        assert_eq!(
            payload["images"],
            json!([
                { "image_url": "data:image/png;base64,Zm9v" },
                { "file_id": "file-abc123" },
            ])
        );
    }

    #[test]
    fn parses_large_image_response_summary_without_failing() {
        let big_b64 = "A".repeat(2 * 1024 * 1024);
        let body = serde_json::to_vec(&json!({
            "created": 1778832973u64,
            "model": "gpt-image-2.6-flare",
            "data": [{ "b64_json": big_b64 }],
            "usage": {
                "input_tokens": 1474,
                "input_tokens_details": { "image_tokens": 1457, "text_tokens": 17 },
                "output_tokens": 1372,
                "output_tokens_details": { "image_tokens": 1372, "text_tokens": 0 },
                "total_tokens": 2846
            }
        }))
        .unwrap();
        let summary = parse_image_response_summary(&body).unwrap();
        assert_eq!(summary.model.as_deref(), Some("gpt-image-2.6-flare"));
        let extracted = usage::extract(summary.usage.as_ref().unwrap());
        assert_eq!(extracted.total_tokens, Some(2846));
        assert_eq!(extracted.tokens_info["input_image_tokens"], 1457);
        assert_eq!(extracted.tokens_info["input_text_tokens"], 17);
        assert_eq!(extracted.tokens_info["output_image_tokens"], 1372);
    }
}
