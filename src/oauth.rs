use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

use crate::config::{AppConfig, WorkspaceState};
use crate::events::{EventStatus, MonitorBus};

const ACCESS_TOKEN_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const REFRESH_TOKEN_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const AUTH_CODE_TTL_MS: u64 = 2 * 60 * 1000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn safe_eq(a: &str, b: &str) -> bool {
    let ba = a.as_bytes();
    let bb = b.as_bytes();
    if ba.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ba.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRecord {
    pub client_id: String,
    pub scope: String,
    pub expires_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedTokens {
    access_tokens: HashMap<String, TokenRecord>,
    refresh_tokens: HashMap<String, TokenRecord>,
}

#[derive(Debug, Clone)]
struct AuthCodeRecord {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    scope: String,
    expires_at: u64,
}

#[derive(Clone)]
pub struct OAuthState {
    pub config: Arc<AppConfig>,
    pub workspace: WorkspaceState,
    pub bus: Arc<MonitorBus>,
    tokens_path: PathBuf,
    tokens: Arc<Mutex<PersistedTokens>>,
    auth_codes: Arc<Mutex<HashMap<String, AuthCodeRecord>>>,
}

impl OAuthState {
    pub fn new(config: Arc<AppConfig>, workspace: WorkspaceState, bus: Arc<MonitorBus>) -> Self {
        let tokens_path = config.config_dir.join(".mcp-tokens.json");
        let mut persisted = PersistedTokens::default();
        if tokens_path.exists() {
            if let Ok(raw) = fs::read_to_string(&tokens_path) {
                if let Ok(parsed) = serde_json::from_str::<PersistedTokens>(&raw) {
                    let now = now_ms();
                    persisted.access_tokens = parsed
                        .access_tokens
                        .into_iter()
                        .filter(|(_, v)| v.expires_at > now)
                        .collect();
                    persisted.refresh_tokens = parsed
                        .refresh_tokens
                        .into_iter()
                        .filter(|(_, v)| v.expires_at > now)
                        .collect();
                }
            }
        }
        Self {
            config,
            workspace,
            bus,
            tokens_path,
            tokens: Arc::new(Mutex::new(persisted)),
            auth_codes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn save_tokens(&self, store: &PersistedTokens) {
        if let Ok(json) = serde_json::to_string_pretty(store) {
            let _ = fs::write(&self.tokens_path, json);
        }
    }

    #[cfg(test)]
    pub fn insert_test_token(&self, token: &str) {
        let mut store = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        store.access_tokens.insert(
            token.to_string(),
            TokenRecord {
                client_id: self.config.client_id.clone(),
                scope: "mcp:tools".to_string(),
                expires_at: now_ms() + ACCESS_TOKEN_TTL_MS,
            },
        );
    }

    fn issue_tokens(&self, client_id: &str, scope: &str) -> serde_json::Value {
        let now = now_ms();
        let access_token = random_token();
        let refresh_token = random_token();
        let mut store = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        store.access_tokens.insert(
            access_token.clone(),
            TokenRecord {
                client_id: client_id.to_string(),
                scope: scope.to_string(),
                expires_at: now + ACCESS_TOKEN_TTL_MS,
            },
        );
        store.refresh_tokens.insert(
            refresh_token.clone(),
            TokenRecord {
                client_id: client_id.to_string(),
                scope: scope.to_string(),
                expires_at: now + REFRESH_TOKEN_TTL_MS,
            },
        );
        self.save_tokens(&store);
        json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": ACCESS_TOKEN_TTL_MS / 1000,
            "refresh_token": refresh_token,
            "scope": scope
        })
    }

    pub fn verify_bearer(&self, headers: &HeaderMap) -> bool {
        let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let Some(token) = auth.strip_prefix("Bearer ").map(str::trim) else {
            return false;
        };
        let mut store = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        match store.access_tokens.get(token) {
            Some(rec) if rec.expires_at > now => true,
            Some(_) => {
                store.access_tokens.remove(token);
                self.save_tokens(&store);
                false
            }
            None => false,
        }
    }
}

pub fn get_origin(headers: &HeaderMap, config: &AppConfig) -> String {
    if !config.public_origin.trim().is_empty() {
        return config.public_origin.trim_end_matches('/').to_string();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .unwrap_or_else(|| {
            if config.tls_cert_path.is_some() && config.tls_key_path.is_some() {
                "https"
            } else {
                "http"
            }
        });
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .unwrap_or("127.0.0.1");
    format!("{proto}://{host}")
}

pub async fn protected_resource_metadata(
    State(state): State<OAuthState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let origin = get_origin(&headers, &state.config);
    Json(json!({
        "resource": format!("{origin}/mcp"),
        "authorization_servers": [origin],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["mcp:tools"]
    }))
}

pub async fn authorization_server_metadata(
    State(state): State<OAuthState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let origin = get_origin(&headers, &state.config);
    Json(json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/oauth/authorize"),
        "token_endpoint": format!("{origin}/oauth/token"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["client_secret_post", "client_secret_basic", "none"],
        "scopes_supported": ["mcp:tools"]
    }))
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeParams {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    state: String,
    #[serde(default = "default_scope")]
    scope: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    password: String,
}

fn default_scope() -> String {
    "mcp:tools".to_string()
}

fn render_authorize_html(p: &AuthorizeParams, workspace: &str, error: Option<&str>) -> String {
    let err_html = match error {
        Some(msg) => format!(r#"<div class="error">{}</div>"#, escape_html(msg)),
        None => String::new(),
    };
    format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Local Work MCP 授权</title>
  <style>
    body {{ font-family: system-ui, -apple-system, sans-serif; background: #111827; color: #f9fafb; display: flex; align-items: center; justify-content: center; min-height: 100vh; margin: 0; }}
    .card {{ background: #1f2937; border: 1px solid #374151; border-radius: 12px; padding: 28px; width: 100%; max-width: 430px; box-shadow: 0 20px 40px rgba(0,0,0,0.4); }}
    h1 {{ font-size: 20px; margin: 0 0 12px; }}
    p {{ font-size: 14px; color: #d1d5db; line-height: 1.5; margin: 0 0 16px; }}
    .meta {{ background: #111827; border-radius: 8px; padding: 12px; font-size: 12px; color: #9ca3af; margin-bottom: 18px; word-break: break-all; }}
    label {{ display: block; font-size: 13px; margin-bottom: 6px; color: #e5e7eb; }}
    input[type="password"] {{ width: 100%; box-sizing: border-box; padding: 10px 12px; border-radius: 8px; border: 1px solid #4b5563; background: #111827; color: #fff; font-size: 14px; margin-bottom: 16px; }}
    button {{ width: 100%; padding: 10px 16px; border: none; border-radius: 8px; background: #3b82f6; color: #fff; font-size: 14px; font-weight: 600; cursor: pointer; }}
    button:hover {{ background: #2563eb; }}
    .error {{ background: rgba(239,68,68,0.15); border: 1px solid #ef4444; color: #fca5a5; padding: 10px; border-radius: 8px; font-size: 13px; margin-bottom: 14px; }}
  </style>
</head>
<body>
  <div class="card">
    <h1>授权访问 Local Work 本地工作区</h1>
    <p>外部 MCP 客户端请求连接你的本地工作区工具（文件读写与终端执行）。请输入本地终端或桌面端显示的 <strong>Approval Password</strong>。</p>
    <div class="meta">
      <div><strong>Client ID:</strong> {cid}</div>
      <div><strong>Workspace:</strong> {ws}</div>
      <div><strong>Scope:</strong> {scope}</div>
      <div><strong>Redirect:</strong> {redir}</div>
    </div>
    {err}
    <form method="POST" action="/oauth/authorize">
      <input type="hidden" name="client_id" value="{cid}" />
      <input type="hidden" name="redirect_uri" value="{redir}" />
      <input type="hidden" name="state" value="{st}" />
      <input type="hidden" name="scope" value="{scope}" />
      <input type="hidden" name="code_challenge" value="{cc}" />
      <input type="hidden" name="code_challenge_method" value="{ccm}" />
      <label for="password">本地授权密码 (Approval Password)</label>
      <input id="password" name="password" type="password" required autofocus placeholder="输入本地控制台显示的密码" />
      <button type="submit">批准并连接</button>
    </form>
  </div>
</body>
</html>"#,
        cid = escape_html(&p.client_id),
        ws = escape_html(workspace),
        scope = escape_html(&p.scope),
        redir = escape_html(&p.redirect_uri),
        st = escape_html(&p.state),
        cc = escape_html(&p.code_challenge),
        ccm = escape_html(&p.code_challenge_method),
        err = err_html,
    )
}

pub async fn authorize_get(
    State(state): State<OAuthState>,
    Query(params): Query<AuthorizeParams>,
) -> Response {
    if params.response_type != "code"
        || params.redirect_uri.is_empty()
        || !safe_eq(&params.client_id, &state.config.client_id)
    {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid client_id, response_type, or redirect_uri.",
        )
            .into_response();
    }
    let ws = state.workspace.display();
    Html(render_authorize_html(&params, &ws, None)).into_response()
}

pub async fn authorize_post(State(state): State<OAuthState>, body: Bytes) -> Response {
    let params: AuthorizeParams = match serde_urlencoded::from_bytes(&body) {
        Ok(p) => p,
        Err(_) => return (StatusCode::BAD_REQUEST, "Invalid form body").into_response(),
    };
    if params.redirect_uri.is_empty() || !safe_eq(&params.client_id, &state.config.client_id) {
        return (StatusCode::BAD_REQUEST, "Invalid authorization request.").into_response();
    }
    if !safe_eq(&params.password, &state.config.approval_password) {
        state.bus.push(
            "oauth",
            "OAuth 授权密码错误",
            EventStatus::Blocked,
            "浏览器提交的 Approval Password 不匹配",
            format!("client_id: {}\nredirect_uri: {}", params.client_id, params.redirect_uri),
        );
        let ws = state.workspace.display();
        return (
            StatusCode::FORBIDDEN,
            Html(render_authorize_html(
                &params,
                &ws,
                Some("密码错误，请检查本地控制台输出的 Approval Password。"),
            )),
        )
            .into_response();
    }

    state.bus.push(
        "oauth",
        "OAuth 授权已批准",
        EventStatus::Ok,
        format!("已签发授权码给 {}", params.client_id),
        format!(
            "client_id: {}\nscope: {}\nredirect_uri: {}",
            params.client_id, params.scope, params.redirect_uri
        ),
    );

    let code = random_token();
    {
        let mut codes = state.auth_codes.lock().unwrap_or_else(|e| e.into_inner());
        codes.insert(
            code.clone(),
            AuthCodeRecord {
                client_id: params.client_id.clone(),
                redirect_uri: params.redirect_uri.clone(),
                code_challenge: params.code_challenge.clone(),
                code_challenge_method: params.code_challenge_method.clone(),
                scope: params.scope.clone(),
                expires_at: now_ms() + AUTH_CODE_TTL_MS,
            },
        );
    }

    let Ok(mut target) = Url::parse(&params.redirect_uri) else {
        return (StatusCode::BAD_REQUEST, "Invalid redirect_uri").into_response();
    };
    target
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &params.state);
    Redirect::to(target.as_str()).into_response()
}

fn parse_client_credentials(headers: &HeaderMap, form: &HashMap<String, String>) -> (String, String) {
    if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(b64) = auth.strip_prefix("Basic ") {
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                if let Ok(s) = String::from_utf8(decoded) {
                    if let Some((id, sec)) = s.split_once(':') {
                        return (id.to_string(), sec.to_string());
                    }
                }
            }
        }
    }
    (
        form.get("client_id").cloned().unwrap_or_default(),
        form.get("client_secret").cloned().unwrap_or_default(),
    )
}

pub async fn token_post(
    State(state): State<OAuthState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form: HashMap<String, String> = if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("application/json"))
        .unwrap_or(false)
    {
        serde_json::from_slice(&body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(&body).unwrap_or_default()
    };

    let (client_id, client_secret) = parse_client_credentials(&headers, &form);
    if !safe_eq(&client_id, &state.config.client_id)
        || !safe_eq(&client_secret, &state.config.client_secret)
    {
        state.bus.push(
            "oauth",
            "Token 换取鉴权失败",
            EventStatus::Blocked,
            "OAuth Client ID 或 Client Secret 不匹配",
            format!("client_id: {client_id}"),
        );
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "invalid_client" }))).into_response();
    }

    let grant_type = form.get("grant_type").map(String::as_str).unwrap_or("");
    if grant_type == "authorization_code" {
        let code = form.get("code").map(String::as_str).unwrap_or("");
        let redirect_uri = form.get("redirect_uri").map(String::as_str).unwrap_or("");
        let code_verifier = form.get("code_verifier").map(String::as_str).unwrap_or("");

        let rec = {
            let mut codes = state.auth_codes.lock().unwrap_or_else(|e| e.into_inner());
            codes.remove(code)
        };
        let Some(rec) = rec else {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response();
        };
        if rec.expires_at <= now_ms()
            || !safe_eq(&rec.client_id, &client_id)
            || rec.redirect_uri != redirect_uri
        {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response();
        }
        if !rec.code_challenge.is_empty() {
            if !rec.code_challenge_method.is_empty() && rec.code_challenge_method != "S256" {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_request" }))).into_response();
            }
            let digest = Sha256::digest(code_verifier.as_bytes());
            let computed = URL_SAFE_NO_PAD.encode(digest);
            if !safe_eq(&computed, &rec.code_challenge) {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response();
            }
        }
        state.bus.push(
            "oauth",
            "OAuth Token 签发成功",
            EventStatus::Ok,
            format!("MCP 客户端已获取 Access Token ({})", rec.scope),
            format!("client_id: {client_id}\ngrant_type: authorization_code\nscope: {}", rec.scope),
        );
        return Json(state.issue_tokens(&client_id, &rec.scope)).into_response();
    }

    if grant_type == "refresh_token" {
        let refresh = form.get("refresh_token").map(String::as_str).unwrap_or("");
        let rec = {
            let mut store = state.tokens.lock().unwrap_or_else(|e| e.into_inner());
            let r = store.refresh_tokens.remove(refresh);
            state.save_tokens(&store);
            r
        };
        let Some(rec) = rec else {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response();
        };
        if rec.expires_at <= now_ms() || !safe_eq(&rec.client_id, &client_id) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response();
        }
        return Json(state.issue_tokens(&client_id, &rec.scope)).into_response();
    }

    (StatusCode::BAD_REQUEST, Json(json!({ "error": "unsupported_grant_type" }))).into_response()
}
