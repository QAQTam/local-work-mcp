use clap::{Parser, ValueEnum};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum CodeMode {
    /// Expose `run_code` (PTC) alongside core MCP tools
    #[default]
    Hybrid,
    /// Expose only `get_workspace` + `run_code` (pure PTC mode)
    Only,
    /// Disable `run_code`
    Off,
}

impl CodeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hybrid => "Hybrid (工具 + run_code)",
            Self::Only => "Only (仅 get_workspace + run_code)",
            Self::Off => "Off (关闭)",
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "local-work", about = "Local Work MCP Server with OAuth 2.1 and QAQHarness")]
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

    /// Expose all QAQHarness tools instead of the core tool set
    #[arg(long)]
    pub all_tools: bool,

    /// Code Mode (PTC) exposure mode: hybrid | only | off
    #[arg(long, value_enum, env = "CODE_MODE")]
    pub code_mode: Option<CodeMode>,

    /// Shorthand for --code-mode only (expose only get_workspace + run_code)
    #[arg(long)]
    pub code_mode_only: bool,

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
    #[serde(default = "default_shell")]
    pub default_shell: String,
    #[serde(default)]
    pub default_pty: bool,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub code_mode: CodeMode,
}

fn default_port() -> u16 {
    3000
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    600_000
}
fn default_shell() -> String {
    "bash".to_string()
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub config_path: PathBuf,
    pub config_dir: PathBuf,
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
    pub default_shell: String,
    pub default_pty: bool,
    pub allowed_tools: Vec<String>,
    pub all_tools: bool,
    pub code_mode: CodeMode,
}

#[derive(Debug, Clone)]
pub struct WorkspaceState {
    inner: Arc<RwLock<PathBuf>>,
    config_path: Option<PathBuf>,
}

impl WorkspaceState {
    pub fn new(initial: PathBuf, config_path: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(initial)),
            config_path,
        }
    }

    pub fn get(&self) -> PathBuf {
        self.inner.read().unwrap().clone()
    }

    pub fn display(&self) -> String {
        clean_path_display(&self.get())
    }

    pub fn set(&self, candidate: PathBuf) -> Result<String, String> {
        if !candidate.exists() {
            fs::create_dir_all(&candidate).map_err(|e| format!("无法创建目录: {e}"))?;
        }
        if !candidate.is_dir() {
            return Err("所选路径不是文件夹".to_string());
        }
        let canonical = fs::canonicalize(&candidate).unwrap_or(candidate);
        let display = clean_path_display(&canonical);
        {
            let mut guard = self.inner.write().unwrap();
            *guard = canonical;
        }
        if let Some(cfg_path) = &self.config_path {
            persist_workspace_root(cfg_path, &display)
                .map_err(|e| format!("已切换工作区但写入配置失败: {e}"))?;
        }
        Ok(display)
    }
}

#[derive(Clone)]
pub struct CodeModeState {
    inner: Arc<RwLock<CodeMode>>,
    config_path: Option<PathBuf>,
}

impl CodeModeState {
    pub fn new(initial: CodeMode, config_path: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(initial)),
            config_path,
        }
    }

    pub fn get(&self) -> CodeMode {
        *self.inner.read().unwrap()
    }

    pub fn set(&self, mode: CodeMode) -> Result<CodeMode, String> {
        {
            let mut guard = self.inner.write().unwrap();
            *guard = mode;
        }
        if let Some(cfg_path) = &self.config_path {
            let val = serde_json::to_value(mode)
                .map_err(|e| format!("序列化 Code Mode 失败: {e}"))?;
            persist_config_key(cfg_path, "codeMode", val)
                .map_err(|e| format!("已切换模式但写入配置失败: {e}"))?;
        }
        Ok(mode)
    }
}

pub fn clean_path_display(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn persist_config_key(
    config_path: &Path,
    key: &str,
    value: serde_json::Value,
) -> Result<(), std::io::Error> {
    let mut map = if config_path.exists() {
        let raw = fs::read_to_string(config_path)?;
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw)
            .unwrap_or_default()
    } else {
        serde_json::Map::new()
    };
    map.insert(key.to_string(), value);
    let json = serde_json::to_string_pretty(&map).map_err(std::io::Error::other)?;
    fs::write(config_path, json)
}

fn persist_workspace_root(config_path: &Path, workspace_display: &str) -> Result<(), std::io::Error> {
    persist_config_key(
        config_path,
        "workspaceRoot",
        serde_json::Value::String(workspace_display.to_string()),
    )
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn detect_bash(configured: &str) -> String {
    if !configured.trim().is_empty() && Path::new(configured).exists() {
        return configured.to_string();
    }
    let mut candidates: Vec<PathBuf> = vec![PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")];
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local_app_data)
                .join(r"Programs\Niubash\winuxcmd\bin\bash.exe"),
        );
    }
    for c in candidates {
        if c.exists() {
            return c.to_string_lossy().to_string();
        }
    }
    "bash".to_string()
}

fn resolve_config_path(arg_path: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if arg_path.is_absolute() {
        return Ok(arg_path.to_path_buf());
    }
    let cwd = std::env::current_dir()?;
    let direct = cwd.join(arg_path);
    if direct.exists() {
        return Ok(direct);
    }
    // When launched via Explorer / target\release\local-work.exe, search ancestor dirs
    // of the executable and cwd before creating a brand new config in target\release.
    if arg_path == Path::new(".mcp-config.json") {
        if let Ok(exe) = std::env::current_exe() {
            for dir in exe.ancestors().skip(1).take(5) {
                let candidate = dir.join(arg_path);
                if candidate.exists() {
                    return Ok(candidate);
                }
            }
        }
        for dir in cwd.ancestors().skip(1).take(4) {
            let candidate = dir.join(arg_path);
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }
    Ok(direct)
}

fn resolve_relative_to(base: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

pub fn load_config(args: &CliArgs) -> Result<AppConfig, Box<dyn std::error::Error>> {
    let config_path = resolve_config_path(&args.config)?;
    let config_dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let config_dir = fs::canonicalize(&config_dir)
        .map(|p| {
            let s = p.to_string_lossy();
            PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
        })
        .unwrap_or(config_dir);

    let mut file_cfg: ConfigFile = if config_path.exists() {
        let raw = fs::read_to_string(&config_path)?;
        serde_json::from_str(&raw)?
    } else {
        let default_ws = config_dir.join("workspace");
        fs::create_dir_all(&default_ws)?;
        let initial = ConfigFile {
            port: 3000,
            host: String::new(),
            workspace_root: default_ws.to_string_lossy().to_string(),
            client_id: format!("local-work-{}", random_hex(4)),
            client_secret: random_hex(20),
            approval_password: random_hex(6),
            enable_bash: true,
            exec_timeout_ms: default_timeout(),
            public_origin: String::new(),
            tls_cert_path: String::new(),
            tls_key_path: String::new(),
            bash_path: String::new(),
            default_shell: default_shell(),
            default_pty: false,
            allowed_tools: Vec::new(),
            code_mode: CodeMode::Hybrid,
        };
        fs::write(&config_path, serde_json::to_string_pretty(&initial)?)?;
        initial
    };

    if file_cfg.client_id.is_empty() {
        file_cfg.client_id = format!("local-work-{}", random_hex(4));
    }
    if file_cfg.client_secret.is_empty() {
        file_cfg.client_secret = random_hex(20);
    }
    if file_cfg.approval_password.is_empty() {
        file_cfg.approval_password = random_hex(6);
    }

    let ws = match &args.workspace {
        Some(w) => w.clone(),
        None if !file_cfg.workspace_root.is_empty() => {
            resolve_relative_to(&config_dir, &file_cfg.workspace_root)
        }
        None => config_dir.join("workspace"),
    };
    fs::create_dir_all(&ws)?;
    let workspace_root = fs::canonicalize(&ws).unwrap_or(ws);

    let tls_cert_path = if file_cfg.tls_cert_path.trim().is_empty() {
        None
    } else {
        Some(resolve_relative_to(&config_dir, file_cfg.tls_cert_path.trim()))
    };
    let tls_key_path = if file_cfg.tls_key_path.trim().is_empty() {
        None
    } else {
        Some(resolve_relative_to(&config_dir, file_cfg.tls_key_path.trim()))
    };

    let shell = if file_cfg.default_shell.trim().is_empty() {
        default_shell()
    } else {
        file_cfg.default_shell.trim().to_string()
    };

    let config_path_clean = fs::canonicalize(&config_path)
        .map(|p| PathBuf::from(clean_path_display(&p)))
        .unwrap_or(config_path);

    let code_mode = if args.code_mode_only {
        CodeMode::Only
    } else {
        args.code_mode.unwrap_or(file_cfg.code_mode)
    };

    Ok(AppConfig {
        config_path: config_path_clean,
        config_dir,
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
        default_shell: shell,
        default_pty: file_cfg.default_pty,
        allowed_tools: file_cfg.allowed_tools,
        all_tools: args.all_tools,
        code_mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_paths_against_config_dir() {
        let base = Path::new(r"D:\local-gemini-mcp");
        assert_eq!(
            resolve_relative_to(base, "certs/qaqtam.xyz.pem"),
            base.join("certs/qaqtam.xyz.pem")
        );
        assert_eq!(
            resolve_relative_to(base, r"D:\other\ws"),
            PathBuf::from(r"D:\other\ws")
        );
    }
}
