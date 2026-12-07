//! OpenAI-compatible Responses API: `POST /v1/responses` and `GET /v1/models`.
//!
//! A standard OpenAI client (any SDK, any User-Agent) authenticates with its
//! gateway Codex bearer token. The request is rewritten into what the Codex
//! backend accepts and sent through the same forwarder and interceptor as a
//! Codex `/backend-api/codex/responses` turn, so it is admitted, routed,
//! billed against the weekly share / Credit and logged exactly like one.
//!
//! What differs from the public OpenAI API:
//! - the Codex backend only streams and stores nothing: the gateway always
//!   asks for a stream with `store: false`, and for `stream: false` (the
//!   OpenAI default) it reads the stream to its end and answers with the
//!   final response object;
//! - sampling knobs the backend refuses (`temperature`, `max_output_tokens`,
//!   …) are dropped, and `background` mode is refused;
//! - stored state (`previous_response_id`, `GET /v1/responses/{id}`) is not
//!   available: callers send the whole conversation in `input`.

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HeaderName, HeaderValue,
    USER_AGENT,
};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::AppState;
use crate::auth::routes::gateway_email_for;
use crate::db;
use crate::interceptor::custom::auth_error;
use crate::runtime::{NotReady, Ready};
use crate::upstream::identity::{
    CLI_ORIGINATOR, DEFAULT_CODEX_CLIENT_VERSION, os_profile, user_agent_for_platform,
};

const CODEX_RESPONSES_PATH: &str = "/backend-api/codex/responses";
const CODEX_MODELS_PATH: &str = "/backend-api/codex/models";

/// Parameters of the public API that the Codex backend refuses. They only
/// tune sampling, limits or bookkeeping, so they are dropped rather than
/// failing the whole request.
const DROPPED_PARAMETERS: [&str; 10] = [
    "max_output_tokens",
    "max_tool_calls",
    "temperature",
    "top_p",
    "top_logprobs",
    "truncation",
    "user",
    "safety_identifier",
    "metadata",
    "stream_options",
];

/// Needed to replay reasoning across turns when nothing is stored upstream.
const ENCRYPTED_REASONING: &str = "reasoning.encrypted_content";

/// Marks a request the gateway built for an OpenAI-compatible endpoint. Its
/// caller is not a Codex client and names no machine, so the interceptor
/// serves it with any login of the user's account instead of requiring a
/// Codex User-Agent. Only set by this module: a client cannot add request
/// extensions.
#[derive(Clone, Debug, Default)]
pub struct OpenAiCompatRequest {
    /// Set when the caller authenticated with an API key rather than a
    /// Codex token: the interceptor admits its owner without a token.
    pub api_key: Option<ApiKeyCaller>,
    /// The request named no `prompt_cache_key` and the gateway derived one,
    /// which the request log records as such.
    pub derived_cache_key: bool,
}

/// The owner of a live `/v1` API key.
#[derive(Clone, Debug)]
pub struct ApiKeyCaller {
    pub key_id: String,
    /// The portal user id, which a Codex token names as its account.
    pub owner: String,
    /// The email the owner's Codex login carries.
    pub email: String,
}

/// The caller's bearer credential, if any.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// Checks an API key; the error is `(status, code, message)`.
pub(crate) async fn resolve_api_key(
    ready: &Ready,
    key: &str,
) -> Result<ApiKeyCaller, (StatusCode, &'static str, &'static str)> {
    match db::api_keys::authenticate(&ready.db, key).await {
        Ok(Some(owner)) => Ok(ApiKeyCaller {
            key_id: owner.key_id,
            email: gateway_email_for(&owner.username),
            owner: owner.owner_user_id,
        }),
        Ok(None) => Err((
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "Incorrect API key provided",
        )),
        Err(error) => {
            warn!(%error, "API key lookup failed");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "database_unavailable",
                "Failed to verify the API key",
            ))
        }
    }
}

/// An API key the caller presents, checked; `None` for any other (Codex)
/// credential, which the interceptor checks as it does for Codex.
async fn api_key_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<ApiKeyCaller>, (StatusCode, &'static str, &'static str)> {
    let Some(key) = bearer(headers).filter(|token| db::api_keys::is_api_key(token)) else {
        return Ok(None);
    };
    let ready = state.runtime.ready().await.map_err(|error| match error {
        NotReady::SetupRequired => (
            StatusCode::SERVICE_UNAVAILABLE,
            "setup_required",
            "Gateway setup has not been completed",
        ),
        NotReady::Database(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "database_unavailable",
            "Failed to verify the API key",
        ),
    })?;
    resolve_api_key(&ready, key).await.map(Some)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/responses", post(handle_responses))
        .route("/v1/models", get(handle_models))
}

async fn handle_responses(State(state): State<AppState>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let api_key = match api_key_caller(&state, &parts.headers).await {
        Ok(api_key) => api_key,
        Err((status, code, message)) => return auth_error(status, code, message),
    };
    let raw = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(raw) => raw,
        Err(_) => {
            return auth_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Request payload too large",
            );
        }
    };
    let mut request = match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            return auth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Request body must be a JSON object",
            );
        }
        Err(_) => {
            return auth_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "Invalid JSON payload",
            );
        }
    };
    let wants_stream = request
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Err(message) = to_codex_request(&mut request) {
        return auth_error(StatusCode::BAD_REQUEST, "unsupported_parameter", &message);
    }

    let mut headers = codex_headers(&parts.headers, api_key.is_none());
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    // Upstream keeps a prompt's cache where its session goes, so a turn
    // only reads the cache of an earlier one with the same key. A client
    // that names no key gets one derived from the start of its prompt.
    let mut derived = false;
    let session = match request
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .filter(|key| !key.trim().is_empty())
    {
        Some(key) => key.to_string(),
        None => {
            let scope = match &api_key {
                Some(key) => key.key_id.clone(),
                None => bearer(&parts.headers)
                    .map(|token| hex::encode(Sha256::digest(token.as_bytes())))
                    .unwrap_or_default(),
            };
            let key = derived_cache_key(&scope, &request);
            request.insert("prompt_cache_key".into(), Value::String(key.clone()));
            derived = true;
            key
        }
    };
    if let Ok(value) = HeaderValue::from_str(&session) {
        headers.insert(HeaderName::from_static("session-id"), value);
    }
    if let Some(hint) = routing_hint(&request)
        && let Ok(value) = HeaderValue::from_str(&hint)
    {
        headers.insert(HeaderName::from_static("x-codex-routing-hint"), value);
    }
    let body = match serde_json::to_vec(&Value::Object(request)) {
        Ok(body) => body,
        Err(error) => {
            return auth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialization_error",
                &format!("Failed to serialize the request: {error}"),
            );
        }
    };

    let response = forward(
        &state,
        Method::POST,
        CODEX_RESPONSES_PATH,
        headers,
        body,
        OpenAiCompatRequest {
            api_key,
            derived_cache_key: derived,
        },
    )
    .await;
    let status = response.status();
    let (mut parts, body) = response.into_parts();
    strip_codex_headers(&mut parts.headers);
    // A successful turn is an event stream, which upstream does not always
    // label as one; only a JSON answer is something else.
    let is_json = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("json"));
    if !status.is_success() || is_json {
        return error_or_passthrough(status, parts.headers, body).await;
    }

    if wants_stream {
        let filtered = futures_util::stream::unfold(
            (body.into_data_stream(), SseFilter::default(), false),
            |(mut stream, mut filter, done)| async move {
                if done {
                    return None;
                }
                loop {
                    match stream.next().await {
                        Some(Ok(chunk)) => {
                            let out = filter.push(&chunk);
                            if !out.is_empty() {
                                return Some((Ok(Bytes::from(out)), (stream, filter, false)));
                            }
                        }
                        Some(Err(error)) => {
                            let error = std::io::Error::other(error);
                            return Some((Err(error), (stream, filter, true)));
                        }
                        None => {
                            let rest = filter.finish();
                            return (!rest.is_empty())
                                .then(|| (Ok(Bytes::from(rest)), (stream, filter, true)));
                        }
                    }
                }
            },
        );
        parts.headers.remove(CONTENT_LENGTH);
        parts.headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        parts
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        return Response::from_parts(parts, Body::from_stream(filtered));
    }

    // Read to the end even if it takes the whole turn: settlement follows
    // the stream, and the client gets one JSON object.
    let raw = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(raw) => raw,
        Err(error) => {
            return auth_error(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                &format!("Upstream stream failed: {error}"),
            );
        }
    };
    let (status, body) = aggregate(&raw);
    parts.status = status;
    parts.headers.remove(CONTENT_LENGTH);
    parts
        .headers
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Response::from_parts(parts, Body::from(body.to_string()))
}

async fn handle_models(State(state): State<AppState>, req: Request<Body>) -> Response {
    let api_key = match api_key_caller(&state, req.headers()).await {
        Ok(api_key) => api_key,
        Err((status, code, message)) => return auth_error(status, code, message),
    };
    let headers = codex_headers(req.headers(), api_key.is_none());
    let path = format!("{CODEX_MODELS_PATH}?client_version={DEFAULT_CODEX_CLIENT_VERSION}");
    let response = forward(
        &state,
        Method::GET,
        &path,
        headers,
        Vec::new(),
        OpenAiCompatRequest {
            api_key,
            derived_cache_key: false,
        },
    )
    .await;
    let status = response.status();
    let (mut parts, body) = response.into_parts();
    strip_codex_headers(&mut parts.headers);
    if !status.is_success() {
        return error_or_passthrough(status, parts.headers, body).await;
    }
    let Ok(raw) = axum::body::to_bytes(body, usize::MAX).await else {
        return auth_error(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "Failed to read the model list",
        );
    };
    let Some(list) = model_list(&raw) else {
        return auth_error(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "Unexpected model list from upstream",
        );
    };
    parts.headers.remove(CONTENT_LENGTH);
    parts
        .headers
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Response::from_parts(parts, Body::from(list.to_string()))
}

/// Sends a request the gateway built through the Codex forwarder.
async fn forward(
    state: &AppState,
    method: Method,
    path_and_query: &str,
    headers: HeaderMap,
    body: Vec<u8>,
    compat: OpenAiCompatRequest,
) -> Response {
    let mut req = Request::new(Body::from(body));
    *req.method_mut() = method;
    *req.uri_mut() = match path_and_query.parse() {
        Ok(uri) => uri,
        Err(_) => {
            return auth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid_upstream_url",
                "Invalid upstream URL",
            );
        }
    };
    *req.headers_mut() = headers;
    req.extensions_mut().insert(compat);
    state.forwarder.handle_request(None, req).await
}

/// The headers a Codex CLI sends, with the caller's gateway token (an API
/// key, already checked, goes no further). Only the credentials come from
/// the caller; the forwarder then presents the upstream login's own
/// version, machine and account in them.
fn codex_headers(client: &HeaderMap, with_token: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if with_token && let Some(auth) = client.get(AUTHORIZATION) {
        headers.insert(AUTHORIZATION, auth.clone());
    }
    let version = DEFAULT_CODEX_CLIENT_VERSION;
    if let Ok(value) = HeaderValue::from_str(&user_agent_for_platform("linux", version)) {
        headers.insert(USER_AGENT, value);
    }
    headers.insert(
        HeaderName::from_static("originator"),
        HeaderValue::from_static(CLI_ORIGINATOR),
    );
    headers.insert(
        HeaderName::from_static("version"),
        HeaderValue::from_static(DEFAULT_CODEX_CLIENT_VERSION),
    );
    // Present so the forwarder fills in the login's account.
    headers.insert(
        HeaderName::from_static("chatgpt-account-id"),
        HeaderValue::from_static(""),
    );
    let metadata = json!({
        "turn_id": uuid::Uuid::new_v4().to_string(),
        "installation_id": "",
        "sandbox": os_profile("linux").sandbox,
    })
    .to_string();
    if let Ok(value) = HeaderValue::from_str(&metadata) {
        headers.insert(HeaderName::from_static("x-codex-turn-metadata"), value);
    }
    headers
}

/// A stable `prompt_cache_key` for a request that names none: the same for
/// every turn of a conversation (and for repeats of one prompt) by one
/// caller, as long as its instructions, tools and first input item stay.
fn derived_cache_key(scope: &str, request: &Map<String, Value>) -> String {
    let mut hash = Sha256::new();
    for part in [
        Value::String(scope.to_string()),
        request.get("model").cloned().unwrap_or(Value::Null),
        request.get("instructions").cloned().unwrap_or(Value::Null),
        request.get("tools").cloned().unwrap_or(Value::Null),
        request
            .get("input")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .cloned()
            .unwrap_or(Value::Null),
    ] {
        hash.update(canonical(&part).as_bytes());
        hash.update([0]);
    }
    let digest = hash.finalize();
    uuid::Builder::from_random_bytes(digest[..16].try_into().expect("16 bytes"))
        .into_uuid()
        .to_string()
}

/// JSON with every object's keys sorted, so that the same value hashes the
/// same whichever order a client wrote its fields in.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let fields: Vec<String> = entries
                .into_iter()
                .map(|(key, value)| format!("{}:{}", Value::String(key.clone()), canonical(value)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

/// `x-codex-routing-hint`, from which the interceptor learns the requested
/// model and service tier (the tier decides the billing multiplier).
fn routing_hint(request: &Map<String, Value>) -> Option<String> {
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    Some(
        match request
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tier| !tier.is_empty())
        {
            Some(tier) => format!("model={model};tier={tier}"),
            None => format!("model={model}"),
        },
    )
}

/// Rewrites a public Responses request into one the Codex backend accepts.
pub fn to_codex_request(request: &mut Map<String, Value>) -> Result<(), String> {
    if request
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err("Background responses are not supported: responses are not stored".into());
    }
    request.remove("background");
    for name in DROPPED_PARAMETERS {
        request.remove(name);
    }
    request.insert("stream".into(), Value::Bool(true));
    request.insert("store".into(), Value::Bool(false));
    if !request.get("instructions").is_some_and(Value::is_string) {
        request.insert("instructions".into(), Value::String(String::new()));
    }
    if !request.get("tools").is_some_and(Value::is_array) {
        request.insert("tools".into(), Value::Array(Vec::new()));
    }

    let include = request
        .entry("include")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !include.is_array() {
        *include = Value::Array(Vec::new());
    }
    if let Some(include) = include.as_array_mut()
        && !include
            .iter()
            .any(|value| value.as_str() == Some(ENCRYPTED_REASONING))
    {
        include.push(Value::String(ENCRYPTED_REASONING.into()));
    }

    let input = match request.remove("input") {
        Some(Value::String(text)) => vec![message("user", Value::String(text))],
        Some(Value::Array(items)) => items.into_iter().filter_map(input_item).collect(),
        Some(Value::Null) | None => Vec::new(),
        Some(_) => return Err("'input' must be a string or an array".into()),
    };
    request.insert("input".into(), Value::Array(input));
    Ok(())
}

fn message(role: &str, content: Value) -> Value {
    let mut item = Map::new();
    item.insert("type".into(), Value::String("message".into()));
    item.insert("role".into(), Value::String(role.into()));
    item.insert("content".into(), content);
    normalize_message(&mut item);
    Value::Object(item)
}

/// One input item as the backend takes it, or `None` to leave it out.
///
/// Nothing is stored upstream, so items are sent by value: their output ids
/// would be looked up and not found, and a reasoning item can only be
/// replayed through its encrypted content.
fn input_item(item: Value) -> Option<Value> {
    let Value::Object(mut item) = item else {
        return Some(item);
    };
    if !item.contains_key("type") && item.contains_key("role") {
        item.insert("type".into(), Value::String("message".into()));
    }
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "item_reference" => return Some(Value::Object(item)),
        "reasoning"
            if !item
                .get("encrypted_content")
                .is_some_and(|content| content.as_str().is_some_and(|s| !s.is_empty())) =>
        {
            return None;
        }
        "message" => normalize_message(&mut item),
        _ => {}
    }
    item.remove("id");
    Some(Value::Object(item))
}

/// A message's string content as the one text part it stands for.
fn normalize_message(item: &mut Map<String, Value>) {
    let part = match item.get("role").and_then(Value::as_str) {
        Some("assistant") => "output_text",
        _ => "input_text",
    };
    if let Some(Value::String(text)) = item.get("content") {
        let text = text.clone();
        item.insert("content".into(), json!([{ "type": part, "text": text }]));
    }
}

/// Response headers that belong to the Codex client protocol, not the API.
fn strip_codex_headers(headers: &mut HeaderMap) {
    let codex: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("x-codex-"))
        .cloned()
        .collect();
    for name in codex {
        headers.remove(name);
    }
}

/// A failed (or not streamed) upstream answer, with its error in the
/// OpenAI shape `{"error": {"message", "type", "code"}}`.
async fn error_or_passthrough(status: StatusCode, mut headers: HeaderMap, body: Body) -> Response {
    let raw = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let body = if status.is_success() {
        raw
    } else {
        Bytes::from(openai_error_body(status, &raw).to_string())
    };
    if !status.is_success() {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    headers.remove(CONTENT_LENGTH);
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn openai_error_body(status: StatusCode, raw: &[u8]) -> Value {
    let parsed = serde_json::from_slice::<Value>(raw).ok();
    if let Some(value) = &parsed
        && value.get("error").is_some_and(Value::is_object)
    {
        return value.clone();
    }
    let (message, code) = match parsed.as_ref().and_then(|value| value.get("detail")) {
        Some(Value::String(detail)) => (detail.clone(), None),
        Some(Value::Object(detail)) => (
            detail
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            detail
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        _ => (String::from_utf8_lossy(raw).trim().to_string(), None),
    };
    let message = if message.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("Upstream error")
            .to_string()
    } else {
        message
    };
    json!({
        "error": {
            "message": message,
            "type": error_type(status),
            "code": code,
            "param": null,
        }
    })
}

fn error_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 | 404 | 409 | 422 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        _ => "server_error",
    }
}

/// The status a failed response's error code maps to.
fn status_for_code(code: Option<&str>) -> StatusCode {
    match code.unwrap_or("") {
        "rate_limit_exceeded"
        | "usage_limit_reached"
        | "insufficient_quota"
        | "usage_not_included" => StatusCode::TOO_MANY_REQUESTS,
        "context_length_exceeded"
        | "invalid_prompt"
        | "invalid_request_error"
        | "unsupported_parameter"
        | "model_not_found"
        | "invalid_model" => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Every `data:` payload of a complete SSE body, parsed.
fn sse_events(raw: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(raw).replace("\r\n", "\n");
    text.split("\n\n")
        .filter_map(|block| {
            let data: Vec<&str> = block
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect();
            if data.is_empty() {
                return None;
            }
            serde_json::from_str(&data.join("\n")).ok()
        })
        .collect()
}

/// The final response object of a streamed turn (or its error), as the
/// non-streaming API returns it.
pub fn aggregate(raw: &[u8]) -> (StatusCode, Value) {
    let mut items: Vec<(u64, Value)> = Vec::new();
    let mut terminal: Option<(String, Value)> = None;
    let mut error: Option<Value> = None;
    for event in sse_events(raw) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.output_item.done" => {
                if let Some(item) = event.get("item") {
                    let index = event
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(items.len() as u64);
                    items.push((index, item.clone()));
                }
            }
            "response.completed"
            | "response.done"
            | "response.incomplete"
            | "response.failed"
            | "response.cancelled" => {
                if let Some(response) = event.get("response").filter(|r| r.is_object()) {
                    terminal = Some((kind.to_string(), response.clone()));
                }
            }
            "error" => error = Some(event),
            _ => {}
        }
    }

    if let Some((kind, mut response)) = terminal {
        if kind == "response.failed" {
            let error = response.get("error").cloned().unwrap_or(Value::Null);
            let code = error.get("code").and_then(Value::as_str);
            let status = status_for_code(code);
            return (status, failure(status, &error));
        }
        let empty = response
            .get("output")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
        if empty && !items.is_empty() {
            items.sort_by_key(|(index, _)| *index);
            response["output"] = Value::Array(items.into_iter().map(|(_, item)| item).collect());
        }
        return (StatusCode::OK, response);
    }

    if let Some(event) = error {
        // `{"type":"error","code","message"}` (API) or
        // `{"type":"error","status","error":{…}}` (Codex).
        let error = event.get("error").cloned().unwrap_or_else(|| event.clone());
        let code = error.get("code").and_then(Value::as_str);
        let status = event
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|status| StatusCode::from_u16(status as u16).ok())
            .filter(|status| status.is_client_error() || status.is_server_error())
            .unwrap_or_else(|| status_for_code(code));
        return (status, failure(status, &error));
    }

    let status = StatusCode::BAD_GATEWAY;
    (
        status,
        json!({
            "error": {
                "message": "Upstream stream ended before the response completed",
                "type": error_type(status),
                "code": "upstream_incomplete",
                "param": null,
            }
        }),
    )
}

fn failure(status: StatusCode, error: &Value) -> Value {
    let field = |name: &str| error.get(name).cloned().unwrap_or(Value::Null);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("The response failed")
        .to_string();
    let kind = error
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| *kind != "error")
        .unwrap_or(error_type(status))
        .to_string();
    json!({
        "error": {
            "message": message,
            "type": kind,
            "code": field("code"),
            "param": field("param"),
        }
    })
}

/// Drops the Codex-only events (`codex.rate_limits`, `response.metadata`,
/// `codex.response.metadata`) from a Responses stream: they describe the
/// upstream login, and API clients do not expect them.
#[derive(Default)]
pub struct SseFilter {
    buf: Vec<u8>,
}

impl SseFilter {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buf
            .extend(chunk.iter().copied().filter(|byte| *byte != b'\r'));
        let mut out = Vec::new();
        while let Some(end) = find(&self.buf, b"\n\n") {
            let block: Vec<u8> = self.buf.drain(..end + 2).collect();
            if keep_block(&block) {
                out.extend_from_slice(&block);
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let block = std::mem::take(&mut self.buf);
        if block.iter().all(u8::is_ascii_whitespace) || !keep_block(&block) {
            return Vec::new();
        }
        block
    }
}

/// Events of the Codex protocol: `codex.*`, and `response.metadata`, which
/// carries the upstream turn state.
fn is_codex_event(kind: &str) -> bool {
    kind.starts_with("codex.") || kind == "response.metadata"
}

fn keep_block(block: &[u8]) -> bool {
    if find(block, b"codex.").is_none() && find(block, b"response.metadata").is_none() {
        return true;
    }
    let text = String::from_utf8_lossy(block);
    let mut data = Vec::new();
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("event:")
            && is_codex_event(name.trim())
        {
            return false;
        }
        if let Some(value) = line.strip_prefix("data:") {
            data.push(value.trim_start());
        }
    }
    let kind = serde_json::from_str::<Value>(&data.join("\n"))
        .ok()
        .and_then(|value| value.get("type")?.as_str().map(str::to_string));
    !kind.is_some_and(|kind| is_codex_event(&kind))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The Codex model list (`{"models": [{"slug", …}]}`) as the API's.
pub fn model_list(raw: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(raw).ok()?;
    let models = value.get("models")?.as_array()?;
    let data: Vec<Value> = models
        .iter()
        .filter(|model| model.get("visibility").and_then(Value::as_str) != Some("hide"))
        .filter_map(|model| model.get("slug")?.as_str())
        .map(|slug| {
            json!({
                "id": slug,
                "object": "model",
                "created": 0,
                "owned_by": "openai",
            })
        })
        .collect();
    Some(json!({ "object": "list", "data": data }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex(request: Value) -> Value {
        let mut map = request.as_object().unwrap().clone();
        to_codex_request(&mut map).unwrap();
        Value::Object(map)
    }

    #[test]
    fn a_conversation_without_a_cache_key_keeps_one() {
        let mut first = json!({ "model": "gpt-5.4", "input": "hi" })
            .as_object()
            .unwrap()
            .clone();
        to_codex_request(&mut first).unwrap();
        let mut next = json!({
            "model": "gpt-5.4",
            "input": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": "hello" },
                { "role": "user", "content": "more" }
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        to_codex_request(&mut next).unwrap();
        let key = derived_cache_key("caller", &first);
        assert_eq!(key, derived_cache_key("caller", &next));
        assert!(uuid::Uuid::parse_str(&key).is_ok());
        assert_ne!(key, derived_cache_key("someone-else", &first));
        let mut other = first.clone();
        other.insert("instructions".into(), json!("be brief"));
        assert_ne!(key, derived_cache_key("caller", &other));
    }

    #[test]
    fn public_request_becomes_a_codex_request() {
        let body = codex(json!({
            "model": "gpt-5.4",
            "input": "hello",
            "temperature": 0.2,
            "max_output_tokens": 100,
            "metadata": { "a": "b" },
            "store": true,
            "service_tier": "priority",
        }));
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["instructions"], "");
        assert_eq!(body["tools"], json!([]));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["service_tier"], "priority");
        for dropped in ["temperature", "max_output_tokens", "metadata"] {
            assert!(body.get(dropped).is_none(), "{dropped}");
        }
        assert_eq!(
            body["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "hello" }],
            }])
        );
    }

    #[test]
    fn replayed_output_is_sent_by_value() {
        let body = codex(json!({
            "model": "gpt-5.4",
            "instructions": "be brief",
            "include": ["reasoning.encrypted_content"],
            "input": [
                { "role": "user", "content": "hi" },
                { "type": "reasoning", "id": "rs_1", "summary": [] },
                { "type": "reasoning", "id": "rs_2", "summary": [], "encrypted_content": "gAAA" },
                { "type": "message", "id": "msg_1", "role": "assistant", "content": "hello" },
                { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "f", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "ok" },
                { "type": "item_reference", "id": "msg_0" },
            ],
        }));
        assert_eq!(body["instructions"], "be brief");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(
            body["input"],
            json!([
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] },
                { "type": "reasoning", "summary": [], "encrypted_content": "gAAA" },
                { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "hello" }] },
                { "type": "function_call", "call_id": "call_1", "name": "f", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "ok" },
                { "type": "item_reference", "id": "msg_0" },
            ])
        );
    }

    #[test]
    fn background_mode_is_refused() {
        let mut map = json!({ "model": "m", "background": true })
            .as_object()
            .unwrap()
            .clone();
        assert!(to_codex_request(&mut map).is_err());
        let body = codex(json!({ "model": "m", "background": false }));
        assert!(body.get("background").is_none());
    }

    const STREAM: &str = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
        "event: codex.rate_limits\ndata: {\"type\":\"codex.rate_limits\",\"rate_limits\":{}}\n\n",
        "event: response.metadata\ndata: {\"type\":\"response.metadata\",\"headers\":{}}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello\"}]}}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"summary\":[]}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
    );

    #[test]
    fn aggregates_the_final_response_with_its_output() {
        let (status, body) = aggregate(STREAM.as_bytes());
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "resp_1");
        assert_eq!(body["status"], "completed");
        assert_eq!(body["usage"]["input_tokens"], 3);
        assert_eq!(body["output"][0]["type"], "reasoning");
        assert_eq!(body["output"][1]["content"][0]["text"], "Hello");
    }

    #[test]
    fn aggregates_failures_as_api_errors() {
        let failed = "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}}}\n\n";
        let (status, body) = aggregate(failed.as_bytes());
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["message"], "slow down");
        assert_eq!(body["error"]["code"], "rate_limit_exceeded");

        let error = "data: {\"type\":\"error\",\"status\":400,\"error\":{\"type\":\"invalid_request_error\",\"code\":\"unsupported_parameter\",\"message\":\"nope\"}}\n\n";
        let (status, body) = aggregate(error.as_bytes());
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "invalid_request_error");

        let (status, body) = aggregate(b"data: {\"type\":\"response.created\"}\n\n");
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["code"], "upstream_incomplete");
    }

    #[test]
    fn stream_filter_drops_codex_events_across_chunks() {
        let mut filter = SseFilter::default();
        let mut out = Vec::new();
        for chunk in STREAM.as_bytes().chunks(7) {
            out.extend(filter.push(chunk));
        }
        out.extend(filter.finish());
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("codex."));
        assert!(!out.contains("response.metadata"));
        assert_eq!(out.matches("\n\n").count(), 4);
        assert!(out.starts_with("event: response.created\n"));
        assert!(out.ends_with("}}}\n\n"));
    }

    #[test]
    fn maps_the_codex_model_list() {
        let list = model_list(
            br#"{"models":[{"slug":"gpt-5.4","visibility":"list"},{"slug":"secret","visibility":"hide"},{"slug":"gpt-5.4-mini"}]}"#,
        )
        .unwrap();
        assert_eq!(list["object"], "list");
        let ids: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["gpt-5.4", "gpt-5.4-mini"]);
        assert_eq!(list["data"][0]["object"], "model");
    }

    #[test]
    fn upstream_errors_take_the_api_shape() {
        let body = openai_error_body(StatusCode::NOT_FOUND, br#"{"detail":"Not Found"}"#);
        assert_eq!(body["error"]["message"], "Not Found");
        assert_eq!(body["error"]["type"], "invalid_request_error");
        let body = openai_error_body(StatusCode::BAD_GATEWAY, b"Failed to connect");
        assert_eq!(body["error"]["message"], "Failed to connect");
        let kept = openai_error_body(
            StatusCode::TOO_MANY_REQUESTS,
            br#"{"error":{"message":"m","type":"t","code":"c"}}"#,
        );
        assert_eq!(kept["error"]["code"], "c");
    }
}
