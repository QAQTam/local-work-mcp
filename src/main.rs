mod config;
mod events;
mod gui;
mod jobs;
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

use config::{load_config, CliArgs, CodeModeState, WorkspaceState};
use events::{EventStatus, MonitorBus, ServerSummary};
use mcp::{mcp_delete, mcp_other, mcp_post, McpAppState, McpSessionStore};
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

fn bind_tcp_listener(addr: SocketAddr, only_v6: bool) -> std::io::Result<std::net::TcpListener> {
    let domain = match addr {
        SocketAddr::V4(_) => socket2::Domain::IPV4,
        SocketAddr::V6(_) => socket2::Domain::IPV6,
    };
    let socket = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    if addr.is_ipv6() && only_v6 {
        socket.set_only_v6(true)?;
    }
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

async fn run_server(
    cfg: Arc<config::AppConfig>,
    workspace: WorkspaceState,
    code_mode: CodeModeState,
    bus: Arc<MonitorBus>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let oauth = OAuthState::new(cfg.clone(), workspace.clone(), Arc::clone(&bus));
    let bridge =
        QaqhBridge::new_with_code_mode(Arc::clone(&cfg), workspace.clone(), code_mode.clone(), Arc::clone(&bus));
    {
        let bridge_for_refresh = bridge.clone();
        bus.set_summary_refresher(Arc::new(move || bridge_for_refresh.refresh_bus_summary()));
    }
    let tools = bridge.list_tool_descriptors();
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    let tool_names_str = tool_names.join(", ");
    let tool_count = tools.len();
    let active_mode = code_mode.get();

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
    let listen_url = format!("{proto}://{addr}/mcp");
    let endpoint_url = if !cfg.public_origin.trim().is_empty() {
        format!("{}/mcp", cfg.public_origin.trim_end_matches('/'))
    } else {
        listen_url.clone()
    };
    let workspace_display = workspace.display();

    bus.set_summary(ServerSummary {
        endpoint_url: endpoint_url.clone(),
        listen_url: listen_url.clone(),
        workspace_root: workspace_display.clone(),
        client_id: cfg.client_id.clone(),
        client_secret: cfg.client_secret.clone(),
        approval_password: cfg.approval_password.clone(),
        has_tls,
        default_shell: cfg.default_shell.clone(),
        default_pty: cfg.default_pty,
        code_mode: active_mode.label().to_string(),
        tool_count,
        tools,
    });
    bus.push(
        "server",
        "服务已启动",
        EventStatus::Ok,
        format!(
            "{endpoint_url} (MCP {}, {tool_count} 个工具, shell={}, pty={}, code_mode={:?})",
            mcp::MCP_PROTOCOL_LATEST, cfg.default_shell, cfg.default_pty, active_mode
        ),
        format!(
            "Endpoint: {endpoint_url}\nListen: {listen_url}\nMCP Protocol: {} (stateless + initialize compat)\nWorkspace: {workspace_display}\nDefault Shell: {}\nDefault PTY: {}\nCode Mode: {}\nTools ({tool_count}): {tool_names_str}",
            mcp::MCP_PROTOCOL_LATEST, cfg.default_shell, cfg.default_pty, active_mode.label()
        ),
    );

    println!("\n=== Local Work MCP Server (Rust + QAQHarness + CPUI) ===");
    println!("Listening on:      {proto}://{addr}/mcp");
    println!("Public Endpoint:   {endpoint_url}");
    println!(
        "MCP Protocol:      {} (stateless + initialize compat)",
        mcp::MCP_PROTOCOL_LATEST
    );
    println!("Workspace Root:    {workspace_display}");
    println!("Default Shell:     {}", cfg.default_shell);
    println!("Default PTY:       {}", cfg.default_pty);
    println!("QAQHarness Tools:  {tool_count} tools ({tool_names_str})");
    println!("\n--- MCP OAuth 2.1 连接配置 ---");
    println!("OAuth 客户端 ID:   {}", cfg.client_id);
    println!("OAuth 客户端密钥: {}", cfg.client_secret);
    println!("本地授权密码:      {}", cfg.approval_password);
    println!("==========================================================\n");

    let mcp_state = McpAppState {
        oauth: oauth.clone(),
        bridge,
        bus: Arc::clone(&bus),
        sessions: McpSessionStore::default(),
    };

    let health_workspace = workspace.clone();
    let oauth_routes = Router::new()
        .route(
            "/health",
            get(move || {
                let ws = health_workspace.display();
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
        .route("/mcp", post(mcp_post).get(mcp_other).delete(mcp_delete))
        .with_state(mcp_state);

    let app = oauth_routes
        .merge(mcp_routes)
        .layer(middleware::from_fn_with_state(bus, log_requests));

    if let (Some(cert), Some(key)) = (&cfg.tls_cert_path, &cfg.tls_key_path) {
        let tls_cfg = RustlsConfig::from_pem_file(cert, key).await?;
        let primary_listener = bind_tcp_listener(addr, false)?;
        if cfg.host.trim().is_empty() {
            let v6_addr = SocketAddr::new(
                std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
                cfg.port,
            );
            match bind_tcp_listener(v6_addr, true)
                .and_then(|listener| axum_server::from_tcp_rustls(listener, tls_cfg.clone()))
            {
                Ok(v6_server) => {
                    let app_v6 = app.clone();
                    tokio::spawn(async move {
                        if let Err(e) = v6_server.serve(app_v6.into_make_service()).await {
                            eprintln!("IPv6 listener ({v6_addr}) note: {e}");
                        }
                    });
                }
                Err(e) => {
                    eprintln!("IPv6 listener ({v6_addr}) note: {e}");
                }
            }
        }
        axum_server::from_tcp_rustls(primary_listener, tls_cfg)?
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
    let workspace = WorkspaceState::new(cfg.workspace_root.clone(), Some(cfg.config_path.clone()));
    let code_mode = CodeModeState::new(cfg.code_mode, Some(cfg.config_path.clone()));
    let bus = MonitorBus::new();

    if args.headless {
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async {
            if let Err(e) = run_server(cfg, workspace, code_mode, bus).await {
                eprintln!("Server error: {e}");
                std::process::exit(1);
            }
        });
        return Ok(());
    }

    let bg_cfg = Arc::clone(&cfg);
    let bg_ws = workspace.clone();
    let bg_cm = code_mode.clone();
    let bg_bus = Arc::clone(&bus);
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("Failed to create Tokio runtime: {e}");
                return;
            }
        };
        let err_bus = Arc::clone(&bg_bus);
        rt.block_on(async move {
            if let Err(e) = run_server(bg_cfg, bg_ws, bg_cm, bg_bus).await {
                eprintln!("Server error: {e}");
                err_bus.push(
                    "server",
                    "服务启动失败",
                    EventStatus::Error,
                    e.to_string(),
                    format!("Server failed to start: {e}"),
                );
            }
        });
    });

    gui::run_monitor_gui(bus, workspace, code_mode)?;
    Ok(())
}
