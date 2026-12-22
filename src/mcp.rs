use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures_core::Stream;
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::events::{EventStatus, MonitorBus};
use crate::oauth::{get_origin, OAuthState};
use crate::qaqh_bridge::QaqhBridge;

pub const MCP_PROTOCOL_LATEST: &str = "2026-07-28";
const SUPPORTED_VERSIONS: &[&str] = &["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
const SERVER_NAME: &str = "local-work";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const SERVER_INSTRUCTIONS: &str = "Call `get_workspace` if you need the full top-level directory listing, active workspace root, or shell info. For long-running commands (>30s), `exec_command` safely detaches and returns an `exec_session_id` (job_id) with lossless disk logging: use `job_wait` (capped <=40s per call) to wait across 60s cloud timeouts and `job_ctl` (`list` / `logs` / `kill`) to inspect or grep full logs.";

const HEADER_MCP_PROTOCOL_VERSION: HeaderName = HeaderName::from_static("mcp-protocol-version");
const HEADER_MCP_SESSION_ID: HeaderName = HeaderName::from_static("mcp-session-id");
const HEADER_MCP_METHOD: HeaderName = HeaderName::from_static("mcp-method");
const HEADER_MCP_NAME: HeaderName = HeaderName::from_static("mcp-name");
const MAX_MCP_SESSIONS: usize = 64;
const SSE_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default, Clone)]
pub struct McpSessionStore {
    inner: Arc<Mutex<SessionMap>>,
}

#[derive(Default)]
struct SessionMap {
    versions: HashMap<String, &'static str>,
    order: VecDeque<String>,
}

impl McpSessionStore {
    fn new_session_id() -> String {
        let mut buf = [0u8; 8];
        rand::rng().fill_bytes(&mut buf);
        format!("mcps_{}", hex::encode(buf))
    }

    pub fn upsert(&self, session_id: Option<&str>, protocol_version: &'static str) -> String {
        let sid = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(Self::new_session_id);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.order.iter().position(|s| s == &sid) {
            guard.order.remove(pos);
        }
        guard.versions.insert(sid.clone(), protocol_version);
        guard.order.push_back(sid.clone());
        while guard.versions.len() > MAX_MCP_SESSIONS {
            if let Some(old) = guard.order.pop_front() {
                guard.versions.remove(&old);
            } else {
                break;
            }
        }
        sid
    }

    pub fn protocol_version(&self, session_id: &str) -> Option<&'static str> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .versions
            .get(session_id)
            .copied()
    }

    pub fn remove(&self, session_id: &str) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let existed = guard.versions.remove(session_id).is_some();
        if let Some(pos) = guard.order.iter().position(|s| s == session_id) {
            guard.order.remove(pos);
        }
        existed
    }
}

struct UnboundedReceiverStream<T> {
    rx: mpsc::UnboundedReceiver<T>,
}

impl<T> Stream for UnboundedReceiverStream<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[derive(Clone)]
pub struct McpAppState {
    pub oauth: OAuthState,
    pub bridge: QaqhBridge,
    pub bus: Arc<MonitorBus>,
    pub sessions: McpSessionStore,
}

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    #[allow(dead_code)]
    pub jsonrpc: Option<String>,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn meta_protocol_version(params: &Value) -> Option<&str> {
    params
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_protocol_version(
    headers: &HeaderMap,
    req: &JsonRpcRequest,
    session_version: Option<&'static str>,
) -> &'static str {
    let requested = meta_protocol_version(&req.params)
        .or_else(|| header_str(headers, &HEADER_MCP_PROTOCOL_VERSION))
        .or_else(|| {
            if req.method == "initialize" {
                req.params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            } else {
                None
            }
        });

    requested
        .and_then(|v| SUPPORTED_VERSIONS.iter().copied().find(|&sup| sup == v))
        .or(session_version)
        .unwrap_or(MCP_PROTOCOL_LATEST)
}

fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            s.split(',')
                .any(|part| part.trim().to_ascii_lowercase().starts_with("text/event-stream"))
        })
}

fn with_mcp_headers(
    mut res: Response,
    protocol_version: &str,
    session_id: Option<&str>,
) -> Response {
    if let Ok(val) = HeaderValue::from_str(protocol_version) {
        res.headers_mut()
            .insert(HEADER_MCP_PROTOCOL_VERSION.clone(), val);
    }
    if let Some(sid) = session_id {
        if let Ok(val) = HeaderValue::from_str(sid) {
            res.headers_mut()
                .insert(HEADER_MCP_SESSION_ID.clone(), val);
        }
    }
    res
}

fn validate_mcp_headers(headers: &HeaderMap, req: &JsonRpcRequest) -> Result<(), (i32, String)> {
    if let Some(hdr_method) = header_str(headers, &HEADER_MCP_METHOD) {
        if hdr_method != req.method {
            return Err((
                -32020,
                format!(
                    "HeaderMismatchError: Mcp-Method '{hdr_method}' does not match JSON-RPC method '{}'",
                    req.method
                ),
            ));
        }
    }

    if let Some(hdr_name) = header_str(headers, &HEADER_MCP_NAME) {
        let expected_target = match req.method.as_str() {
            "tools/call" | "prompts/get" => req.params.get("name").and_then(|v| v.as_str()),
            "resources/read" => req.params.get("uri").and_then(|v| v.as_str()),
            _ => None,
        };
        match expected_target {
            Some(expected) if hdr_name != expected => {
                return Err((
                    -32020,
                    format!(
                        "HeaderMismatchError: Mcp-Name '{hdr_name}' does not match target '{expected}'"
                    ),
                ));
            }
            None => {
                return Err((
                    -32020,
                    format!(
                        "HeaderMismatchError: Mcp-Name '{hdr_name}' is unexpected for method '{}'",
                        req.method
                    ),
                ));
            }
            Some(_) => {}
        }
    }

    if let (Some(hdr_ver), Some(meta_ver)) = (
        header_str(headers, &HEADER_MCP_PROTOCOL_VERSION),
        meta_protocol_version(&req.params),
    ) {
        if hdr_ver != meta_ver {
            return Err((
                -32020,
                format!(
                    "HeaderMismatchError: MCP-Protocol-Version '{hdr_ver}' conflicts with _meta protocolVersion '{meta_ver}'"
                ),
            ));
        }
    }

    Ok(())
}

fn with_protocol_header(mut res: Response, protocol_version: &str) -> Response {
    if let Ok(val) = HeaderValue::from_str(protocol_version) {
        res.headers_mut()
            .insert(HEADER_MCP_PROTOCOL_VERSION.clone(), val);
    }
    res
}

fn unauthorized_response(state: &OAuthState, headers: &HeaderMap) -> Response {
    let origin = get_origin(headers, &state.config);
    let www_auth = format!(r#"Bearer resource_metadata="{origin}/.well-known/oauth-protected-resource""#);
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, www_auth)],
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

pub async fn mcp_post(
    State(app): State<McpAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !app.oauth.verify_bearer(&headers) {
        app.bus.push(
            "mcp",
            "未授权访问 /mcp",
            EventStatus::Blocked,
            "缺少或无效的 Bearer Token，已返回 401",
            "Returned 401 WWW-Authenticate",
        );
        return unauthorized_response(&app.oauth, &headers);
    }

    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("Parse error: {e}") } })),
            )
                .into_response();
        }
    };

    if let Err((code, message)) = validate_mcp_headers(&headers, &req) {
        app.bus.push(
            "mcp",
            "MCP Header 校验失败",
            EventStatus::Blocked,
            message.clone(),
            serde_json::to_string_pretty(&req.params).unwrap_or_default(),
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "id": req.id.unwrap_or(Value::Null),
                "error": { "code": code, "message": message }
            })),
        )
            .into_response();
    }

    let incoming_session_id = header_str(&headers, &HEADER_MCP_SESSION_ID).map(str::to_string);
    let session_version = incoming_session_id
        .as_deref()
        .and_then(|sid| app.sessions.protocol_version(sid));
    let protocol_version = resolve_protocol_version(&headers, &req, session_version);

    let Some(id) = req.id else {
        return with_mcp_headers(
            StatusCode::ACCEPTED.into_response(),
            protocol_version,
            incoming_session_id.as_deref(),
        );
    };

    if req.method == "tools/call" && accepts_event_stream(&headers) {
        let name = req
            .params
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let args = req
            .params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let progress_token = req
            .params
            .get("_meta")
            .and_then(|m| m.get("progressToken"))
            .cloned();
        let session_id = incoming_session_id.clone().unwrap_or_default();
        let bridge = app.bridge.clone();
        let (tx, rx) = mpsc::unbounded_channel::<Result<SseEvent, Infallible>>();

        tokio::spawn(async move {
            let started = Instant::now();
            let call_fut = bridge.call_mcp_tool_in_session(&session_id, &name, args);
            tokio::pin!(call_fut);
            let mut ticker = tokio::time::interval(SSE_PROGRESS_INTERVAL);
            ticker.tick().await; // consume immediate tick
            let mut step: u64 = 0;

            let outcome = loop {
                tokio::select! {
                    res = &mut call_fut => break res,
                    _ = ticker.tick() => {
                        step += 1;
                        if let Some(ref token) = progress_token {
                            let elapsed_s = started.elapsed().as_secs();
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/progress",
                                "params": {
                                    "progressToken": token,
                                    "progress": step,
                                    "message": format!("running `{name}` ({elapsed_s}s)...")
                                }
                            });
                            if tx.send(Ok(SseEvent::default().event("message").data(notif.to_string()))).is_err() {
                                return;
                            }
                        }
                    }
                }
            };

            let payload = match outcome {
                Ok(res) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": res
                }),
                Err((code, message)) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code, "message": message }
                }),
            };
            let _ = tx.send(Ok(SseEvent::default()
                .event("message")
                .data(payload.to_string())));
        });

        let sse = Sse::new(UnboundedReceiverStream { rx }).keep_alive(
            KeepAlive::new()
                .interval(SSE_PROGRESS_INTERVAL)
                .text("keepalive"),
        );
        return with_mcp_headers(
            sse.into_response(),
            protocol_version,
            incoming_session_id.as_deref(),
        );
    }

    let mut response_session_id = incoming_session_id.clone();

    let result = match req.method.as_str() {
        "server/discover" => {
            let sid = app
                .sessions
                .upsert(incoming_session_id.as_deref(), protocol_version);
            response_session_id = Some(sid);
            let client_name = req
                .params
                .get("_meta")
                .and_then(|m| m.get("io.modelcontextprotocol/clientInfo"))
                .and_then(|c| c.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("client");
            app.bus.push(
                "mcp",
                "server/discover",
                EventStatus::Info,
                format!("MCP 2.0 无状态发现 ({client_name} · protocol {protocol_version})"),
                serde_json::to_string_pretty(&req.params).unwrap_or_default(),
            );
            let instructions = app.bridge.mcp_instructions();
            Ok(json!({
                "resultType": "complete",
                "supportedVersions": SUPPORTED_VERSIONS,
                "capabilities": {
                    "tools": {}
                },
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION
                    }
                },
                "instructions": instructions,
                "ttlMs": 300_000,
                "cacheScope": "private"
            }))
        }
        "initialize" => {
            let sid = app
                .sessions
                .upsert(incoming_session_id.as_deref(), protocol_version);
            response_session_id = Some(sid);
            app.bus.push(
                "mcp",
                "initialize",
                EventStatus::Info,
                format!("MCP 客户端握手 (protocol {protocol_version})"),
                serde_json::to_string_pretty(&req.params).unwrap_or_default(),
            );
            let instructions = app.bridge.mcp_instructions();
            Ok(json!({
                "protocolVersion": protocol_version,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                },
                "instructions": instructions
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let tools = app.bridge.list_mcp_tools();
            app.bus.push(
                "mcp",
                "tools/list",
                EventStatus::Info,
                format!("同步了 {} 个 QAQHarness 工具", tools.len()),
                tools
                    .iter()
                    .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            Ok(json!({ "tools": tools }))
        }
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            app.bridge
                .call_mcp_tool_in_session(
                    incoming_session_id.as_deref().unwrap_or(""),
                    name,
                    args,
                )
                .await
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    let res = match result {
        Ok(res) => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": res
        }))
        .into_response(),
        Err((code, message)) => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }))
        .into_response(),
    };
    with_mcp_headers(res, protocol_version, response_session_id.as_deref())
}

pub async fn mcp_delete(State(app): State<McpAppState>, headers: HeaderMap) -> Response {
    if !app.oauth.verify_bearer(&headers) {
        return unauthorized_response(&app.oauth, &headers);
    }
    if let Some(sid) = header_str(&headers, &HEADER_MCP_SESSION_ID) {
        let ver = app
            .sessions
            .protocol_version(sid)
            .unwrap_or(MCP_PROTOCOL_LATEST);
        app.sessions.remove(sid);
        app.bridge.drop_session(sid);
        return with_mcp_headers(StatusCode::OK.into_response(), ver, Some(sid));
    }
    with_protocol_header(
        StatusCode::METHOD_NOT_ALLOWED.into_response(),
        MCP_PROTOCOL_LATEST,
    )
}

pub async fn mcp_other(State(app): State<McpAppState>, headers: HeaderMap) -> Response {
    if !app.oauth.verify_bearer(&headers) {
        return unauthorized_response(&app.oauth, &headers);
    }
    with_protocol_header(
        StatusCode::METHOD_NOT_ALLOWED.into_response(),
        MCP_PROTOCOL_LATEST,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, WorkspaceState};
    use axum::body::to_bytes;
    use std::path::PathBuf;

    fn test_app_state() -> McpAppState {
        let root = std::env::temp_dir().join("local-work-mcp-test");
        let _ = std::fs::create_dir_all(&root);
        let config = Arc::new(AppConfig {
            config_path: root.join(".mcp-config.json"),
            config_dir: root.clone(),
            port: 11871,
            host: String::new(),
            workspace_root: root.clone(),
            client_id: "test-client".to_string(),
            client_secret: "test-secret".to_string(),
            approval_password: "test-password".to_string(),
            enable_bash: false,
            exec_timeout_ms: 30_000,
            public_origin: "https://qaqtam.xyz:11871".to_string(),
            tls_cert_path: None,
            tls_key_path: None,
            bash_path: String::new(),
            default_shell: "bash".to_string(),
            default_pty: false,
            allowed_tools: vec![],
            all_tools: false,
            code_mode: crate::config::CodeMode::Hybrid,
        });
        let workspace = WorkspaceState::new(PathBuf::from(&root), None);
        let bus = MonitorBus::new();
        let oauth = OAuthState::new(Arc::clone(&config), workspace.clone(), Arc::clone(&bus));
        oauth.insert_test_token("tok-123");
        let bridge = QaqhBridge::new(config, workspace, Arc::clone(&bus));
        McpAppState {
            oauth,
            bridge,
            bus,
            sessions: McpSessionStore::default(),
        }
    }

    fn auth_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-123"),
        );
        h
    }

    async fn decode_body(res: Response) -> (StatusCode, HeaderMap, Value) {
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        (status, headers, json)
    }

    #[tokio::test]
    async fn server_discover_returns_2026_07_28_metadata() {
        let app = test_app_state();
        let mut headers = auth_headers();
        headers.insert(HEADER_MCP_METHOD, HeaderValue::from_static("server/discover"));
        headers.insert(
            HEADER_MCP_PROTOCOL_VERSION,
            HeaderValue::from_static("2026-07-28"),
        );
        let body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": "disc-1",
                "method": "server/discover",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1.0" }
                    }
                }
            })
            .to_string(),
        );

        let (status, res_headers, json) = decode_body(mcp_post(State(app), headers, body).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            res_headers
                .get(&HEADER_MCP_PROTOCOL_VERSION)
                .and_then(|v| v.to_str().ok()),
            Some("2026-07-28")
        );
        assert_eq!(json["result"]["resultType"], "complete");
        assert!(json["result"]["supportedVersions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "2026-07-28"));
        assert_eq!(
            json["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "local-work"
        );
    }

    #[tokio::test]
    async fn stateless_tools_call_and_header_mismatch_error() {
        let app = test_app_state();

        // Direct stateless call without prior initialize + with SEP-2243 headers
        let mut ok_headers = auth_headers();
        ok_headers.insert(HEADER_MCP_METHOD, HeaderValue::from_static("tools/call"));
        ok_headers.insert(HEADER_MCP_NAME, HeaderValue::from_static("get_workspace"));
        ok_headers.insert(
            HEADER_MCP_PROTOCOL_VERSION,
            HeaderValue::from_static("2026-07-28"),
        );
        let ok_body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "get_workspace",
                    "arguments": {}
                }
            })
            .to_string(),
        );
        let (status, _, ok_json) =
            decode_body(mcp_post(State(app.clone()), ok_headers, ok_body).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ok_json["result"]["isError"], Value::Bool(false));

        // Mismatched Mcp-Name header triggers -32020 HeaderMismatchError
        let mut bad_headers = auth_headers();
        bad_headers.insert(HEADER_MCP_METHOD, HeaderValue::from_static("tools/call"));
        bad_headers.insert(HEADER_MCP_NAME, HeaderValue::from_static("other_tool"));
        let bad_body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "get_workspace",
                    "arguments": {}
                }
            })
            .to_string(),
        );
        let (bad_status, _, bad_json) =
            decode_body(mcp_post(State(app), bad_headers, bad_body).await).await;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST);
        assert_eq!(bad_json["error"]["code"], -32020);
    }

    #[tokio::test]
    async fn legacy_initialize_still_compatible() {
        let app = test_app_state();
        let body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-11-25" }
            })
            .to_string(),
        );
        let (status, _, json) =
            decode_body(mcp_post(State(app), auth_headers(), body).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(json["result"]["serverInfo"]["name"], "local-work");
    }

    #[tokio::test]
    async fn unknown_or_disabled_tool_returns_jsonrpc_invalid_params() {
        let app = test_app_state();
        let body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "nonexistent_tool",
                    "arguments": {}
                }
            })
            .to_string(),
        );
        let (status, _, json) =
            decode_body(mcp_post(State(app), auth_headers(), body).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["error"]["code"], -32602);
    }

    async fn http_post_mcp(addr: std::net::SocketAddr, token: &str, payload: &Value) -> Value {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = payload.to_string();
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (head, json_part) = text.split_once("\r\n\r\n").expect("http separator");
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "unexpected status head: {head}"
        );
        serde_json::from_str(json_part).expect("valid json-rpc response")
    }

    #[tokio::test]
    async fn live_http_ptc_real_workflow_and_gates() {
        use axum::{routing::post, Router};

        let root = std::env::temp_dir().join(format!("local-work-ptc-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let config = Arc::new(AppConfig {
            config_path: root.join(".mcp-config.json"),
            config_dir: root.clone(),
            port: 0,
            host: "127.0.0.1".to_string(),
            workspace_root: root.clone(),
            client_id: "test-client".to_string(),
            client_secret: "test-secret".to_string(),
            approval_password: "test-password".to_string(),
            enable_bash: true,
            exec_timeout_ms: 15_000,
            public_origin: String::new(),
            tls_cert_path: None,
            tls_key_path: None,
            bash_path: String::new(),
            default_shell: if cfg!(windows) {
                "powershell".to_string()
            } else {
                "bash".to_string()
            },
            default_pty: false,
            allowed_tools: vec![],
            all_tools: false,
            code_mode: crate::config::CodeMode::Hybrid,
        });
        let workspace = WorkspaceState::new(root.clone(), None);
        let bus = MonitorBus::new();
        let oauth = OAuthState::new(Arc::clone(&config), workspace.clone(), Arc::clone(&bus));
        oauth.insert_test_token("live-tok");
        let bridge = QaqhBridge::new(config, workspace, Arc::clone(&bus));
        let state = McpAppState {
            oauth,
            bridge,
            bus,
            sessions: McpSessionStore::default(),
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/mcp", post(mcp_post))
            .with_state(state);
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // 1. Real HTTP initialize
        let init = http_post_mcp(
            addr,
            "live-tok",
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-11-25" }
            }),
        )
        .await;
        let instructions = init["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("run_code"));
        assert!(instructions.contains("tools."));
        assert!(instructions.contains("exec_command"));

        // 2. Real HTTP run_code #1: batch write + glob + grep + parallel read + TS types + state
        let t1 = std::time::Instant::now();
        let r1 = http_post_mcp(
            addr,
            "live-tok",
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "run_code",
                    "arguments": {
                        "brief": "批量写入、检索与建立跨轮状态",
                        "code": r#"
                            enum Kind { Config = "CFG", Note = "NOTE" }
                            interface Hit { file: string; kind: Kind; lines: number }

                            await Promise.all([
                                tools.write({ path: "a.txt", content: "NEEDLE=100\nkeep\n" }),
                                tools.write({ path: "b.txt", content: "NEEDLE=200\nother\n" }),
                                tools.write({ path: "c.txt", content: "plain\nfile\n" }),
                            ]);
                            const found = await tools.glob({ pattern: "*.txt" });
                            const hits = await tools.grep({ pattern: "NEEDLE" });
                            const reads = await Promise.allSettled([
                                tools.read({ path: "a.txt" }),
                                tools.read({ path: "b.txt" }),
                                tools.read({ path: "c.txt" }),
                            ]);
                            const summary: Hit[] = reads
                                .filter((r) => r.status === "fulfilled")
                                .map((r: any, idx: number) => ({
                                    file: ["a.txt", "b.txt", "c.txt"][idx],
                                    kind: idx === 0 ? Kind.Config : Kind.Note,
                                    lines: String(r.value.text).split("\n").length,
                                }));
                            state.summary = summary;
                            state.grepText = hits.text;
                            return {
                                glob_has_a: found.text.includes("a.txt"),
                                grep_has_200: hits.text.includes("200"),
                                count: summary.length,
                            };
                        "#
                    }
                }
            }),
        )
        .await;
        println!(
            "[LIVE PTC Step 2 - Batch Explore + State] {}ms -> {}",
            t1.elapsed().as_millis(),
            r1["result"]["content"][0]["text"]
        );
        assert_eq!(r1["result"]["isError"], json!(false));
        let r1_text = r1["result"]["content"][0]["text"].as_str().unwrap();
        assert!(r1_text.contains("\"glob_has_a\": true"));
        assert!(r1_text.contains("\"grep_has_200\": true"));
        assert!(r1_text.contains("subcalls (8)"));

        // 3. Real HTTP run_code #2: state reuse + edit + apply_patch + exec_command
        let t2 = std::time::Instant::now();
        let r2 = http_post_mcp(
            addr,
            "live-tok",
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "run_code",
                    "arguments": {
                        "brief": "跨轮状态、改文件、跑命令",
                        "code": r#"
                            const prevCount = Array.isArray(state.summary) ? state.summary.length : 0;
                            await tools.edit({
                                file_path: "a.txt",
                                old_string: "NEEDLE=100",
                                new_string: "NEEDLE=999",
                            });
                            await tools.apply_patch({
                                input: "*** Begin Patch\n*** Update File: b.txt\n@@\n-NEEDLE=200\n+NEEDLE=888\n*** End Patch\n"
                            });
                            const sh = await tools.exec_command({
                                cmd: "echo PTC_SHELL_VERIFIED",
                            });
                            const checkA = await tools.read({ path: "a.txt" });
                            const checkB = await tools.read({ path: "b.txt" });
                            return {
                                prevCount,
                                a_updated: checkA.text.includes("999"),
                                b_updated: checkB.text.includes("888"),
                                shell_ok: sh.text.includes("PTC_SHELL_VERIFIED"),
                            };
                        "#
                    }
                }
            }),
        )
        .await;
        println!(
            "[LIVE PTC Step 3 - State + Patch + Shell] {}ms -> {}",
            t2.elapsed().as_millis(),
            r2["result"]["content"][0]["text"]
        );
        assert_eq!(r2["result"]["isError"], json!(false));
        let r2_content = r2["result"]["content"].as_array().unwrap();
        assert_eq!(r2_content.len(), 1);
        let r2_text = r2_content[0]["text"].as_str().unwrap();
        assert!(r2_text.contains("\"prevCount\": 3"));
        assert!(r2_text.contains("\"a_updated\": true"));
        assert!(r2_text.contains("\"b_updated\": true"));
        assert!(r2_text.contains("\"shell_ok\": true"));

        // 4. Real HTTP run_code #3: ToolCallError catch & recover + TS syntax line accuracy
        let r3 = http_post_mcp(
            addr,
            "live-tok",
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "run_code",
                    "arguments": {
                        "code": r#"
                            let caught: any = null;
                            try {
                                await tools.edit({
                                    file_path: "a.txt",
                                    old_string: "DOES_NOT_EXIST_9999",
                                    new_string: "X",
                                });
                            } catch (e: any) {
                                caught = {
                                    isTyped: e instanceof ToolCallError,
                                    name: e?.name,
                                    code: e?.code,
                                    retryable: typeof e?.retryable === "boolean",
                                };
                            }
                            return caught;
                        "#
                    }
                }
            }),
        )
        .await;
        println!(
            "[LIVE PTC Step 4a - Typed ToolCallError] -> {}",
            r3["result"]["content"][0]["text"]
        );
        assert_eq!(r3["result"]["isError"], json!(false));
        let r3_text = r3["result"]["content"][0]["text"].as_str().unwrap();
        assert!(r3_text.contains("\"isTyped\": true"));
        assert!(r3_text.contains("\"name\": \"ToolCallError\""));

        let r4_syntax = http_post_mcp(
            addr,
            "live-tok",
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "run_code",
                    "arguments": {
                        "code": "const a: number = 1;\nconst b: string = 'ok';\nconst broken = (;"
                    }
                }
            }),
        )
        .await;
        println!(
            "[LIVE PTC Step 4b - TS Syntax Line Mapping] -> {}",
            r4_syntax["result"]["content"][0]["text"]
        );
        assert_eq!(r4_syntax["result"]["isError"], json!(true));
        let syn_text = r4_syntax["result"]["content"][0]["text"].as_str().unwrap();
        assert!(syn_text.contains("line 3"), "expected line 3, got: {syn_text}");

        // 5. Real HTTP run_code #4: Watchdog interrupt on infinite loop + clean VM recovery
        let t5 = std::time::Instant::now();
        let r5_timeout = http_post_mcp(
            addr,
            "live-tok",
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "run_code",
                    "arguments": {
                        "timeout_ms": 350,
                        "code": "state.beforeHang = 42; while (true) {}"
                    }
                }
            }),
        )
        .await;
        println!(
            "[LIVE PTC Step 5a - Watchdog Timeout] {}ms -> {}",
            t5.elapsed().as_millis(),
            r5_timeout["result"]["content"][0]["text"]
        );
        assert_eq!(r5_timeout["result"]["isError"], json!(true));
        let to_text = r5_timeout["result"]["content"][0]["text"].as_str().unwrap();
        assert!(to_text.contains("state_reset: true") || to_text.contains("timed out"));

        let r5_recover = http_post_mcp(
            addr,
            "live-tok",
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "run_code",
                    "arguments": {
                        "code": "return { hasOldState: state.beforeHang !== undefined, fresh: true };"
                    }
                }
            }),
        )
        .await;
        println!(
            "[LIVE PTC Step 5b - Post-Timeout VM Recovery] -> {}",
            r5_recover["result"]["content"][0]["text"]
        );
        assert_eq!(r5_recover["result"]["isError"], json!(false));
        let rec_text = r5_recover["result"]["content"][0]["text"].as_str().unwrap();
        assert!(rec_text.contains("\"hasOldState\": false"));
        assert!(rec_text.contains("\"fresh\": true"));

        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn session_id_preserves_protocol_version_sse_and_delete() {
        let app = test_app_state();

        // 1. initialize with 2025-11-25 issues Mcp-Session-Id
        let init_body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-11-25" }
            })
            .to_string(),
        );
        let (status, init_headers, _) =
            decode_body(mcp_post(State(app.clone()), auth_headers(), init_body).await).await;
        assert_eq!(status, StatusCode::OK);
        let sid = init_headers
            .get(&HEADER_MCP_SESSION_ID)
            .and_then(|v| v.to_str().ok())
            .expect("initialize returns Mcp-Session-Id")
            .to_string();
        assert!(sid.starts_with("mcps_"));

        // 2. Subsequent tools/list with Mcp-Session-Id but NO MCP-Protocol-Version keeps 2025-11-25
        let mut h2 = auth_headers();
        h2.insert(HEADER_MCP_SESSION_ID, HeaderValue::from_str(&sid).unwrap());
        let list_body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            })
            .to_string(),
        );
        let (st2, res_h2, _) =
            decode_body(mcp_post(State(app.clone()), h2.clone(), list_body).await).await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(
            res_h2
                .get(&HEADER_MCP_PROTOCOL_VERSION)
                .and_then(|v| v.to_str().ok()),
            Some("2025-11-25")
        );

        // 3. tools/call with Accept: text/event-stream returns SSE event stream
        let mut sse_h = h2.clone();
        sse_h.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream, application/json"),
        );
        let call_body = Bytes::from(
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "get_workspace",
                    "arguments": { "include_entries": false },
                    "_meta": { "progressToken": "prog-1" }
                }
            })
            .to_string(),
        );
        let sse_res = mcp_post(State(app.clone()), sse_h, call_body).await;
        assert_eq!(sse_res.status(), StatusCode::OK);
        let ct = sse_res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.contains("text/event-stream"), "got content-type: {ct}");
        let raw_sse = String::from_utf8(
            to_bytes(sse_res.into_body(), usize::MAX).await.unwrap().to_vec(),
        )
        .unwrap();
        assert!(raw_sse.contains("event: message"), "sse body: {raw_sse}");
        assert!(raw_sse.contains("workspace_root"), "sse body: {raw_sse}");

        // 4. DELETE /mcp cleans up session
        let del_res = mcp_delete(State(app), h2).await;
        assert_eq!(del_res.status(), StatusCode::OK);
    }
}
