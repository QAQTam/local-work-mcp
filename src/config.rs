use clap::Parser;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(name = "local-gemini-mcp", about = "Local Coding Agent MCP Server for Gemini App")]
pub struct CliArgs {
    /// Path to config file (default: .mcp-config.json)
    #[arg(short, long, default_value = ".mcp-config.json")]
    pub config: PathBuf,

    /// Override workspace root directory
    #[arg(short, long, env = "WORKSPACE_ROOT")]
    pub workspace: Option<PathBuf>,

    /// Override listen port
    #[arg(short, long, env = "PORT")]
    pub port: Option<u16>,

    /// Disable bash execution tool
    #[arg(long)]
    pub no_bash: bool,

    /// Run without cpui desktop window (headless mode)
    #[arg(long)]
    pub headless: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigFile {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub workspace_root: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub approval_password: String,
    #[serde(default = "default_true", alias = "enableExec")]
    pub enable_bash: bool,
    #[serde(default = "default_timeout")]
    pub exec_timeout_ms: u64,
    #[serde(default)]
    pub public_origin: String,
    #[serde(default)]
    pub tls_cert_path: String,
    #[serde(default)]
    pub tls_key_path: String,
    #[serde(default)]
    pub bash_path: String,
}

fn default_port() -> u16 {
    3000
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    30_000
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub port: u16,
    pub host: String,
    pub workspace_root: PathBuf,
    pub client_id: String,
    pub client_secret: String,
    pub approval_password: String,
    pub enable_bash: bool,
    pub exec_timeout_ms: u64,
    pub public_origin: String,
    pub tls_cert_path: Option<PathBuf>,
    pub tls_key_path: Option<PathBuf>,
    pub bash_path: String,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn detect_bash(configured: &str) -> String {
    if !configured.trim().is_empty() && Path::new(configured).exists() {
        return configured.to_string();
    }
    let candidates = [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Users\QAQTam\AppData\Local\Programs\Niubash\winuxcmd\bin\bash.exe",
    ];
    for c in candidates {
        if Path::new(c).exists() {
            return c.to_string();
        }
    }
    "bash".to_string()
}

pub fn load_config(args: &CliArgs) -> Result<AppConfig, Box<dyn std::error::Error>> {
    let config_path = if args.config.is_absolute() {
        args.config.clone()
    } else {
        std::env::current_dir()?.join(&args.config)
    };

    let mut file_cfg: ConfigFile = if config_path.exists() {
        let raw = fs::read_to_string(&config_path)?;
        serde_json::from_str(&raw)?
    } else {
        let default_ws = std::env::current_dir()?.join("workspace");
        fs::create_dir_all(&default_ws)?;
        let initial = ConfigFile {
            port: 3000,
            host: String::new(),
            workspace_root: default_ws.to_string_lossy().to_string(),
            client_id: format!("gemini-local-{}", random_hex(4)),
            client_secret: random_hex(20),
            approval_password: random_hex(6),
            enable_bash: true,
            exec_timeout_ms: 30_000,
            public_origin: String::new(),
            tls_cert_path: String::new(),
            tls_key_path: String::new(),
            bash_path: String::new(),
        };
        fs::write(&config_path, serde_json::to_string_pretty(&initial)?)?;
        initial
    };

    if file_cfg.client_id.is_empty() {
        file_cfg.client_id = format!("gemini-local-{}", random_hex(4));
    }
    if file_cfg.client_secret.is_empty() {
        file_cfg.client_secret = random_hex(20);
    }
    if file_cfg.approval_password.is_empty() {
        file_cfg.approval_password = random_hex(6);
    }

    let ws = match &args.workspace {
        Some(w) => w.clone(),
        None if !file_cfg.workspace_root.is_empty() => PathBuf::from(&file_cfg.workspace_root),
        None => std::env::current_dir()?.join("workspace"),
    };
    fs::create_dir_all(&ws)?;
    let workspace_root = fs::canonicalize(&ws).unwrap_or(ws);

    let tls_cert_path = if file_cfg.tls_cert_path.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(&file_cfg.tls_cert_path))
    };
    let tls_key_path = if file_cfg.tls_key_path.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(&file_cfg.tls_key_path))
    };

    Ok(AppConfig {
        port: args.port.unwrap_or(file_cfg.port),
        host: file_cfg.host,
        workspace_root,
        client_id: file_cfg.client_id,
        client_secret: file_cfg.client_secret,
        approval_password: file_cfg.approval_password,
        enable_bash: file_cfg.enable_bash && !args.no_bash,
        exec_timeout_ms: file_cfg.exec_timeout_ms,
        public_origin: file_cfg.public_origin,
        tls_cert_path,
        tls_key_path,
        bash_path: detect_bash(&file_cfg.bash_path),
    })
}
