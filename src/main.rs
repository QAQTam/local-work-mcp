mod config;
mod events;
mod gui;
mod mcp;
mod oauth;
mod qaqh_bridge;

use axum::{
    extract::{Request, State},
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
use events::{EventStatus, MonitorBus, ServerSummary};
use mcp::{mcp_other, mcp_post, McpAppState};
use oauth::{
    authorization_server_metadata, authorize_get, authorize_post, protected_resource_metadata,
    token_post, OAuthState,
};
use qaqh_bridge::QaqhBridge;

async fn log_requests(
    State(bus): State<Arc<MonitorBus>>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let res = next.run(req).await;
    let code = res.status().as_u16();
    println!("[{}] {} -> {}", method, uri, code);
    if uri.path() != "/mcp" && uri.path() != "/health" {
        bus.push(
            "http",
            format!("{method} {uri}"),
            if code < 400 {
                EventStatus::Info
            } else {
                EventStatus::Error
            },
            format!("HTTP {code}"),
            format!("{method} {uri} -> {code}"),
        );
    }
    res
}

async fn run_server(
    cfg: Arc<config::AppConfig>,
    bus: Arc<MonitorBus>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let oauth = OAuthState::new(cfg.clone());
    let bridge = QaqhBridge::new(cfg.workspace_root.clone(), Arc::clone(&bus));
    let tool_count = bridge.list_mcp_tools().len();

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
    let endpoint_url = if !cfg.public_origin.trim().is_empty() {
        format!("{}/mcp", cfg.public_origin.trim_end_matches('/'))
    } else {
        format!("{proto}://{addr}/mcp")
    };

    bus.set_summary(ServerSummary {
        endpoint_url: endpoint_url.clone(),
        workspace_root: cfg.workspace_root.to_string_lossy().to_string(),
        client_id: cfg.client_id.clone(),
        approval_password: cfg.approval_password.clone(),
        tool_count,
    });
    bus.push(
        "server",
        "服务已启动",
        EventStatus::Ok,
        format!("{endpoint_url} ({tool_count} 个 QAQHarness 工具)"),
        format!(
            "Endpoint: {endpoint_url}\nWorkspace: {}\nTools: {tool_count}",
            cfg.workspace_root.display()
        ),
    );

    println!("\n=== Local Gemini MCP Server (Rust + QAQHarness + CPUI) ===");
    println!("Listening on:      {proto}://{addr}/mcp");
    println!("Public Endpoint:   {endpoint_url}");
    println!("Workspace Root:    {}", cfg.workspace_root.display());
    println!("QAQHarness Tools:  {tool_count} tools loaded");
    println!("\n--- Gemini App OAuth 配置 ---");
    println!("OAuth 客户端 ID:   {}", cfg.client_id);
    println!("OAuth 客户端密钥: {}", cfg.client_secret);
    println!("本地授权密码:      {}", cfg.approval_password);
    println!("==========================================================\n");

    let mcp_state = McpAppState {
        oauth: oauth.clone(),
        bridge,
        bus: Arc::clone(&bus),
    };

    let ws_display = cfg.workspace_root.to_string_lossy().to_string();
    let oauth_routes = Router::new()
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
        .with_state(oauth);

    let mcp_routes = Router::new()
        .route("/mcp", post(mcp_post).get(mcp_other).delete(mcp_other))
        .with_state(mcp_state);

    let app = oauth_routes
        .merge(mcp_routes)
        .layer(middleware::from_fn_with_state(bus, log_requests));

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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = CliArgs::parse();
    let cfg = Arc::new(load_config(&args)?);
    let bus = MonitorBus::new();

    if args.headless {
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async {
            if let Err(e) = run_server(cfg, bus).await {
                eprintln!("Server error: {e}");
                std::process::exit(1);
            }
        });
        return Ok(());
    }

    let bg_cfg = Arc::clone(&cfg);
    let bg_bus = Arc::clone(&bus);
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("Failed to create Tokio runtime: {e}");
                return;
            }
        };
        rt.block_on(async move {
            if let Err(e) = run_server(bg_cfg, bg_bus).await {
                eprintln!("Server error: {e}");
            }
        });
    });

    gui::run_monitor_gui(bus)?;
    Ok(())
}
