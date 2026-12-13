use super::codex_login::CodexLogin;
use super::{agents::AgentManager, selection::Agent};
use crate::config::Config;
use crate::models::account::QuotaGroupInfo;
use crate::models::Account;
use crate::oauth::GoogleOAuth;
use crate::proxy::token_manager::TokenManager;
use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware,
    response::{Html, IntoResponse, Json, Response},
    routing::{any, get, post},
    Router,
};
use base64::Engine;
use futures_util::StreamExt;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, Semaphore};
use tower_http::cors::{AllowOrigin, CorsLayer};

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub token_manager: TokenManager,
    pub agents: Arc<AgentManager>,
    codex_login: Arc<CodexLogin>,
    pub http_client: reqwest::Client,
    oauth_flows: Arc<Mutex<HashMap<String, OAuthFlow>>>,
    completed_flows: Arc<Mutex<HashMap<String, CompletedFlow>>>,
    failed_flows: Arc<Mutex<HashMap<String, FailedFlow>>>,
    tunnel_limit: Arc<Semaphore>,
    refresh_gate: Arc<Semaphore>,
    browser_bootstraps: Arc<Mutex<HashMap<[u8; 32], Instant>>>,
    browser_sessions: Arc<Mutex<HashMap<[u8; 32], Instant>>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct OAuthFlow {
    redirect_uri: String,
    code_verifier: String,
    expires_at_epoch: i64,
}

#[derive(Clone, Serialize, Deserialize)]
struct CompletedFlow {
    email: String,
    completed_at_epoch: i64,
}

#[derive(Clone, Serialize, Deserialize)]
struct FailedFlow {
    error: String,
    failed_at_epoch: i64,
}

fn load_pending_oauth_flows(data_dir: &std::path::Path) -> HashMap<String, OAuthFlow> {
    let path = data_dir.join("oauth_pending.json");
    if !path.exists() {
        return HashMap::new();
    }
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            if let Ok(flows) = serde_json::from_str::<HashMap<String, OAuthFlow>>(&content) {
                let now = chrono::Utc::now().timestamp();
                flows.into_iter().filter(|(_, f)| f.expires_at_epoch > now).collect()
            } else {
                HashMap::new()
            }
        }
        Err(_) => HashMap::new(),
    }
}

fn save_pending_oauth_flows(data_dir: &std::path::Path, flows: &HashMap<String, OAuthFlow>) {
    let path = data_dir.join("oauth_pending.json");
    let now = chrono::Utc::now().timestamp();
    let valid: HashMap<_, _> = flows
        .iter()
        .filter(|(_, f)| f.expires_at_epoch > now)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if valid.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else if let Ok(data) = serde_json::to_vec(&valid) {
        let _ = crate::storage::secure_file::atomic_write(&path, &data, 0o600);
    }
}

#[derive(Serialize)]
struct PublicAccount {
    id: String,
    email: String,
    expires_at: chrono::DateTime<chrono::Utc>,
    custom_label: Option<String>,
    plan_name: Option<String>,
    quota_percentage: Option<f64>,
    checked_at: Option<chrono::DateTime<chrono::Utc>>,
    error: Option<String>,
    quota_groups: Vec<QuotaGroupInfo>,
    is_active: bool,
    rate_limit_until: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<&Account> for PublicAccount {
    fn from(account: &Account) -> Self {
        let fresh = account.has_fresh_quota();
        let error = account.last_error.clone().or_else(|| {
            (!fresh).then(|| "Quota chưa có hoặc cần làm mới".into())
        });
        Self {
            id: account.id.clone(),
            email: account.email.clone(),
            expires_at: account.expires_at,
            custom_label: account.custom_label.clone(),
            plan_name: account.plan_name.clone(),
            quota_percentage: fresh.then_some(account.quota_percentage),
            checked_at: account.quota_checked_at,
            error,
            quota_groups: account.quota_groups.clone(),
            is_active: account.is_active,
            rate_limit_until: account.rate_limit_until,
        }
    }
}

pub struct Server;

/// Authentication middleware: validates Bearer token on protected routes.
/// Public routes (admin UI, OAuth callback) are excluded.
async fn require_auth(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();

    // Public routes that don't require authentication
    if path == "/"
        || path == "/admin"
        || path == "/api/health"
        || path == "/api/accounts/oauth/callback"
        || path == "/api/session/exchange"
    {
        return next.run(req).await;
    }

    let is_connect = req.method() == axum::http::Method::CONNECT;
    let master_credential_is_valid =
        has_valid_master_credential(req.headers(), is_connect, &state.config.master_key);
    let browser_session_is_allowed = browser_session_can_authorize(req.method(), &path);
    let session_is_valid = if master_credential_is_valid || !browser_session_is_allowed {
        false
    } else {
        validate_browser_session(req.headers(), &state).await
    };

    if master_credential_is_valid || session_is_valid {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "Invalid or missing API key",
                "hint": "Use Authorization: Bearer <master-key>, or Proxy-Authorization for CONNECT"
            })),
        )
            .into_response()
    }
}

fn browser_session_can_authorize(method: &axum::http::Method, path: &str) -> bool {
    method != axum::http::Method::CONNECT
        && path.starts_with("/api/")
        && path != "/api/session/bootstrap"
}

fn has_valid_master_credential(headers: &HeaderMap, is_connect: bool, expected: &str) -> bool {
    bearer_header_matches(headers, header::AUTHORIZATION, expected)
        || (is_connect
            && bearer_header_matches(
                headers,
                HeaderName::from_static("proxy-authorization"),
                expected,
            ))
}

fn bearer_header_matches(headers: &HeaderMap, header_name: HeaderName, expected: &str) -> bool {
    headers
        .get(header_name)
        .and_then(|value| value.to_str().ok())
        .and_then(|authorization| authorization.strip_prefix("Bearer "))
        .map(|token| constant_time_token_matches(token, expected))
        .unwrap_or(false)
}

async fn validate_browser_session(headers: &HeaderMap, state: &AppState) -> bool {
    let Some(token) = cookie_value(headers, "aam_session") else {
        return false;
    };
    let fingerprint = token_fingerprint(&token);
    let now = Instant::now();
    let mut sessions = state.browser_sessions.lock().await;
    sessions.retain(|_, expires_at| *expires_at > now);
    sessions.contains_key(&fingerprint)
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then(|| value.to_string()))
}

fn token_fingerprint(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn constant_time_token_matches(provided: &str, expected: &str) -> bool {
    let provided_hash = Sha256::digest(provided.as_bytes());
    let expected_hash = Sha256::digest(expected.as_bytes());
    bool::from(provided_hash.ct_eq(&expected_hash))
}

impl Server {
    pub async fn run(config: Config, token_manager: TokenManager) -> anyhow::Result<()> {
        let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()?;

        let initial_oauth_flows = load_pending_oauth_flows(&config.data_dir);
        let state = AppState {
            codex_login: Arc::new(CodexLogin::new(config.data_dir.clone())),
            agents: Arc::new(AgentManager::new(
                &config.data_dir,
                token_manager.settings.clone(),
            )?),
            config: config.clone(),
            token_manager,
            http_client,
            oauth_flows: Arc::new(Mutex::new(initial_oauth_flows)),
            completed_flows: Arc::new(Mutex::new(HashMap::new())),
            failed_flows: Arc::new(Mutex::new(HashMap::new())),
            tunnel_limit: Arc::new(Semaphore::new(16)),
            refresh_gate: Arc::new(Semaphore::new(1)),
            browser_bootstraps: Arc::new(Mutex::new(HashMap::new())),
            browser_sessions: Arc::new(Mutex::new(HashMap::new())),
        };
        let allowed_origins = [
            format!("http://127.0.0.1:{}", config.port).parse::<HeaderValue>()?,
            format!("http://localhost:{}", config.port).parse::<HeaderValue>()?,
        ];

        let app = Router::new()
            .route("/", get(handle_admin_ui))
            .route("/admin", get(handle_admin_ui))
            .route(
                "/api/agents/settings",
                get(handle_agent_settings).post(handle_set_agent_settings),
            )
            .route("/api/agents/accounts", get(handle_native_accounts))
            .route("/api/agents/import", post(handle_native_import))
            .route("/api/agents/codex/login", get(handle_codex_login_status).post(handle_codex_login_start))
            .route("/api/agents/codex/login/cancel", post(handle_codex_login_cancel))
            .route("/api/agents/switch", post(handle_native_switch))
            .route("/api/agents/delete", post(handle_native_delete))
            .route("/api/agents/refresh", post(handle_agent_refresh))
            .route("/api/accounts", get(handle_list_accounts))
            .route("/api/health", get(handle_health))
            .route(
                "/api/session/bootstrap",
                post(handle_create_browser_bootstrap),
            )
            .route(
                "/api/session/exchange",
                post(handle_exchange_browser_session),
            )
            .route("/api/accounts/add", post(handle_add_account))
            .route("/api/accounts/delete", post(handle_delete_account))
            .route("/api/accounts/switch", post(handle_switch_account))
            .route(
                "/api/accounts/auto-select",
                post(handle_auto_select_highest_gemini),
            )
            .route("/api/accounts/reset", post(handle_reset_cooldowns))
            .route("/api/accounts/oauth/start", get(handle_oauth_start))
            .route("/api/accounts/oauth/status", get(handle_oauth_status))
            .route("/api/accounts/oauth/callback", get(handle_oauth_callback))
            .route(
                "/api/preference",
                get(handle_get_preference).post(handle_set_preference),
            )
            .route("/v1internal/*path", any(handle_passthrough_forwarding))
            .fallback(any(handle_passthrough_forwarding))
            .layer(middleware::from_fn_with_state(state.clone(), require_auth))
            .layer(
                CorsLayer::new()
                    .allow_origin(AllowOrigin::list(allowed_origins))
                    .allow_methods(tower_http::cors::Any)
                    .allow_headers(tower_http::cors::Any),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind(addr).await?;

        // Background quota auto-refresher & auto-synchronizer (runs on startup and every 30s)
        let tm_bg = state.token_manager.clone();
        let client_bg = state.http_client.clone();
        let refresh_gate_bg = state.refresh_gate.clone();
        let antigravity_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let Ok(_permit) = refresh_gate_bg.clone().acquire_owned().await else {
                    return;
                };
                tm_bg.refresh_quotas(&client_bg).await;
                // Automatically keep the best quota account for active model synchronized into OS Keyring and IDE DB
                let _ = tm_bg.auto_select_if_enabled().await;
            }
        });

        let native_manager = state.agents.clone();
        let native_client = state.http_client.clone();
        let native_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                native_manager.refresh(&native_client).await;
            }
        });
        tracing::info!("Agent relay đang chạy tại http://{}", addr);
        let result = axum::serve(listener, app).await;
        antigravity_task.abort();
        native_task.abort();
        result?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct AgentQuery {
    agent: Agent,
}

#[derive(Deserialize)]
struct AgentSettingRequest {
    agent: Agent,
    enabled: bool,
}

async fn handle_agent_settings(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.token_manager.settings.flags.lock().await.clone())
}

fn agent_result(result: anyhow::Result<()>) -> Response {
    match result {
        Ok(()) => (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_set_agent_settings(
    State(state): State<AppState>,
    Json(payload): Json<AgentSettingRequest>,
) -> Response {
    let result = state
        .token_manager
        .settings
        .set(payload.agent, payload.enabled)
        .await;
    if result.is_ok() && payload.enabled {
        if payload.agent == Agent::Antigravity {
            let _ = state.token_manager.auto_select_if_enabled().await;
        } else {
            let _ = state.agents.auto_select(payload.agent).await;
        }
    }
    agent_result(result)
}

async fn handle_native_accounts(
    State(state): State<AppState>,
    Query(query): Query<AgentQuery>,
) -> Response {
    match state.agents.list(query.agent).await {
        Ok(accounts) => Json(accounts).into_response(),
        Err(e) => agent_result(Err(e)),
    }
}

async fn handle_codex_login_start(State(state): State<AppState>) -> Response {
    match state
        .codex_login
        .start(state.agents.clone(), state.http_client.clone())
        .await
    {
        Ok(status) => ([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response(),
        Err(e) => agent_result(Err(e)),
    }
}

async fn handle_codex_login_status(State(state): State<AppState>) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(state.codex_login.status().await)).into_response()
}

#[derive(Deserialize)]
struct CancelCodexLogin { id: String }
async fn handle_codex_login_cancel(State(state): State<AppState>, Json(payload): Json<CancelCodexLogin>) -> Response {
    agent_result(state.codex_login.cancel(&payload.id).await)
}

#[derive(Deserialize)]
struct NativeImportRequest {
    agent: Agent,
    email: String,
    credentials: Option<serde_json::Value>,
}

async fn handle_native_import(
    State(state): State<AppState>,
    Json(payload): Json<NativeImportRequest>,
) -> Response {
    let result = state
        .agents
        .import(payload.agent, payload.email, payload.credentials)
        .await;
    if result.is_ok() {
        spawn_native_refresh(&state);
    }
    agent_result(result)
}

#[derive(Deserialize)]
struct NativeAccountRequest {
    agent: Agent,
    account_id: String,
}

async fn handle_native_switch(
    State(state): State<AppState>,
    Json(payload): Json<NativeAccountRequest>,
) -> Response {
    match state
        .agents
        .switch(payload.agent, &payload.account_id)
        .await
    {
        Ok(report) => (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "message": report.message,
                "warnings": report.warnings,
            })),
        )
            .into_response(),
        Err(e) => agent_result(Err(e)),
    }
}

async fn handle_native_delete(
    State(state): State<AppState>,
    Json(payload): Json<NativeAccountRequest>,
) -> Response {
    agent_result(
        state
            .agents
            .delete(payload.agent, &payload.account_id)
            .await,
    )
}

fn spawn_native_refresh(state: &AppState) {
    let agents = state.agents.clone();
    let client = state.http_client.clone();
    tokio::spawn(async move {
        agents.refresh(&client).await;
    });
}

async fn handle_agent_refresh(
    State(state): State<AppState>,
    Json(query): Json<AgentQuery>,
) -> Response {
    if query.agent == Agent::Antigravity {
        spawn_quota_refresh(&state, true);
    } else {
        spawn_native_refresh(&state);
    }
    (StatusCode::ACCEPTED, Json(json!({"status": "ok"}))).into_response()
}

async fn handle_admin_ui() -> Response {
    let nonce = random_urlsafe(24);
    let html = crate::proxy::ui::get_admin_ui_html()
        .replace("{{CSP_NONCE}}", &nonce)
        .replace("{{ADMIN_CSS}}", include_str!("admin.css"));
    secure_html_response(html, &nonce)
}

async fn handle_list_accounts(State(state): State<AppState>) -> impl IntoResponse {
    let accounts = state.token_manager.list_accounts().await;
    let public_accounts: Vec<PublicAccount> = accounts.iter().map(PublicAccount::from).collect();
    (StatusCode::OK, Json(public_accounts))
}

async fn handle_health() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("x-agent-relay", "1"), ("x-antigravity-relay", "1")],
        Json(json!({ "service": "agent-relay" })),
    )
}

async fn handle_create_browser_bootstrap(State(state): State<AppState>) -> impl IntoResponse {
    let token = random_urlsafe(32);
    let now = Instant::now();
    let mut bootstraps = state.browser_bootstraps.lock().await;
    bootstraps.retain(|_, expires_at| *expires_at > now);
    if bootstraps.len() >= 32 {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "Too many pending browser sessions" })),
        )
            .into_response();
    }
    bootstraps.insert(token_fingerprint(&token), now + Duration::from_secs(90));
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "bootstrap_token": token, "expires_in": 90 })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct BrowserSessionExchange {
    bootstrap_token: String,
}

async fn handle_exchange_browser_session(
    State(state): State<AppState>,
    Json(payload): Json<BrowserSessionExchange>,
) -> impl IntoResponse {
    if payload.bootstrap_token.len() > 128 || payload.bootstrap_token.is_empty() {
        return (StatusCode::BAD_REQUEST, "Invalid browser bootstrap token").into_response();
    }

    let now = Instant::now();
    let fingerprint = token_fingerprint(&payload.bootstrap_token);
    let is_valid = {
        let mut bootstraps = state.browser_bootstraps.lock().await;
        bootstraps.retain(|_, expires_at| *expires_at > now);
        bootstraps.remove(&fingerprint).is_some()
    };
    if !is_valid {
        return (
            StatusCode::UNAUTHORIZED,
            "Invalid or expired browser bootstrap token",
        )
            .into_response();
    }

    let session_token = random_urlsafe(32);
    let mut sessions = state.browser_sessions.lock().await;
    sessions.retain(|_, expires_at| *expires_at > now);
    if sessions.len() >= 128 {
        if let Some(oldest) = sessions
            .iter()
            .min_by_key(|(_, expires_at)| **expires_at)
            .map(|(key, _)| *key)
        {
            sessions.remove(&oldest);
        }
    }
    sessions.insert(
        token_fingerprint(&session_token),
        now + Duration::from_secs(12 * 60 * 60),
    );
    drop(sessions);

    let cookie = format!(
        "aam_session={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=43200",
        session_token
    );
    let mut response = (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "status": "ok" })),
    )
        .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("generated session cookie is valid"),
    );
    response
}

async fn handle_reset_cooldowns(State(state): State<AppState>) -> impl IntoResponse {
    state.token_manager.reset_cooldowns().await;
    tracing::info!("[TokenManager] Cooldowns reset for all accounts in pool");
    (
        StatusCode::OK,
        Json(json!({ "status": "ok", "message": "All account cooldowns reset" })),
    )
}

#[derive(Deserialize)]
struct DeleteAccountRequest {
    account_id: String,
}

async fn handle_delete_account(
    State(state): State<AppState>,
    Json(payload): Json<DeleteAccountRequest>,
) -> impl IntoResponse {
    match state
        .token_manager
        .delete_account(&payload.account_id)
        .await
    {
        Ok(email) => (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "message": format!("Đã xóa tài khoản {}", email)
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SwitchAccountRequest {
    account_id: String,
}

async fn handle_switch_account(
    State(state): State<AppState>,
    Json(payload): Json<SwitchAccountRequest>,
) -> impl IntoResponse {
    match state
        .token_manager
        .switch_account(&payload.account_id)
        .await
    {
        Ok(acc) => (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "message": format!("Switched active account to {}", acc.email),
                "account": PublicAccount::from(&acc)
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct AutoSelectRequest {
    model: Option<String>,
    conversation: Option<String>,
    #[serde(default)]
    if_enabled: bool,
}

async fn handle_auto_select_highest_gemini(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let payload: Option<AutoSelectRequest> = if !body.is_empty() {
        serde_json::from_slice(&body).ok()
    } else {
        None
    };

    let target_category = if let Some(ref model) = payload.as_ref().and_then(|p| p.model.as_ref()) {
        state.token_manager.model_detector.record_cli_model_hint(model);
        crate::proxy::model_detector::TargetModelCategory::from_model_name(model)
    } else if let Some(ref conv_id) = payload.as_ref().and_then(|p| p.conversation.as_ref()) {
        state
            .token_manager
            .model_detector
            .record_conversation_hint(conv_id)
            .unwrap_or_else(|| state.token_manager.model_detector.get_effective_category())
    } else {
        state.token_manager.model_detector.get_effective_category()
    };

    let selected = if payload.as_ref().is_some_and(|p| p.if_enabled) {
        state.token_manager.select_best_account_for_category_if_enabled(target_category).await
    } else {
        state.token_manager.select_best_account_for_category(target_category).await.map(Some)
    };

    match selected {
        Ok(Some((acc, cat))) => {
            (
                StatusCode::OK,
                Json(json!({
                    "status": "ok",
                    "category": cat.display_name(),
                    "account": acc.email,
                    "message": format!("Tự động chuyển sang tài khoản {} có hạn ngạch {} cao nhất", acc.email, cat.display_name()),
                    "data": PublicAccount::from(&acc)
                })),
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::OK,
            Json(json!({ "status": "skipped", "message": "Chế độ tự động chọn đang tắt" })),
        ).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SetPreferenceRequest {
    preference: crate::proxy::model_detector::RoutingPreference,
}

async fn handle_get_preference(State(state): State<AppState>) -> impl IntoResponse {
    let info = state.token_manager.get_model_detector().get_state();
    (StatusCode::OK, Json(info))
}

async fn handle_set_preference(
    State(state): State<AppState>,
    Json(payload): Json<SetPreferenceRequest>,
) -> impl IntoResponse {
    let detector = state.token_manager.get_model_detector();
    let updated = detector.set_preference(payload.preference);
    let _ = state.token_manager.auto_select_if_enabled().await;
    (StatusCode::OK, Json(updated))
}

#[derive(Deserialize)]
struct AddAccountRequest {
    email: String,
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

async fn handle_add_account(
    State(state): State<AppState>,
    Json(payload): Json<AddAccountRequest>,
) -> impl IntoResponse {
    if let Err(error) = validate_account_input(&payload) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response();
    }

    let refresh_token = payload.refresh_token.unwrap_or_default();
    let expires_in = payload.expires_in.unwrap_or(3600).clamp(60, 604_800);
    let account = Account::new(
        payload.email.trim().to_string(),
        payload.access_token,
        refresh_token,
        expires_in,
    );

    if let Err(e) = state.token_manager.add_account(account.clone()).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    spawn_quota_refresh(&state, false);

    (
        StatusCode::OK,
        Json(json!({ "status": "success", "account": PublicAccount::from(&account) })),
    )
        .into_response()
}

async fn handle_oauth_start(State(state): State<AppState>) -> impl IntoResponse {
    let redirect_uri = format!(
        "http://127.0.0.1:{}/api/accounts/oauth/callback",
        state.config.port
    );
    let oauth_state = random_urlsafe(32);
    let code_verifier = random_urlsafe(32);
    let code_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(code_verifier.as_bytes()));

    {
        let mut flows = state.oauth_flows.lock().await;
        let now = chrono::Utc::now().timestamp();
        flows.retain(|_, flow| flow.expires_at_epoch > now);
        if flows.len() >= 128 {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "error": "Too many pending OAuth flows" })),
            )
                .into_response();
        }
        flows.insert(
            oauth_state.clone(),
            OAuthFlow {
                redirect_uri: redirect_uri.clone(),
                code_verifier,
                expires_at_epoch: now + 600,
            },
        );
        save_pending_oauth_flows(&state.config.data_dir, &flows);
    }

    let auth_url = GoogleOAuth::build_auth_url(&redirect_uri, &oauth_state, &code_challenge);
    (
        StatusCode::OK,
        Json(json!({
            "auth_url": auth_url,
            "redirect_uri": redirect_uri,
            "state": oauth_state,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct OAuthStatusQuery {
    state: String,
}

async fn handle_oauth_status(
    State(state): State<AppState>,
    Query(query): Query<OAuthStatusQuery>,
) -> impl IntoResponse {
    let state_key = &query.state;
    // 1. Kiểm tra phiên đã thành công
    {
        let completed = state.completed_flows.lock().await;
        if let Some(flow) = completed.get(state_key) {
            return Json(json!({
                "status": "completed",
                "email": flow.email,
            }))
            .into_response();
        }
    }
    // 2. Kiểm tra phiên thất bại
    {
        let failed = state.failed_flows.lock().await;
        if let Some(flow) = failed.get(state_key) {
            return Json(json!({
                "status": "failed",
                "message": flow.error,
            }))
            .into_response();
        }
    }
    // 3. Kiểm tra phiên đang chờ
    let now = chrono::Utc::now().timestamp();
    {
        let flows = state.oauth_flows.lock().await;
        if let Some(flow) = flows.get(state_key) {
            if flow.expires_at_epoch > now {
                return Json(json!({ "status": "pending" })).into_response();
            }
        }
    }
    let disk_flows = load_pending_oauth_flows(&state.config.data_dir);
    if let Some(flow) = disk_flows.get(state_key) {
        if flow.expires_at_epoch > now {
            return Json(json!({ "status": "pending" })).into_response();
        }
    }

    Json(json!({
        "status": "expired",
        "message": "Phiên xác thực đã hết hạn hoặc không tìm thấy",
    }))
    .into_response()
}

#[derive(Deserialize)]
struct OAuthCallbackQuery {
    code: Option<String>,
    error: Option<String>,
    state: Option<String>,
}

async fn handle_oauth_callback(
    State(state): State<AppState>,
    Query(query): Query<OAuthCallbackQuery>,
) -> impl IntoResponse {
    let oauth_state = match query.state.as_deref() {
        Some(value) if !value.is_empty() => value,
        _ => return (StatusCode::BAD_REQUEST, "Missing OAuth state").into_response(),
    };

    // 1. Nếu phiên OAuth này đã hoàn thành trước đó (ví dụ do tải lại trang hoặc prefetch), hiển thị trang thành công ngay
    {
        let completed = state.completed_flows.lock().await;
        if let Some(flow) = completed.get(oauth_state) {
            let nonce = random_urlsafe(24);
            return secure_html_response(render_oauth_success_html(&flow.email, &nonce), &nonce);
        }
    }

    let flow = {
        let mut flows = state.oauth_flows.lock().await;
        let now = chrono::Utc::now().timestamp();
        flows.retain(|_, flow| flow.expires_at_epoch > now);
        let maybe_flow = flows.remove(oauth_state);
        if maybe_flow.is_none() {
            // Thử nạp từ disk (trường hợp daemon được khởi động lại giữa chừng)
            let mut disk_flows = load_pending_oauth_flows(&state.config.data_dir);
            if let Some(disk_flow) = disk_flows.remove(oauth_state) {
                save_pending_oauth_flows(&state.config.data_dir, &disk_flows);
                if disk_flow.expires_at_epoch > now {
                    Some(disk_flow)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            save_pending_oauth_flows(&state.config.data_dir, &flows);
            maybe_flow
        }
    };

    let flow = match flow {
        Some(flow) => flow,
        None => {
            let nonce = random_urlsafe(24);
            let error_html = render_oauth_error_html(
                "Phiên xác thực không hợp lệ hoặc đã hết hạn (Invalid or expired OAuth state). Vui lòng quay lại terminal và chạy lệnh 'aam agy login' để thử lại.",
                &nonce,
            );
            return (StatusCode::BAD_REQUEST, secure_html_response(error_html, &nonce)).into_response();
        }
    };

    if let Some(err) = query.error {
        {
            let mut failed = state.failed_flows.lock().await;
            failed.insert(
                oauth_state.to_string(),
                FailedFlow {
                    error: err.clone(),
                    failed_at_epoch: chrono::Utc::now().timestamp(),
                },
            );
        }
        let nonce = random_urlsafe(24);
        let error_html = render_oauth_error_html(
            &format!("Lỗi xác thực từ Google: {}", escape_html(&err)),
            &nonce,
        );
        return (StatusCode::BAD_REQUEST, secure_html_response(error_html, &nonce)).into_response();
    }

    let code = match query.code {
        Some(c) => c,
        None => {
            let nonce = random_urlsafe(24);
            let error_html = render_oauth_error_html("Thiếu tham số mã ủy quyền (code)", &nonce);
            return (StatusCode::BAD_REQUEST, secure_html_response(error_html, &nonce)).into_response();
        }
    };

    let client_id = GoogleOAuth::get_client_id();
    let mut params = vec![
        ("client_id".to_string(), client_id),
        ("code".to_string(), code),
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("redirect_uri".to_string(), flow.redirect_uri),
        ("code_verifier".to_string(), flow.code_verifier),
    ];
    if let Some(client_secret) = GoogleOAuth::get_client_secret() {
        params.push(("client_secret".to_string(), client_secret));
    }

    let token_res = state
        .http_client
        .post("https://oauth2.googleapis.com/token")
        .form(&params)
        .send()
        .await;

    match token_res {
        Ok(res) if res.status().is_success() => {
            let token_data = match read_limited_json(res, 1024 * 1024).await {
                Ok(data) => data,
                Err(error) => {
                    tracing::warn!("[OAuth] Invalid token response: {}", error);
                    let mut failed = state.failed_flows.lock().await;
                    failed.insert(
                        oauth_state.to_string(),
                        FailedFlow {
                            error: "Invalid token response from Google".to_string(),
                            failed_at_epoch: chrono::Utc::now().timestamp(),
                        },
                    );
                    let nonce = random_urlsafe(24);
                    let error_html = render_oauth_error_html("Phản hồi token từ Google không hợp lệ", &nonce);
                    return (StatusCode::BAD_GATEWAY, secure_html_response(error_html, &nonce)).into_response();
                }
            };
            let access_token = token_data["access_token"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let refresh_token = token_data["refresh_token"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let expires_in = token_data["expires_in"].as_i64().unwrap_or(3600);
            if access_token.is_empty() || access_token.len() > 16 * 1024 {
                let nonce = random_urlsafe(24);
                let error_html = render_oauth_error_html("Google không trả về access token hợp lệ", &nonce);
                return (StatusCode::BAD_GATEWAY, secure_html_response(error_html, &nonce)).into_response();
            }

            // Fetch user info email
            let userinfo: serde_json::Value = match state
                .http_client
                .get("https://www.googleapis.com/oauth2/v2/userinfo")
                .bearer_auth(&access_token)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => read_limited_json(resp, 1024 * 1024)
                    .await
                    .unwrap_or_default(),
                Err(_) => serde_json::json!({}),
                _ => serde_json::json!({}),
            };

            let email = match userinfo["email"].as_str() {
                Some(value) if is_valid_email(value) => value.to_string(),
                _ => {
                    let nonce = random_urlsafe(24);
                    let error_html = render_oauth_error_html("Không thể lấy thông tin email từ Google", &nonce);
                    return (StatusCode::BAD_GATEWAY, secure_html_response(error_html, &nonce)).into_response();
                }
            };
            let account = Account::new(
                email.clone(),
                access_token.clone(),
                refresh_token,
                expires_in,
            );

            // Save to pool and auto-switch
            if let Err(error) = state.token_manager.add_account(account).await {
                tracing::error!("[OAuth] Failed to persist account: {}", error);
                let nonce = random_urlsafe(24);
                let error_html = render_oauth_error_html("Lỗi khi lưu trữ tài khoản vào aam", &nonce);
                return (StatusCode::INTERNAL_SERVER_ERROR, secure_html_response(error_html, &nonce)).into_response();
            }

            // Ghi nhớ phiên hoàn tất trong 5 phút
            {
                let mut completed = state.completed_flows.lock().await;
                let now = chrono::Utc::now().timestamp();
                completed.retain(|_, f| now - f.completed_at_epoch < 300);
                completed.insert(
                    oauth_state.to_string(),
                    CompletedFlow {
                        email: email.clone(),
                        completed_at_epoch: now,
                    },
                );
            }

            spawn_quota_refresh(&state, false);

            let nonce = random_urlsafe(24);
            secure_html_response(render_oauth_success_html(&email, &nonce), &nonce)
        }
        res => {
            let error_text = if let Ok(r) = res {
                format!("Mã trạng thái: {}", r.status())
            } else {
                "Không thể kết nối đến máy chủ Google OAuth".to_string()
            };
            let mut failed = state.failed_flows.lock().await;
            failed.insert(
                oauth_state.to_string(),
                FailedFlow {
                    error: error_text.clone(),
                    failed_at_epoch: chrono::Utc::now().timestamp(),
                },
            );
            let nonce = random_urlsafe(24);
            let error_html = render_oauth_error_html(
                &format!("Lỗi khi đổi mã xác thực lấy token: {}", error_text),
                &nonce,
            );
            (StatusCode::INTERNAL_SERVER_ERROR, secure_html_response(error_html, &nonce)).into_response()
        }
    }
}

fn render_oauth_success_html(email: &str, nonce: &str) -> String {
    let safe_email = escape_html(email);
    format!(
        r#"<!DOCTYPE html>
<html lang="vi" class="dark">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Đăng nhập thành công</title>
  <meta http-equiv="refresh" content="1.5;url=/">
  <style nonce="{nonce}">
    body {{ background: #0b0c10; color: #e4e4e7; min-height: 100vh; display: grid; place-items: center; font-family: sans-serif; }}
    main {{ background: #121626; border: 1px solid #3b82f666; border-radius: 1rem; padding: 1.5rem; width: min(24rem, 90vw); text-align: center; }}
    h2 {{ color: #22c55e; margin-bottom: 0.5rem; }}
    p {{ color: #94a3b8; margin-bottom: 1rem; }}
    .email {{ color: #f8fafc; font-weight: bold; }}
    a {{ color: white; background: #2563eb; padding: .6rem 1rem; border-radius: .5rem; display: block; text-decoration: none; font-size: 14px; }}
  </style>
</head>
<body>
  <main>
    <h2>✓ Đăng nhập thành công</h2>
    <p class="email">{safe_email}</p>
    <p>Đang tự động chuyển hướng về bảng điều khiển...</p>
    <a href="/">Quay về bảng điều khiển ngay</a>
  </main>
  <script nonce="{nonce}">
    if (window.opener && !window.opener.closed) {{
      try {{
        window.opener.fetchAccounts();
      }} catch (e) {{}}
      setTimeout(() => {{
        window.close();
      }}, 1200);
    }} else {{
      setTimeout(() => {{
        window.location.href = '/';
      }}, 1200);
    }}
  </script>
</body>
</html>"#
    )
}

fn render_oauth_error_html(error_message: &str, nonce: &str) -> String {
    let safe_msg = escape_html(error_message);
    format!(
        r#"<!DOCTYPE html>
<html lang="vi" class="dark">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Đăng nhập thất bại</title>
  <style nonce="{nonce}">
    body {{ background: #0b0c10; color: #e4e4e7; min-height: 100vh; display: grid; place-items: center; font-family: sans-serif; }}
    main {{ background: #121626; border: 1px solid #ef444466; border-radius: 1rem; padding: 1.5rem; width: min(26rem, 90vw); text-align: center; }}
    h2 {{ color: #ef4444; margin-bottom: 0.5rem; }}
    p {{ color: #cbd5e1; font-size: 14px; line-height: 1.5; margin-bottom: 1rem; }}
    .hint {{ font-size: 13px; color: #94a3b8; background: #1e293b; padding: 8px 12px; border-radius: 6px; display: inline-block; }}
  </style>
</head>
<body>
  <main>
    <h2>✗ Đăng nhập thất bại</h2>
    <p>{safe_msg}</p>
    <div class="hint">Gợi ý: Mở terminal và chạy lại lệnh <code>aam agy login</code></div>
  </main>
</body>
</html>"#
    )
}

fn validate_account_input(payload: &AddAccountRequest) -> Result<(), &'static str> {
    if !is_valid_email(payload.email.trim()) {
        return Err("Email is invalid or too long");
    }
    if payload.access_token.is_empty()
        || payload.access_token.len() > 16 * 1024
        || !payload
            .access_token
            .chars()
            .all(|character| character.is_ascii_graphic())
    {
        return Err("Access token is invalid or too long");
    }
    if let Some(refresh_token) = payload.refresh_token.as_deref() {
        if refresh_token.len() > 16 * 1024
            || !refresh_token
                .chars()
                .all(|character| character.is_ascii_graphic())
        {
            return Err("Refresh token is invalid or too long");
        }
    }
    Ok(())
}

fn is_valid_email(email: &str) -> bool {
    if email.is_empty()
        || email.len() > 320
        || email
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

fn spawn_quota_refresh(state: &AppState, force: bool) {
    let Ok(permit) = state.refresh_gate.clone().try_acquire_owned() else {
        tracing::debug!("[TokenManager] Quota refresh already running; skipped duplicate task");
        return;
    };
    let token_manager = state.token_manager.clone();
    let client = state.http_client.clone();
    tokio::spawn(async move {
        let _permit = permit;
        if force {
            token_manager.force_refresh_quotas(&client).await;
        } else {
            token_manager.refresh_quotas(&client).await;
        }
        let _ = token_manager.auto_select_if_enabled().await;
    });
}

fn random_urlsafe(byte_count: usize) -> String {
    let mut bytes = vec![0_u8; byte_count];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn secure_html_response(html: String, nonce: &str) -> Response {
    let mut response = Html(html).into_response();
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    );
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_str(&csp).expect("generated CSP is valid"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin-allow-popups"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    response
}

async fn read_limited_json(
    response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<serde_json::Value> {
    let body = read_limited_body(response, max_bytes).await?;
    Ok(serde_json::from_slice(&body)?)
}

async fn read_limited_body(
    response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        anyhow::bail!("Response body exceeds {} bytes", max_bytes);
    }

    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if body.len().saturating_add(chunk.len()) > max_bytes {
            anyhow::bail!("Response body exceeds {} bytes", max_bytes);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn handle_passthrough_forwarding(
    State(state): State<AppState>,
    req: axum::extract::Request,
) -> impl IntoResponse {
    let method = req.method().clone();
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_default();

    if method == axum::http::Method::CONNECT {
        let authority = req
            .uri()
            .authority()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "daily-cloudcode-pa.googleapis.com:443".to_string());

        let target = match normalize_google_tunnel_target(&authority) {
            Some(target) => target,
            None => {
                tracing::warn!(
                    "[Tunnel] Blocked unauthorized CONNECT destination: {}",
                    authority
                );
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "Forbidden: Only Google APIs destinations on port 443 are permitted for tunneling" })),
                )
                    .into_response();
            }
        };
        let permit = match state.tunnel_limit.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": "Too many active tunnels" })),
                )
                    .into_response();
            }
        };

        tokio::spawn(async move {
            let _permit = permit;
            match hyper::upgrade::on(req).await {
                Ok(upgraded) => {
                    let mut upgraded = hyper_util::rt::TokioIo::new(upgraded);
                    let connected = tokio::time::timeout(
                        Duration::from_secs(10),
                        tokio::net::TcpStream::connect(&target),
                    )
                    .await;
                    if let Ok(Ok(mut target_stream)) = connected {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(300),
                            tokio::io::copy_bidirectional(&mut upgraded, &mut target_stream),
                        )
                        .await;
                    }
                }
                Err(err) => {
                    tracing::warn!("[Tunnel] Upgrade error: {}", err);
                }
            }
        });

        return StatusCode::OK.into_response();
    }

    // H3 Fix: Validate path to prevent path traversal and arbitrary SSRF injection
    let raw_path = req.uri().path();
    if !raw_path.starts_with("/v1") && !raw_path.starts_with("/v1internal") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid passthrough path. Only /v1* and /v1internal* are permitted." })),
        )
            .into_response();
    }

    let body_bytes = match axum::body::to_bytes(req.into_body(), 10 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Request body exceeds 10 MiB").into_response()
        }
    };

    // Pick best account from pool
    let account = match state.token_manager.select_best_account().await {
        Ok(acc) => acc,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "No available account in pool" })),
            )
                .into_response();
        }
    };

    let target_url = format!("https://cloudcode-pa.googleapis.com{}", path);
    tracing::info!(
        "[Passthrough Forwarder] Forwarding {} {} via account: {}",
        method,
        path,
        account.email
    );

    let res = state
        .http_client
        .request(method, &target_url)
        .header("Host", "cloudcode-pa.googleapis.com")
        .header("Authorization", format!("Bearer {}", account.access_token))
        .header("Content-Type", "application/json")
        .header("User-Agent", "Antigravity/1.0.0")
        .body(body_bytes)
        .send()
        .await;

    match res {
        Ok(response) => {
            let status = response.status();
            let headers = response.headers().clone();
            let mut resp = Response::new(Body::from_stream(response.bytes_stream()));
            *resp.status_mut() = status;
            for (name, value) in &headers {
                if !is_hop_by_hop_header(name) {
                    resp.headers_mut().append(name, value.clone());
                }
            }
            resp
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

fn normalize_google_tunnel_target(authority: &str) -> Option<String> {
    let authority = authority.parse::<axum::http::uri::Authority>().ok()?;
    let host = authority.host().trim_end_matches('.').to_ascii_lowercase();
    let port = authority.port_u16().unwrap_or(443);
    if port != 443 || !(host == "googleapis.com" || host.ends_with(".googleapis.com")) {
        return None;
    }
    Some(format!("{}:443", host))
}

fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

#[cfg(test)]
mod tests {
    use super::{
        browser_session_can_authorize, constant_time_token_matches, cookie_value, escape_html,
        has_valid_master_credential, is_valid_email, normalize_google_tunnel_target,
        token_fingerprint, AutoSelectRequest, PublicAccount,
    };
    use crate::models::Account;
    use axum::http::{header, HeaderMap, HeaderValue};

    #[test]
    fn auto_select_request_accepts_legacy_hints_and_conditional_mode() {
        let legacy: AutoSelectRequest = serde_json::from_str(r#"{"model":"gemini"}"#).unwrap();
        assert_eq!(legacy.model.as_deref(), Some("gemini"));
        assert!(!legacy.if_enabled);

        let conditional: AutoSelectRequest = serde_json::from_str(r#"{"if_enabled":true}"#).unwrap();
        assert!(conditional.if_enabled);
    }

    #[test]
    fn compares_api_tokens_without_plaintext_equality() {
        assert!(constant_time_token_matches("secret-value", "secret-value"));
        assert!(!constant_time_token_matches("secret-value", "other-value"));
    }

    #[test]
    fn connect_accepts_only_explicit_master_credentials() {
        let mut authorization = HeaderMap::new();
        authorization.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer master-secret"),
        );
        assert!(has_valid_master_credential(
            &authorization,
            false,
            "master-secret"
        ));

        let mut proxy_authorization = HeaderMap::new();
        proxy_authorization.insert(
            "proxy-authorization",
            HeaderValue::from_static("Bearer master-secret"),
        );
        assert!(has_valid_master_credential(
            &proxy_authorization,
            true,
            "master-secret"
        ));
        assert!(!has_valid_master_credential(
            &proxy_authorization,
            false,
            "master-secret"
        ));
        assert!(!has_valid_master_credential(
            &HeaderMap::new(),
            true,
            "master-secret"
        ));
    }

    #[test]
    fn browser_session_cannot_authorize_proxy_traffic() {
        assert!(browser_session_can_authorize(
            &axum::http::Method::GET,
            "/api/accounts"
        ));
        assert!(!browser_session_can_authorize(
            &axum::http::Method::POST,
            "/api/session/bootstrap"
        ));
        assert!(!browser_session_can_authorize(
            &axum::http::Method::POST,
            "/v1internal:generateContent"
        ));
        assert!(!browser_session_can_authorize(
            &axum::http::Method::CONNECT,
            "cloudcode-pa.googleapis.com:443"
        ));
    }

    #[test]
    fn extracts_only_the_named_session_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("other=value; aam_session=session-token; last=1"),
        );
        assert_eq!(
            cookie_value(&headers, "aam_session"),
            Some("session-token".to_string())
        );
        assert!(cookie_value(&headers, "missing").is_none());
        assert_eq!(token_fingerprint("same"), token_fingerprint("same"));
        assert_ne!(token_fingerprint("same"), token_fingerprint("different"));
    }

    #[test]
    fn validates_oauth_emails() {
        assert!(is_valid_email("user@example.com"));
        assert!(!is_valid_email("not-an-email"));
        assert!(!is_valid_email("user @example.com"));
    }

    #[test]
    fn escapes_dynamic_html() {
        assert_eq!(
            escape_html("<script>'x'</script>"),
            "&lt;script&gt;&#39;x&#39;&lt;/script&gt;"
        );
    }

    #[test]
    fn tunnel_allows_only_googleapis_on_tls_port() {
        assert_eq!(
            normalize_google_tunnel_target("cloudcode-pa.googleapis.com:443"),
            Some("cloudcode-pa.googleapis.com:443".to_string())
        );
        assert!(normalize_google_tunnel_target("cloudcode-pa.googleapis.com:22").is_none());
        assert!(normalize_google_tunnel_target("googleapis.com.attacker.example:443").is_none());
    }

    #[test]
    fn public_account_never_serializes_tokens() {
        let account = Account::new(
            "user@example.com".to_string(),
            "access-secret".to_string(),
            "refresh-secret".to_string(),
            3600,
        );
        let serialized = serde_json::to_string(&PublicAccount::from(&account)).unwrap();
        assert!(!serialized.contains("access-secret"));
        assert!(!serialized.contains("refresh-secret"));
        assert!(!serialized.contains("access_token"));
        assert!(!serialized.contains("refresh_token"));
    }

    #[test]
    fn oauth_persistence_saves_and_loads_valid_flows() {
        let temp_dir = std::env::temp_dir().join(format!("aam-test-oauth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut flows = std::collections::HashMap::new();
        let now = chrono::Utc::now().timestamp();
        flows.insert(
            "state-1".to_string(),
            super::OAuthFlow {
                redirect_uri: "http://127.0.0.1:8045/callback".to_string(),
                code_verifier: "verifier-1".to_string(),
                expires_at_epoch: now + 300,
            },
        );
        flows.insert(
            "state-expired".to_string(),
            super::OAuthFlow {
                redirect_uri: "http://127.0.0.1:8045/callback".to_string(),
                code_verifier: "verifier-expired".to_string(),
                expires_at_epoch: now - 10,
            },
        );

        super::save_pending_oauth_flows(&temp_dir, &flows);
        let loaded = super::load_pending_oauth_flows(&temp_dir);

        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("state-1"));
        assert!(!loaded.contains_key("state-expired"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn oauth_html_rendering_escapes_content() {
        let success = super::render_oauth_success_html("<script>alert(1)</script>", "nonce-123");
        assert!(!success.contains("<script>alert(1)</script>"));
        assert!(success.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(success.contains("nonce=\"nonce-123\""));

        let error = super::render_oauth_error_html("Error with <b>bold</b> & 'quotes'", "nonce-456");
        assert!(!error.contains("<b>bold</b>"));
        assert!(error.contains("&lt;b&gt;bold&lt;/b&gt;"));
        assert!(error.contains("nonce=\"nonce-456\""));
    }
}
