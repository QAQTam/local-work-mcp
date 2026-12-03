use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::events::{EventStatus, MonitorBus};
use crate::oauth::{get_origin, OAuthState};
use crate::qaqh_bridge::QaqhBridge;

#[derive(Clone)]
pub struct McpAppState {
    pub oauth: OAuthState,
    pub bridge: QaqhBridge,
    pub bus: Arc<MonitorBus>,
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

    let Some(id) = req.id else {
        return StatusCode::ACCEPTED.into_response();
    };

    let result = match req.method.as_str() {
        "initialize" => {
            let client_proto = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-03-26");
            app.bus.push(
                "mcp",
                "initialize",
                EventStatus::Info,
                format!("Gemini 客户端握手 (protocol {client_proto})"),
                serde_json::to_string_pretty(&req.params).unwrap_or_default(),
            );
            Ok(json!({
                "protocolVersion": client_proto,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "local-gemini-mcp",
                    "version": "0.3.0"
                }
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
            Ok(app.bridge.call_mcp_tool(name, args).await)
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    match result {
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
    }
}

pub async fn mcp_other(State(app): State<McpAppState>, headers: HeaderMap) -> Response {
    if !app.oauth.verify_bearer(&headers) {
        return unauthorized_response(&app.oauth, &headers);
    }
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}
