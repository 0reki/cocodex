//! USD Credit management. Only admins grant funds; users read their own wallet.

use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, Utc};
use serde_json::json;

use super::{Body, Db, Principal, fail, internal, no_store};
use crate::{AppState, billing::usd::Usd, db};

pub fn self_routes() -> Router<AppState> {
    Router::new().route("/api/my-credits", get(my_credits))
}

pub fn admin_routes() -> Router<AppState> {
    Router::new().route("/api/users/{id}/credits", get(user_credits).post(grant))
}

async fn view(ready: &crate::runtime::Ready, owner: &str) -> Response {
    if uuid::Uuid::parse_str(owner).is_err() {
        return fail(StatusCode::NOT_FOUND, "User not found");
    }
    if let Err(error) = ready.settlements.flush_now().await {
        return internal(error);
    }
    let balance = match db::credits::balance(&ready.db, owner).await {
        Ok(Some(balance)) => balance,
        Ok(None) => return fail(StatusCode::NOT_FOUND, "User not found"),
        Err(error) => return internal(error),
    };
    let grants = match db::credits::grants(&ready.db, owner).await {
        Ok(grants) => grants,
        Err(error) => return internal(error),
    };
    let charges: Vec<(String, String, DateTime<Utc>)> = match sqlx::query_as(
        "SELECT settlement_id, amount::text, request_time FROM portal_user_credit_charges
         WHERE owner_user_id = $1::uuid ORDER BY request_time DESC, settlement_id LIMIT 100",
    )
    .bind(owner)
    .fetch_all(&ready.db)
    .await
    {
        Ok(charges) => charges,
        Err(error) => return internal(error),
    };
    no_store(
        Json(json!({
            "ok": true, "credits": balance.to_json(),
            "grants": grants.iter().map(db::credits::Grant::to_json).collect::<Vec<_>>(),
            "charges": charges.into_iter().map(|(id, amount, at)| json!({
                "settlementId": id, "amount": amount, "requestTime": db::iso(at),
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
    )
}

async fn my_credits(Db(ready): Db, principal: Principal) -> Response {
    view(&ready, &principal.id).await
}

async fn user_credits(Db(ready): Db, Path(id): Path<String>) -> Response {
    view(&ready, &id).await
}

async fn grant(
    Db(ready): Db,
    principal: Principal,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let amount = match body.0.get("amount").and_then(Usd::from_json) {
        Some(amount) if amount.0 > 0 && amount.0 < 100_000_000_000_000_000_000 => amount,
        _ => {
            return fail(
                StatusCode::BAD_REQUEST,
                "amount must be a positive USD amount below 1000000000000",
            );
        }
    };
    let expires_at = match DateTime::parse_from_rfc3339(&body.str("expiresAt")) {
        Ok(at) if at > Utc::now() => at.with_timezone(&Utc),
        _ => {
            return fail(
                StatusCode::BAD_REQUEST,
                "expiresAt must be a future RFC3339 timestamp with timezone",
            );
        }
    };
    match db::users::get_record(&ready.db, &id).await {
        Ok(Some(_)) => {}
        Ok(None) => return fail(StatusCode::NOT_FOUND, "User not found"),
        Err(error) => return internal(error),
    }
    match db::credits::grant(&ready.db, &id, &principal.id, amount, expires_at).await {
        Ok(grant) => {
            no_store(Json(json!({ "ok": true, "grant": grant.to_json() })).into_response())
        }
        Err(error) => internal(error),
    }
}
