//! The signed-in user's API keys for the OpenAI-compatible `/v1` API.

use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get},
};
use serde_json::json;

use super::{Body, Db, Principal, fail, internal, no_store};
use crate::{AppState, db};

const MAX_NAME_CHARS: usize = 64;

pub fn self_routes() -> Router<AppState> {
    Router::new()
        .route("/api/api-keys", get(list).post(create))
        .route("/api/api-keys/{id}", delete(revoke))
}

async fn list(Db(ready): Db, principal: Principal) -> Response {
    match db::api_keys::list(&ready.db, &principal.id).await {
        Ok(keys) => no_store(
            Json(json!({
                "ok": true,
                "keys": keys.iter().map(db::api_keys::ApiKey::to_json).collect::<Vec<_>>(),
            }))
            .into_response(),
        ),
        Err(error) => internal(error),
    }
}

/// `{"name"}`; answers with the key itself in `key.secret`, shown only now.
async fn create(Db(ready): Db, principal: Principal, body: Body) -> Response {
    let name = body.str("name");
    if name.chars().count() > MAX_NAME_CHARS {
        return fail(
            StatusCode::BAD_REQUEST,
            format!("Name must be at most {MAX_NAME_CHARS} characters"),
        );
    }
    match db::api_keys::create(&ready.db, &principal.id, &name).await {
        Ok((key, secret)) => {
            let mut shown = key.to_json();
            shown["secret"] = json!(secret);
            no_store(
                (
                    StatusCode::CREATED,
                    Json(json!({ "ok": true, "key": shown })),
                )
                    .into_response(),
            )
        }
        Err(db::api_keys::CreateError::TooMany) => fail(
            StatusCode::CONFLICT,
            format!(
                "At most {} API keys; revoke one first",
                db::api_keys::MAX_KEYS_PER_USER
            ),
        ),
        Err(db::api_keys::CreateError::Db(error)) => internal(error),
    }
}

async fn revoke(Db(ready): Db, principal: Principal, Path(id): Path<String>) -> Response {
    match db::api_keys::revoke(&ready.db, &principal.id, &id).await {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => fail(StatusCode::NOT_FOUND, "API key not found"),
        Err(error) => internal(error),
    }
}
