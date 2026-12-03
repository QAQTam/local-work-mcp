mod config;
mod mcp;
mod oauth;
mod tools;

use axum::{
    extract::Request,
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use axum_server::tls_rustls::RustlsConfig;
use clap::Parser;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;

use config::{load_config, CliArgs};
use mcp::{mcp_other, mcp_post};
use oauth::{
    authorization_server_metadata, authorize_get, authorize_post, protected_resource_metadata,
    token_post, OAuthState,
};

async fn log_requests(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let res = next.run(req).await;
    println!("[{}] {} -> {}", method, uri, res.status().as_u16());
    res
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let args = CliArgs::parse();
    let cfg = Arc::new(load_config(&args)?);
    let state = OAuthState::new(cfg.clone());

    let ws_display = cfg.workspace_root.to_string_lossy().to_string();
    let app = Router::new()
        .route(
            "/health",
            get(move || {
                let ws = ws_display.clone();
                async move { Json(json!({ "ok": true, "workspaceRoot": ws })) }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route("/oauth/authorize", get(authorize_get).post(authorize_post))
        .route("/oauth/token", post(token_post))
        .route("/mcp", post(mcp_post).get(mcp_other).delete(mcp_other))
        .layer(middleware::from_fn(log_requests))
        .with_state(state);

    let has_tls = cfg.tls_cert_path.is_some() && cfg.tls_key_path.is_some();
    let bind_ip: std::net::IpAddr = if !cfg.host.trim().is_empty() {
        cfg.host.parse()?
    } else if has_tls {
        "0.0.0.0".parse()?
    } else {
        "127.0.0.1".parse()?
    };
    let addr = SocketAddr::new(bind_ip, cfg.port);
    let proto = if has_tls { "https" } else { "http" };

    println!("\n=== Local Gemini MCP Server (Rust) ===");
    println!("Listening on:      {proto}://{addr}/mcp");
    println!("Workspace Root:    {}", cfg.workspace_root.display());
    println!("Bash Tool Enabled: {} ({})", cfg.enable_bash, cfg.bash_path);
    println!("\n--- Gemini App OAuth 配置 ---");
    println!("OAuth 客户端 ID:   {}", cfg.client_id);
    println!("OAuth 客户端密钥: {}", cfg.client_secret);
    println!("本地授权密码:      {}", cfg.approval_password);
    println!("\n提示: 可用 --workspace <目录> 启动，或编辑 .mcp-config.json。");
    println!("======================================\n");

    if let (Some(cert), Some(key)) = (&cfg.tls_cert_path, &cfg.tls_key_path) {
        let tls_cfg = RustlsConfig::from_pem_file(cert, key).await?;
        axum_server::bind_rustls(addr, tls_cfg)
            .serve(app.into_make_service())
            .await?;
    } else {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, app).await?;
    }

    Ok(())
}
