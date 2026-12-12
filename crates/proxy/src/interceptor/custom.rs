use super::observe::{ResponseObservation, Terminal, classify_backend_kind};
use super::platform::detect_platform;
use super::{Interceptor, RequestAction, RequestContext, WsAction};
use crate::auth::jwt::JwtError;
use crate::billing::pricing;
use crate::billing::usd::Usd;
use crate::client_identity::{ClientProfile, ProfileEndpoint};
use crate::db::logs::ProfileUsage;
use crate::db::settlements::Settlement;
use crate::db::users::PortalUser;
use crate::runtime::{NotReady, OwnerStatus, Ready, Runtime};
use crate::upstream::client::TURN_STATE_HEADER;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::{IntoResponse, Response};
use http::Request;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

const META_PLATFORM: &str = "platform";
/// The login platform that serves the OpenAI-compatible `/v1` API.
const OPENAI_COMPAT_PLATFORM: &str = "linux";
const META_OWNER: &str = "owner_user_id";
const META_ACCOUNT: &str = "account_id";
const META_ROW: &str = "upstream_row_id";
const META_API_KEY: &str = "api_key_id";

/// Why a request (or a WebSocket turn) is refused before reaching upstream.
struct Rejection {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl Rejection {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn response(&self) -> Response {
        auth_error(self.status, self.code, &self.message)
    }

    /// A refused conversation reads as chatgpt.com's own "no such
    /// conversation"; other failures keep the gateway's error shape.
    fn conversation_response(&self) -> Response {
        let detail = match self.code {
            "conversation_not_found" => serde_json::json!("Not Found"),
            // ChatGPT's own shape for a spent limit.
            "feature_quota_exceeded" => serde_json::json!({
                "message": self.message,
                "code": self.code,
            }),
            _ => return self.response(),
        };
        (
            self.status,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            serde_json::json!({ "detail": detail }).to_string(),
        )
            .into_response()
    }

    /// The Codex Responses WebSocket error event.
    fn ws_event(&self) -> WsMessage {
        WsMessage::Text(
            serde_json::json!({
                "type": "error",
                "status": self.status.as_u16(),
                "error": {
                    "type": "invalid_request_error",
                    "code": self.code,
                    "message": self.message,
                }
            })
            .to_string()
            .into(),
        )
    }
}

/// Default interceptor: verify the Codex client token and its session,
/// check the user, route to the user's upstream account for the client's
/// platform, then settle each response.
pub struct CustomInterceptor {
    runtime: Arc<Runtime>,
    egress_locale: Arc<crate::egress_locale::EgressLocaleResolver>,
    /// Each user's usage for the Codex profile page, kept briefly: the page
    /// is opened now and then, and its numbers need not be to the second.
    profile_usage: std::sync::Mutex<HashMap<String, (Instant, ProfileUsage)>>,
}

/// How long a user's profile-page usage is reused.
const PROFILE_USAGE_TTL: Duration = Duration::from_secs(300);

impl CustomInterceptor {
    pub fn new(
        runtime: Arc<Runtime>,
        egress_locale: Arc<crate::egress_locale::EgressLocaleResolver>,
    ) -> Self {
        Self {
            runtime,
            egress_locale,
            profile_usage: std::sync::Mutex::new(HashMap::new()),
        }
    }

    async fn profile_usage(&self, ready: &Ready, owner: &str) -> ProfileUsage {
        if let Ok(cache) = self.profile_usage.lock()
            && let Some((at, usage)) = cache.get(owner)
            && at.elapsed() < PROFILE_USAGE_TTL
        {
            return usage.clone();
        }
        let usage = match crate::db::logs::profile_usage(&ready.db, owner).await {
            Ok(usage) => usage,
            Err(error) => {
                // Shown as a fresh account's rather than the login's own.
                warn!(%error, owner, "profile usage lookup failed");
                return ProfileUsage::default();
            }
        };
        if let Ok(mut cache) = self.profile_usage.lock() {
            cache.retain(|_, (at, _)| at.elapsed() < PROFILE_USAGE_TTL);
            cache.insert(owner.to_string(), (Instant::now(), usage.clone()));
        }
        usage
    }

    /// The client's profile for the ChatGPT profile endpoints, with what
    /// `endpoint` reports loaded from the database.
    async fn client_profile(
        &self,
        ready: &Ready,
        ctx: &RequestContext,
        claims: &crate::auth::jwt::CodexJwtClaims,
        endpoint: Option<ProfileEndpoint>,
    ) -> ClientProfile {
        let owner = &claims.openai_auth.chatgpt_account_id;
        let profile = claims.openai_profile.as_ref();
        let mut client = ClientProfile {
            name: profile.map(|p| p.name.clone()).unwrap_or_default(),
            email: profile.map(|p| p.email.clone()).unwrap_or_default(),
            amr: claims.openai_auth.amr.clone(),
            country: ctx
                .client_headers
                .get("cf-ipcountry")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                // `XX`: unknown, `T1`: Tor.
                .filter(|code| code.len() == 2 && *code != "XX" && *code != "T1")
                .map(str::to_ascii_uppercase),
            account_id: owner.clone(),
            ..ClientProfile::default()
        };
        let Some(endpoint) = endpoint else {
            return client;
        };
        if endpoint.needs_created_at() {
            match crate::db::users::get_record(&ready.db, owner).await {
                Ok(record) => client.created_at = record.map(|record| record.created_at),
                Err(error) => warn!(%error, owner, "portal user lookup for profile failed"),
            }
        }
        if endpoint == ProfileEndpoint::CodexProfile {
            client.usage = Some(self.profile_usage(ready, owner).await);
        }
        client
    }

    /// The upstream login's profile and account-wide settings are not the
    /// client's to change: an edit (e.g. `PATCH /wham/profiles/me` renaming
    /// the user, `PATCH /wham/work/settings`) is sent upstream as a read, and
    /// the client gets back the current, unchanged values.
    fn keep_upstream_profile(&self, ctx: &RequestContext, req: Request<Body>) -> Request<Body> {
        use crate::client_identity::ProfileEndpoint;

        let is_person = matches!(
            ProfileEndpoint::of(&ctx.target_path),
            Some(ProfileEndpoint::Me | ProfileEndpoint::Profile | ProfileEndpoint::CodexProfile)
        );
        let is_shared_setting =
            ctx.target_path.trim_end_matches('/') == "/backend-api/wham/work/settings";
        if !(is_person || is_shared_setting)
            || matches!(*req.method(), http::Method::GET | http::Method::HEAD)
        {
            return req;
        }
        info!(
            request_id = %ctx.request_id,
            method = %req.method(),
            path = %ctx.target_path,
            "edit to the shared login not relayed; reading it instead"
        );
        let (mut parts, _) = req.into_parts();
        parts.method = http::Method::GET;
        parts.headers.remove(http::header::CONTENT_TYPE);
        parts.headers.remove(http::header::CONTENT_LENGTH);
        parts.headers.remove(http::header::CONTENT_ENCODING);
        Request::from_parts(parts, Body::empty())
    }

    /// Binds the conversation a turn names to the user, refuses a
    /// conversation or project that is not theirs, and loads their own for a
    /// listing to filter.
    async fn scope_conversations(
        &self,
        ctx: &mut RequestContext,
        req: Request<Body>,
    ) -> Result<Request<Body>, Rejection> {
        use crate::conversation_scope::{self as scope, ConversationUse};
        use crate::db::conversations::{self, Kind, Ownership};

        let path = ctx.target_path.clone();
        if scope::is_bulk_write(req.method(), &path) {
            warn!(
                request_id = %ctx.request_id,
                method = %req.method(),
                path = %path,
                "refused a write to the whole conversation history"
            );
            return Err(Rejection::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Blocked by the gateway",
            ));
        }
        let listing = scope::listing_of(req.method(), &path, ctx.query.as_deref());
        let read_body = scope::may_name_conversation_in_body(req.method(), &path)
            && !req.headers().contains_key(http::header::CONTENT_ENCODING);
        if listing.is_none()
            && !read_body
            && scope::path_conversation_id(&path).is_none()
            && scope::project_ids(&path, ctx.query.as_deref(), None).is_empty()
        {
            return Ok(req);
        }
        let (Some(owner), Some(account_id)) = (
            ctx.metadata.get(META_OWNER).cloned(),
            ctx.metadata.get(META_ACCOUNT).cloned(),
        ) else {
            return Ok(req);
        };
        let unavailable = |error: sqlx::Error| {
            warn!(request_id = %ctx.request_id, %error, "conversation owner lookup failed");
            Rejection::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_unavailable",
                "Failed to check the conversation",
            )
        };
        let ready = self.runtime.ready().await.map_err(|_| {
            Rejection::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_unavailable",
                "Failed to check the conversation",
            )
        })?;
        if req.method() == http::Method::POST && scope::is_turn_path(&path) {
            ctx.id_scan = Some(Arc::new(std::sync::Mutex::new(scope::IdScanner::new(
                Kind::Conversation,
            ))));
        }
        let (req, body) = if read_body {
            let (parts, body) = req.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX).await.map_err(|_| {
                Rejection::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "payload_too_large",
                    "Request payload too large",
                )
            })?;
            (
                Request::from_parts(parts, Body::from(body.clone())),
                Some(body),
            )
        } else {
            (req, None)
        };
        let uses = scope::conversation_uses(&path, ctx.query.as_deref(), body.as_deref());
        // A gizmo write naming no project creates one: its response says
        // which, and it becomes the user's.
        if scope::may_create_project(req.method(), &path)
            && !uses
                .iter()
                .any(|named| matches!(named, ConversationUse::Project(_)))
        {
            ctx.id_scan = Some(Arc::new(std::sync::Mutex::new(scope::IdScanner::new(
                Kind::Project,
            ))));
        }
        for named in uses {
            let (id, ownership) = match &named {
                ConversationUse::Turn(id) => (
                    id,
                    conversations::bind(&ready.db, Kind::Conversation, id, &owner, &account_id)
                        .await,
                ),
                ConversationUse::Access(id) => (
                    id,
                    conversations::ownership(&ready.db, Kind::Conversation, id, &owner).await,
                ),
                ConversationUse::Project(id) => (
                    id,
                    conversations::ownership(&ready.db, Kind::Project, id, &owner).await,
                ),
            };
            match ownership.map_err(unavailable)? {
                Ownership::Own => {}
                ownership => {
                    warn!(
                        request_id = %ctx.request_id,
                        owner,
                        conversation_id = %id,
                        ?ownership,
                        path = %path,
                        "refused a conversation or project that is not the user's"
                    );
                    return Err(Rejection::new(
                        StatusCode::NOT_FOUND,
                        "conversation_not_found",
                        "Not Found",
                    ));
                }
            }
        }
        if let Some(listing) = listing {
            ctx.conversation_listing = Some((
                listing,
                scope::Owned {
                    conversations: conversations::owned(&ready.db, Kind::Conversation, &owner)
                        .await
                        .map_err(unavailable)?,
                    projects: conversations::owned(&ready.db, Kind::Project, &owner)
                        .await
                        .map_err(unavailable)?,
                },
            ));
            return Ok(req);
        }

        // Counted features: a turn asking for one past the user's cap is
        // refused; `/conversation/init` reports what the user has left.
        let Some(user) = ctx.owner.clone() else {
            return Ok(req);
        };
        if scope::is_turn_path(&path)
            && let Some(body) = body.as_deref()
        {
            ctx.requested_features = crate::features::requested(body);
            if let Some(model) = serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .as_ref()
                .and_then(|value| value.get("model")?.as_str().map(str::to_string))
                && let Ok(mut obs) = ctx.observation.lock()
            {
                obs.set_requested_model(&model);
            }
            ctx.turn_conversation_id = scope::body_conversation_id(body);
            for feature in ctx.requested_features.clone() {
                let Some(allowance) = self.allowance(&ready, &user, feature).await? else {
                    continue;
                };
                if allowance.remaining() == 0 {
                    let reset = allowance.reset_after(chrono::Utc::now());
                    warn!(
                        request_id = %ctx.request_id,
                        owner,
                        feature = feature.name(),
                        used = allowance.used,
                        limit = allowance.limit,
                        "refused a turn past the user's feature quota"
                    );
                    return Err(Rejection::new(
                        StatusCode::TOO_MANY_REQUESTS,
                        "feature_quota_exceeded",
                        format!(
                            "You have used all {} of your {} uses; more are available after {}",
                            allowance.limit,
                            feature.name(),
                            reset.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                        ),
                    ));
                }
            }
        } else if crate::features::is_init_path(&path) {
            let mut allowances = Vec::new();
            for feature in crate::features::Feature::ALL {
                if let Some(allowance) = self.allowance(&ready, &user, feature).await? {
                    allowances.push(allowance);
                }
            }
            if !allowances.is_empty() {
                ctx.feature_allowances = Some(allowances);
            }
        }
        Ok(req)
    }

    /// The user's standing on a feature, when their profile caps it.
    async fn allowance(
        &self,
        ready: &Ready,
        user: &PortalUser,
        feature: crate::features::Feature,
    ) -> Result<Option<crate::features::Allowance>, Rejection> {
        let Some(limit) = feature.limit(user) else {
            return Ok(None);
        };
        let since = chrono::Utc::now() - feature.window();
        let (used, oldest) =
            crate::db::feature_usage::usage_since(&ready.db, &user.id, feature.name(), since)
                .await
                .map_err(|error| {
                    warn!(%error, owner = %user.id, "feature usage lookup failed");
                    Rejection::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "database_unavailable",
                        "Failed to check the feature quota",
                    )
                })?;
        Ok(Some(crate::features::Allowance {
            feature,
            limit,
            used,
            oldest,
        }))
    }

    /// The portal user behind a request, if they may use the gateway.
    async fn active_owner(&self, ready: &Ready, owner: &str) -> Result<PortalUser, Rejection> {
        match ready.verify_owner(owner).await {
            Ok(OwnerStatus::Active(user)) => Ok(user),
            Ok(OwnerStatus::Unknown) => Err(Rejection::new(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "Invalid access token",
            )),
            Ok(OwnerStatus::Disabled(_)) => Err(Rejection::new(
                StatusCode::FORBIDDEN,
                "user_inactive",
                "User is disabled",
            )),
            Err(error) => {
                warn!(%error, "portal user lookup failed");
                Err(Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_unavailable",
                    "Failed to verify access token",
                ))
            }
        }
    }

    async fn admit_quota(
        ready: &Ready,
        account_id: &str,
        user: &PortalUser,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, Rejection> {
        use crate::billing::credits::{self, AdmissionError};
        credits::admit(ready, account_id, &user.id, user.weekly_share_percent)
            .await
            .map_err(|error| match error {
                AdmissionError::Exhausted => Rejection::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "upstream_user_quota_exceeded",
                    "Your included allowance is exhausted and no unexpired Credit balance remains",
                ),
                AdmissionError::Unavailable(error) => {
                    warn!(%error, "credit admission lookup failed");
                    Rejection::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "database_unavailable",
                        "Failed to check Credit balance",
                    )
                }
                AdmissionError::SettlementUnavailable => Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "settlement_unavailable",
                    "Credit settlement is unavailable",
                ),
            })
    }

    /// Checks an authenticated request and picks its upstream login.
    ///
    /// `platform` is `None` for requests Codex sends without a User-Agent:
    /// they carry nothing that depends on the device, so any of the
    /// account's logins serves them.
    ///
    /// `api_key` is the owner of a `/v1` API key the OpenAI-compatible
    /// endpoints already checked; it stands in for a Codex token.
    async fn admit(
        &self,
        ctx: &mut RequestContext,
        platform: Option<&str>,
        api_key: Option<crate::responses_api::ApiKeyCaller>,
    ) -> Result<(), Rejection> {
        let token = match &api_key {
            Some(_) => None,
            None => Some(ctx.client_token.clone().ok_or_else(|| {
                Rejection::new(
                    StatusCode::UNAUTHORIZED,
                    "invalid_token",
                    "Missing Authorization bearer token",
                )
            })?),
        };
        let ready = self.runtime.ready().await.map_err(|error| {
            warn!(request_id = %ctx.request_id, %error, "gateway not ready");
            match error {
                NotReady::SetupRequired => Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "setup_required",
                    "Gateway setup has not been completed",
                ),
                NotReady::Database(_) => Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_unavailable",
                    "Failed to verify access token",
                ),
            }
        })?;
        let claims = match (api_key, token) {
            (Some(key), _) => {
                ctx.metadata.insert(META_API_KEY.into(), key.key_id);
                crate::auth::jwt::access_claims(
                    &key.owner,
                    &key.email,
                    "",
                    crate::auth::jwt::now_secs(),
                )
            }
            (None, token) => {
                let claims = ready
                    .sessions
                    .jwt()
                    .verify_access_token(token.as_deref().unwrap_or_default())
                    .map_err(|error| {
                        let message = match error {
                            JwtError::Expired => "Access token has expired",
                            JwtError::Invalid => "Invalid access token",
                        };
                        Rejection::new(StatusCode::UNAUTHORIZED, "invalid_token", message)
                    })?;
                match ready.sessions.is_session_live(&claims.session_id).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(Rejection::new(
                            StatusCode::UNAUTHORIZED,
                            "invalid_token",
                            "Access token has been revoked",
                        ));
                    }
                    Err(error) => {
                        warn!(request_id = %ctx.request_id, %error, "session lookup failed");
                        return Err(Rejection::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "database_unavailable",
                            "Failed to verify access token",
                        ));
                    }
                }
                claims
            }
        };

        let owner = claims.openai_auth.chatgpt_account_id.clone();
        let client_user_id = claims.openai_auth.chatgpt_user_id.clone();
        let client_email = claims
            .openai_profile
            .as_ref()
            .map(|profile| profile.email.clone())
            .unwrap_or_default();
        let client_org = claims.openai_auth.poid.clone().unwrap_or_default();
        ctx.metadata.insert(META_OWNER.into(), owner.clone());
        if let Ok(mut obs) = ctx.observation.lock() {
            obs.owner_user_id = Some(owner.clone());
        }
        let user = self.active_owner(&ready, &owner).await?;

        let account_id = match ready.accounts.assigned_account(&owner).await {
            Ok(Some(account_id)) => account_id,
            Ok(None) => {
                return Err(Rejection::new(
                    StatusCode::FORBIDDEN,
                    "upstream_account_unassigned",
                    "尚未分配上游账号",
                ));
            }
            Err(error) => {
                warn!(%error, "assignment lookup failed");
                return Err(Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_unavailable",
                    "Failed to resolve upstream account",
                ));
            }
        };
        ctx.metadata.insert(META_ACCOUNT.into(), account_id.clone());

        // A voice call draws on the same upstream quota as a Codex turn, so
        // it is refused once the user's share is used up.
        let draws_quota = classify_backend_kind(&ctx.target_path).billable()
            || ctx
                .target_path
                .trim_end_matches('/')
                .ends_with("/codex/realtime/calls");
        if draws_quota {
            let credit_at = Self::admit_quota(&ready, &account_id, &user).await?;
            // Realtime calls do not report token usage through this settlement
            // path, so they cannot be admitted against a dollar wallet.
            if credit_at.is_some() && !classify_backend_kind(&ctx.target_path).billable() {
                return Err(Rejection::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "upstream_user_quota_exceeded",
                    "Included voice allowance is exhausted",
                ));
            }
            if let Ok(mut obs) = ctx.observation.lock() {
                obs.current.credit_admitted_at = credit_at;
            }
        }
        ctx.owner = Some(user);

        let resolved = match platform {
            Some(platform) => ready.accounts.resolve(&account_id, platform).await,
            None => ready.accounts.resolve_any(&account_id).await,
        };
        let row = match resolved {
            Ok(Some(row)) => row,
            Ok(None) => {
                return Err(Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "upstream_account_unavailable",
                    format!(
                        "No upstream login for platform '{}'",
                        platform.unwrap_or("any")
                    ),
                ));
            }
            Err(error) => {
                warn!(%error, "upstream account lookup failed");
                return Err(Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_unavailable",
                    "Failed to resolve upstream account",
                ));
            }
        };
        // A login made for one OS keeps that OS's identity; a generic
        // login presents the client's own OS.
        let identity_platform = match (row.platform(), platform) {
            ("all", Some(platform)) => platform,
            (row_platform, _) => row_platform,
        };
        ctx.metadata
            .insert(META_PLATFORM.to_string(), identity_platform.to_string());
        info!(
            request_id = %ctx.request_id,
            platform = identity_platform,
            email = %row.email,
            "routing request to upstream login"
        );
        ctx.metadata.insert(META_ROW.into(), row.id.clone());
        ctx.upstream_token = Some(row.access_token.clone());
        ctx.upstream_account_id = Some(row.account_id.clone());
        ctx.upstream_client_version = Some(ready.accounts.client.versions.version());
        ctx.upstream_installation_id = Some(crate::client_identity::gateway_installation_id(
            &row.account_id,
            identity_platform,
        ));
        ctx.upstream_platform =
            Some(crate::upstream::identity::platform_family(identity_platform).to_string());
        // The conversation's timezone and date follow the gateway's egress
        // IP, not the user's machine.
        let (timezone, current_date) = self.egress_locale.snapshot();
        ctx.presented_timezone = Some(timezone);
        ctx.presented_current_date = Some(current_date);
        let upstream = upstream_token_identity(&row);
        let endpoint = ProfileEndpoint::of(&ctx.target_path);
        ctx.client_profile = Some(self.client_profile(&ready, ctx, &claims, endpoint).await);
        ctx.identity_swap = vec![
            // `/me` names the personal org after the lowercased user id.
            (
                upstream.user_id.to_ascii_lowercase(),
                client_user_id.to_ascii_lowercase(),
            ),
            (upstream.user_id, client_user_id),
            (row.account_id.clone(), owner),
            (upstream.org_id, client_org),
            (upstream.email, client_email.clone()),
            (row.email.clone(), client_email),
        ];
        Ok(())
    }

    /// Writes one response to the log, the user's spend and the quota share.
    async fn settle(
        &self,
        ready: &Arc<Ready>,
        ctx: &RequestContext,
        response: ResponseObservation,
        status: u16,
        transport_error: Option<&str>,
        client_left: bool,
    ) {
        let Some(owner) = ctx.metadata.get(META_OWNER).cloned() else {
            return;
        };
        let kind = classify_backend_kind(&ctx.target_path);
        // Billing follows the completed model; without a completed event, the
        // requested one.
        let requested_model = response.requested_model.clone();
        let used_model = response.completed_model.clone();
        let model = used_model
            .clone()
            .or_else(|| requested_model.clone())
            .unwrap_or_else(|| "codex-chatgpt".to_string());
        let tokens_info = response
            .usage
            .as_ref()
            .map(|u| u.tokens_info.clone())
            .unwrap_or_default();
        let base_cost = ready.pricing.estimate(Some(&model), &tokens_info);
        let cost = pricing::apply_service_tier(base_cost, response.service_tier(), Some(&model));
        let charge = if kind.billable() {
            cost.unwrap_or_default()
        } else {
            Usd::ZERO
        };
        let status = response.status.unwrap_or(status);
        let success = (200..300).contains(&status);
        let (is_final, end_reason) = match response.terminal {
            Some(Terminal::Completed) => (true, Some("completed")),
            Some(Terminal::Incomplete) => (true, Some("incomplete")),
            Some(Terminal::Failed) => (false, Some("failed")),
            Some(Terminal::Cancelled) => (false, Some("cancelled")),
            None if !success => (false, None),
            None if response.body_complete => (true, Some("completed")),
            None if client_left => (false, Some("client_aborted")),
            None if transport_error.is_some() => (false, Some("upstream_error")),
            None => (false, None),
        };
        let started_at = chrono::Utc::now()
            - chrono::Duration::from_std(response.started_at.elapsed()).unwrap_or_default();
        let settlement_id = uuid::Uuid::new_v4().to_string();
        let credit_charge = response
            .credit_admitted_at
            .filter(|_| kind.billable())
            .and_then(|at| {
                pricing::apply_credit_service_tier(
                    base_cost,
                    response.service_tier(),
                    Some(&model),
                    at,
                )
            });
        let settlement = Settlement {
            settlement_id: settlement_id.clone(),
            intent_id: Some(ctx.request_id.clone()),
            owner_user_id: Some(owner.clone()),
            api_key_id: ctx.metadata.get(META_API_KEY).cloned(),
            is_final: Some(is_final),
            stream_end_reason: end_reason.map(str::to_string),
            path: ctx.target_path.clone(),
            model_id: Some(model),
            requested_model,
            used_model,
            turn_state_len: response.turn_state_len.map(|len| len as i64),
            cache_key: response.cache_key.clone(),
            cache_key_source: response.cache_key_source.map(str::to_string),
            service_tier: response.service_tier().map(str::to_string),
            status_code: Some(status as i64),
            ttfb_ms: response.ttfb_ms.map(|v| v as i64),
            ttft_ms: response.ttft_ms.map(|v| v as i64),
            latency_ms: Some(response.started_at.elapsed().as_millis() as i64),
            tokens_info: Some(serde_json::Value::Object(tokens_info)),
            total_tokens: response
                .usage
                .as_ref()
                .and_then(|u| u.total_tokens)
                .map(|v| v as i64),
            cost,
            credit_charge,
            credit_admitted_at: response.credit_admitted_at.map(|at| at.to_rfc3339()),
            error_code: response.error_code.clone(),
            error_message: response
                .error_message
                .clone()
                .or_else(|| transport_error.map(str::to_string)),
            request_time: crate::db::iso(started_at),
        };
        if response.requested_service_tier.is_some() {
            debug!(
                request_id = %ctx.request_id,
                requested = ?response.requested_service_tier,
                upstream = ?response.upstream_service_tier,
                "service tier of a settled response"
            );
        }
        let account_id = ctx.metadata.get(META_ACCOUNT).cloned();
        if let Err(error) = ready.settlements.enqueue(settlement).await {
            warn!(%error, "failed to queue settlement");
        }
        let ready = ready.clone();
        tokio::spawn(async move {
            if charge.0 > 0
                && let Some(account_id) = account_id
            {
                ready
                    .quota
                    .record(&settlement_id, &account_id, &owner, charge)
                    .await;
            }
        });
    }

    async fn settle_finished(&self, ctx: &RequestContext) {
        let finished = match ctx.observation.lock() {
            Ok(mut obs) => std::mem::take(&mut obs.finished),
            Err(_) => return,
        };
        if finished.is_empty() {
            return;
        }
        if let Ok(ready) = self.runtime.ready().await {
            for response in finished {
                self.settle(&ready, ctx, response, 200, None, false).await;
            }
        }
    }
}

/// The login's ChatGPT user id (`user-…`), personal org id (`org-…`) and
/// email as its ID token states them (the access token as a fallback).
struct UpstreamIdentity {
    user_id: String,
    org_id: String,
    email: String,
}

fn upstream_token_identity(row: &crate::db::accounts::Account) -> UpstreamIdentity {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let claims: Vec<serde_json::Value> = [&row.id_token, &row.access_token]
        .into_iter()
        .filter_map(|token| token.split('.').nth(1))
        .filter_map(|payload| URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect();
    let first = |read: &dyn Fn(&serde_json::Value) -> Option<&str>| {
        claims
            .iter()
            .find_map(|claims| read(claims).filter(|value| !value.is_empty()))
            .unwrap_or_default()
            .to_string()
    };
    let user_id = first(&|claims| {
        let auth = &claims["https://api.openai.com/auth"];
        auth["chatgpt_user_id"]
            .as_str()
            .or_else(|| auth["user_id"].as_str())
    });
    let email = first(&|claims| {
        claims["email"]
            .as_str()
            .or_else(|| claims["https://api.openai.com/profile"]["email"].as_str())
    });
    let org_id = first(&|claims| claims["https://api.openai.com/auth"]["poid"].as_str());
    UpstreamIdentity {
        user_id,
        org_id,
        email,
    }
}

/// ChatGPT endpoints the gateway never relays: the upstream login's
/// payments and automatic top-up, and registering the client's machine as
/// an executor of the login (`/flora/cca/executor`), which would let anyone
/// else using that login send work to it. The newer remote-control enroll,
/// pairing and environment APIs have the same shared-account boundary, as
/// do Codex 0.177's account-scoped Dot messaging rooms and the login's hosted
/// site repositories (`codex git-credential`): neither has a per-user owner
/// the gateway could check, the way it scopes conversations and projects.
fn is_blocked_path(path: &str) -> bool {
    const BLOCKED: [&str; 7] = [
        "/backend-api/payments",
        "/backend-api/subscriptions/auto_top_up",
        "/backend-api/flora/cca/executor",
        "/backend-api/wham/remote/control",
        // The /api/codex alias normalizes to this path.
        "/backend-api/codex/remote/control",
        "/backend-api/messaging",
        "/backend-api/codex/sites/git",
    ];
    let path = path.trim_end_matches('/');
    BLOCKED.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// The ChatGPT MCP endpoint, or a path under it, without an `Authorization`
/// header. Codex only attaches ChatGPT credentials to chatgpt.com, so against
/// the gateway it treats `codex_apps` as a plain OAuth MCP server: it probes
/// the endpoint and its `.well-known` metadata, then opens the session, all
/// without a token. Nothing in these requests identifies the user.
fn is_unauthenticated_mcp(path: &str, headers: &http::HeaderMap) -> bool {
    let path = path.trim_end_matches('/');
    (path.ends_with("/ps/mcp") || path.contains("/ps/mcp/"))
        && !headers.contains_key(http::header::AUTHORIZATION)
}

/// What chatgpt.com answers an MCP request without credentials. The gateway
/// gives the same answer itself instead of relaying the request: the upstream
/// logins' connectors are not shared, and to Codex it means "no OAuth here".
fn unauthenticated_mcp_response() -> Response {
    (
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
        [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        r#"{"message":"no_biscuit_no_service"}"#,
    )
        .into_response()
}

#[async_trait]
impl Interceptor for CustomInterceptor {
    async fn on_request(
        &self,
        ctx: &mut RequestContext,
        req: Request<Body>,
    ) -> Result<RequestAction, Box<dyn std::error::Error + Send + Sync>> {
        if is_unauthenticated_mcp(&ctx.target_path, req.headers()) {
            info!(
                request_id = %ctx.request_id,
                method = %ctx.method,
                path = %ctx.path,
                user_agent = req
                    .headers()
                    .get(http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or(""),
                "answering unauthenticated MCP request locally (451 no_biscuit_no_service)"
            );
            if let Ok(mut obs) = ctx.observation.lock() {
                obs.record_error("no_biscuit_no_service", "MCP request without credentials");
            }
            return Ok(RequestAction::ShortCircuit(unauthenticated_mcp_response()));
        }

        // The upstream login's payments are not the client's to see or
        // change, nor is it to host executors (see `is_blocked_path`).
        if is_blocked_path(&ctx.target_path) {
            if let Ok(mut obs) = ctx.observation.lock() {
                obs.record_error("forbidden", "Blocked by the gateway");
            }
            return Ok(RequestAction::ShortCircuit(auth_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Blocked by the gateway",
            )));
        }

        // A few Codex requests carry no User-Agent at all; anything else
        // must identify its OS. A request built for the OpenAI-compatible
        // API names no machine: the account's Linux login always serves it,
        // as one login keeps upstream's prompt cache of a conversation and
        // turns that alternate between logins lose it.
        let compat = req
            .extensions()
            .get::<crate::responses_api::OpenAiCompatRequest>()
            .cloned();
        let compat_derived_cache_key = compat.as_ref().is_some_and(|c| c.derived_cache_key);
        let platform = match detect_platform(req.headers()) {
            _ if compat.is_some() => Some(OPENAI_COMPAT_PLATFORM),
            Some(platform) => Some(platform.served_by()),
            None if !req.headers().contains_key(http::header::USER_AGENT) => None,
            None => {
                return Ok(RequestAction::ShortCircuit(auth_error(
                    StatusCode::UNAUTHORIZED,
                    "invalid_token",
                    "Invalid access token",
                )));
            }
        };
        if let Some(platform) = platform {
            ctx.metadata
                .insert(META_PLATFORM.to_string(), platform.to_string());
        }
        debug!(
            request_id = %ctx.request_id,
            method = %ctx.method,
            path = %ctx.path,
            platform = platform.unwrap_or(""),
            "CustomInterceptor: on_request hook"
        );

        let api_key = compat.and_then(|compat| compat.api_key);
        if let Err(rejection) = self.admit(ctx, platform, api_key).await {
            if let Ok(mut obs) = ctx.observation.lock() {
                obs.record_error(rejection.code, &rejection.message);
            }
            return Ok(RequestAction::ShortCircuit(rejection.response()));
        }
        let req = self.keep_upstream_profile(ctx, req);
        let req = match self.scope_conversations(ctx, req).await {
            Ok(req) => req,
            Err(rejection) => {
                if let Ok(mut obs) = ctx.observation.lock() {
                    obs.record_error(rejection.code, &rejection.message);
                }
                return Ok(RequestAction::ShortCircuit(
                    rejection.conversation_response(),
                ));
            }
        };

        // The requested model and tier of an HTTP response are only in the
        // request; the routing hint carries them (a WebSocket turn brings its
        // own in `response.create`).
        if let Some(tier) = routing_hint_field(req.headers(), "tier")
            && let Ok(mut obs) = ctx.observation.lock()
        {
            obs.set_requested_service_tier(tier);
        }
        if let Some(model) = routing_hint_field(req.headers(), "model").map(str::to_string)
            && let Ok(mut obs) = ctx.observation.lock()
        {
            obs.set_requested_model(&model);
        }
        if let Some(session) = req
            .headers()
            .get("session-id")
            .and_then(|value| value.to_str().ok())
            && let Ok(mut obs) = ctx.observation.lock()
        {
            let source = if compat_derived_cache_key {
                "gateway"
            } else {
                "client"
            };
            obs.set_cache_key(session, source);
        }

        Ok(RequestAction::Forward(req))
    }

    async fn on_response(
        &self,
        ctx: &RequestContext,
        resp: Response,
    ) -> Result<Response, Box<dyn std::error::Error + Send + Sync>> {
        // A turn upstream took counts against the features it asked for.
        if resp.status().is_success()
            && !ctx.requested_features.is_empty()
            && let (Some(owner), Some(account_id)) = (
                ctx.metadata.get(META_OWNER).cloned(),
                ctx.metadata.get(META_ACCOUNT).cloned(),
            )
        {
            let runtime = Arc::clone(&self.runtime);
            let features = ctx.requested_features.clone();
            let conversation_id = ctx.turn_conversation_id.clone();
            tokio::spawn(async move {
                let Ok(ready) = runtime.ready().await else {
                    return;
                };
                for feature in features {
                    if let Err(error) = crate::db::feature_usage::record(
                        &ready.db,
                        &owner,
                        &account_id,
                        feature.name(),
                        conversation_id.as_deref(),
                    )
                    .await
                    {
                        warn!(%error, owner, feature = feature.name(), "recording a feature use failed");
                    }
                }
            });
        }
        if let Ok(mut obs) = ctx.observation.lock() {
            if let Some(content_type) = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
            {
                if content_type.contains("text/event-stream") {
                    obs.is_sse = Some(true);
                } else if content_type.contains("json") {
                    obs.is_sse = Some(false);
                }
            }
            // The upstream `openai-model` header names the model that served
            // the request, the used model even for a header-only response.
            if let Some(model) = resp
                .headers()
                .get("openai-model")
                .and_then(|v| v.to_str().ok())
                && !model.is_empty()
            {
                obs.current
                    .completed_model
                    .get_or_insert_with(|| model.to_string());
            }
            // A turn state arrives as a response header, in the metadata
            // event, or both; the log records its length whichever way it
            // came.
            if let Some(state) = resp
                .headers()
                .get(TURN_STATE_HEADER)
                .and_then(|value| value.to_str().ok())
                .filter(|state| !state.is_empty())
            {
                obs.current.turn_state_len = Some(state.len());
            }
        }
        Ok(resp)
    }

    fn on_response_chunk(&self, ctx: &RequestContext, chunk: &[u8]) {
        if let Ok(mut obs) = ctx.observation.lock() {
            obs.ingest_chunk(chunk);
        }
        let found = ctx.id_scan.as_ref().and_then(|scan| {
            let mut scan = scan.lock().ok()?;
            Some((scan.kind(), scan.push(chunk)?))
        });
        if let (Some((kind, conversation_id)), Some(owner), Some(account_id)) = (
            found,
            ctx.metadata.get(META_OWNER).cloned(),
            ctx.metadata.get(META_ACCOUNT).cloned(),
        ) {
            let runtime = Arc::clone(&self.runtime);
            let request_id = ctx.request_id.clone();
            tokio::spawn(async move {
                let Ok(ready) = runtime.ready().await else {
                    return;
                };
                match crate::db::conversations::bind(
                    &ready.db,
                    kind,
                    &conversation_id,
                    &owner,
                    &account_id,
                )
                .await
                {
                    Ok(crate::db::conversations::Ownership::Own) => {}
                    Ok(ownership) => warn!(
                        %request_id, owner, conversation_id, ?ownership,
                        "a response names a conversation or project bound to someone else"
                    ),
                    Err(error) => warn!(
                        %request_id, %error, conversation_id,
                        "binding a new conversation failed"
                    ),
                }
            });
        }
    }

    async fn on_ws_client_message(
        &self,
        ctx: &RequestContext,
        msg: WsMessage,
    ) -> Result<WsAction, Box<dyn std::error::Error + Send + Sync>> {
        let WsMessage::Text(text) = &msg else {
            return Ok(WsAction::Forward(msg));
        };
        let starts_response = match ctx.observation.lock() {
            Ok(mut obs) => obs.ingest_client_text(text).is_some_and(|value| {
                value.get("type").and_then(|t| t.as_str()) == Some("response.create")
            }),
            Err(_) => false,
        };
        if !starts_response {
            return Ok(WsAction::Forward(msg));
        }
        // Every turn re-checks the user: a long-lived socket must not
        // outlive a disable, a spent quota or an exhausted share.
        let (Some(owner), Ok(ready)) = (ctx.metadata.get(META_OWNER), self.runtime.ready().await)
        else {
            return Ok(WsAction::Forward(msg));
        };
        let rejection = match self.active_owner(&ready, owner).await {
            Err(rejection) => Some(rejection),
            Ok(user) => match ctx.metadata.get(META_ACCOUNT) {
                Some(account_id) if classify_backend_kind(&ctx.target_path).billable() => {
                    match Self::admit_quota(&ready, account_id, &user).await {
                        Ok(at) => {
                            if let Ok(mut obs) = ctx.observation.lock() {
                                obs.current.credit_admitted_at = at;
                            }
                            None
                        }
                        Err(rejection) => Some(rejection),
                    }
                }
                _ => None,
            },
        };
        let Some(rejection) = rejection else {
            return Ok(WsAction::Forward(msg));
        };
        if let Ok(mut obs) = ctx.observation.lock() {
            obs.record_error(rejection.code, &rejection.message);
            obs.current.status = Some(rejection.status.as_u16());
            obs.current.terminal = Some(Terminal::Failed);
            let refused = std::mem::replace(
                &mut obs.current,
                ResponseObservation::new(std::time::Instant::now()),
            );
            obs.finished.push(refused);
        }
        self.settle_finished(ctx).await;
        Ok(WsAction::Reply(rejection.ws_event()))
    }

    async fn on_ws_upstream_message(
        &self,
        ctx: &RequestContext,
        msg: WsMessage,
    ) -> Result<WsAction, Box<dyn std::error::Error + Send + Sync>> {
        if let WsMessage::Text(text) = &msg
            && let Ok(mut obs) = ctx.observation.lock()
        {
            obs.ingest_text(text);
        }
        self.settle_finished(ctx).await;
        Ok(WsAction::Forward(msg))
    }

    async fn on_upstream_unauthorized(&self, ctx: &mut RequestContext) -> bool {
        let (Some(row_id), Some(token)) = (
            ctx.metadata.get(META_ROW).cloned(),
            ctx.upstream_token.clone(),
        ) else {
            return false;
        };
        let Ok(ready) = self.runtime.ready().await else {
            return false;
        };
        match ready.accounts.refresh(&row_id, &token).await {
            Ok(row) if row.access_token != token => {
                ctx.upstream_token = Some(row.access_token);
                true
            }
            Ok(_) => false,
            Err(error) => {
                warn!(request_id = %ctx.request_id, %error, "upstream token refresh failed");
                false
            }
        }
    }

    async fn on_request_finish(
        &self,
        ctx: &RequestContext,
        status_code: Option<u16>,
        error: Option<&str>,
    ) {
        info!(
            request_id = %ctx.request_id,
            path = %ctx.path,
            platform = ctx.metadata.get(META_PLATFORM).map(String::as_str).unwrap_or(""),
            status = ?status_code,
            duration_ms = ctx.started_at.elapsed().as_millis(),
            error = ?error,
            "Request finished"
        );

        // Only the two apps' turns — Codex Responses and ChatGPT
        // conversations — are logged and settled. The rest (image generation,
        // search, analytics events, plugins, models, the MCP handshake, usage
        // polls) must not fill the request log.
        if !classify_backend_kind(&ctx.target_path).logged() {
            return;
        }

        let (responses, websocket, client_left) = {
            let Ok(mut obs) = ctx.observation.lock() else {
                return;
            };
            if obs.settled {
                return;
            }
            obs.settled = true;
            obs.finish_body();
            let websocket = obs.websocket;
            let client_left = !websocket && !obs.upstream_complete && ctx.upstream_token.is_some();
            let mut responses = obs.take_all();
            if responses.is_empty() && !websocket {
                // Rejected before reaching upstream, or an empty body.
                responses.push(std::mem::replace(
                    &mut obs.current,
                    ResponseObservation::new(ctx.started_at),
                ));
            }
            (responses, websocket, client_left)
        };
        if !ctx.metadata.contains_key(META_OWNER) || responses.is_empty() {
            return;
        }
        let Ok(ready) = self.runtime.ready().await else {
            return;
        };
        let status = if websocket {
            200
        } else {
            status_code.unwrap_or(502)
        };
        for response in responses {
            self.settle(&ready, ctx, response, status, error, client_left)
                .await;
        }
    }
}

/// A field (`model`, `tier`) of the `x-codex-routing-hint:
/// model=<m>[;tier=<t>]` request header, which Codex sends on every
/// Responses request.
fn routing_hint_field<'a>(headers: &'a http::HeaderMap, key: &str) -> Option<&'a str> {
    headers
        .get("x-codex-routing-hint")
        .and_then(|value| value.to_str().ok())
        .and_then(|hint| {
            hint.split(';').find_map(|part| {
                let (name, value) = part.split_once('=')?;
                let value = value.trim();
                (name.trim() == key && !value.is_empty()).then_some(value)
            })
        })
}

pub(crate) fn auth_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = serde_json::json!({
        "error": {
            "message": message,
            "type": "invalid_request_error",
            "code": code,
        }
    });
    (
        status,
        [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        body.to_string(),
    )
        .into_response()
}
