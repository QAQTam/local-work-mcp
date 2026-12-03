use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::oauth::{get_origin, OAuthState};
use crate::tools::{call_tool, list_tools};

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
    State(state): State<OAuthState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.verify_bearer(&headers) {
        return unauthorized_response(&state, &headers);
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

    // Notifications (no id) get 202 Accepted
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
            Ok(json!({
                "protocolVersion": client_proto,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "local-gemini-mcp",
                    "version": "0.2.0"
                }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": list_tools(&state.config) })),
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
            Ok(call_tool(&state.config, name, &args).await)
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

pub async fn mcp_other(State(state): State<OAuthState>, headers: HeaderMap) -> Response {
    if !state.verify_bearer(&headers) {
        return unauthorized_response(&state, &headers);
    }
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}
