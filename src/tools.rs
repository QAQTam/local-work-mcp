use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::fs;
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::AppConfig;

const MAX_OUTPUT_CHARS: usize = 32_000;
const IGNORED_DIRS: &[&str] = &["node_modules", ".git", "target", ".next", "dist", "build"];

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn resolve_safe_path(workspace_root: &Path, input_path: &str) -> Result<PathBuf, String> {
    let raw = if Path::new(input_path).is_absolute() {
        PathBuf::from(input_path)
    } else {
        workspace_root.join(input_path)
    };
    let normalized = normalize_lexical(&raw);
    let root_norm = normalize_lexical(workspace_root);
    if !normalized.starts_with(&root_norm) {
        return Err(format!(
            "Access denied: \"{input_path}\" is outside workspace root ({})",
            workspace_root.display()
        ));
    }
    Ok(normalized)
}

fn truncate_text(text: String) -> String {
    if text.len() <= MAX_OUTPUT_CHARS {
        return text;
    }
    let mut end = MAX_OUTPUT_CHARS;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [truncated {} bytes]",
        &text[..end],
        text.len() - end
    )
}

fn tool_ok(text: impl Into<String>) -> Value {
    json!({
        "content": [{ "type": "text", "text": text.into() }]
    })
}

fn tool_err(text: impl Into<String>) -> Value {
    json!({
        "content": [{ "type": "text", "text": text.into() }],
        "isError": true
    })
}

pub fn list_tools(config: &AppConfig) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "list_dir",
            "description": "List files and directories inside the workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside workspace (default '.')" }
                }
            }
        }),
        json!({
            "name": "find_files",
            "description": "Recursively find files in the workspace matching a substring (case-insensitive).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Substring to match against relative file paths" },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 500 }
                }
            }
        }),
        json!({
            "name": "read_file",
            "description": "Read a text file with 1-based line numbers. Optionally specify start_line and end_line.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path relative to workspace" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "write_file",
            "description": "Create or overwrite a file inside the workspace. Parent directories are created automatically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path relative to workspace" },
                    "content": { "type": "string", "description": "Full file content to write" }
                },
                "required": ["path", "content"]
            }
        }),
        json!({
            "name": "edit_file",
            "description": "Replace exact target text in a file with replacement text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path relative to workspace" },
                    "target": { "type": "string", "minLength": 1, "description": "Exact text to find" },
                    "replacement": { "type": "string", "description": "Text to replace target with" },
                    "replace_all": { "type": "boolean", "description": "Replace all occurrences instead of requiring a single match" }
                },
                "required": ["path", "target", "replacement"]
            }
        }),
    ];

    if config.enable_bash {
        tools.push(json!({
            "name": "bash",
            "description": "Execute a bash command inside the workspace directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "minLength": 1, "description": "Bash command to execute" },
                    "cwd": { "type": "string", "description": "Working directory relative to workspace (default '.')" },
                    "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 120000 }
                },
                "required": ["command"]
            }
        }));
    }

    tools
}

pub async fn call_tool(config: &AppConfig, name: &str, args: &Value) -> Value {
    match name {
        "list_dir" => {
            let dir_arg = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let abs = match resolve_safe_path(&config.workspace_root, dir_arg) {
                Ok(p) => p,
                Err(e) => return tool_err(e),
            };
            let mut entries = match fs::read_dir(&abs).await {
                Ok(rd) => rd,
                Err(e) => return tool_err(e.to_string()),
            };
            let mut items = Vec::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
                let fname = entry.file_name().to_string_lossy().to_string();
                let size = if is_dir {
                    0
                } else {
                    entry.metadata().await.map(|m| m.len()).unwrap_or(0)
                };
                items.push((is_dir, fname, size));
            }
            items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            if items.is_empty() {
                return tool_ok("(empty directory)");
            }
            let lines: Vec<String> = items
                .into_iter()
                .map(|(is_dir, fname, size)| {
                    if is_dir {
                        format!("[DIR]  {fname}/")
                    } else {
                        format!("[FILE] {fname} ({size} B)")
                    }
                })
                .collect();
            tool_ok(lines.join("\n"))
        }

        "find_files" => {
            let needle = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let max_results = args
                .get("max_results")
                .and_then(|v| v.as_u64())
                .unwrap_or(100)
                .clamp(1, 500) as usize;

            let mut results = Vec::new();
            let mut stack = vec![config.workspace_root.clone()];
            while let Some(dir) = stack.pop() {
                if results.len() >= max_results {
                    break;
                }
                let Ok(mut rd) = fs::read_dir(&dir).await else {
                    continue;
                };
                while let Ok(Some(entry)) = rd.next_entry().await {
                    if results.len() >= max_results {
                        break;
                    }
                    let fname = entry.file_name().to_string_lossy().to_string();
                    let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
                    if is_dir {
                        if !IGNORED_DIRS.contains(&fname.as_str()) {
                            stack.push(entry.path());
                        }
                    } else if let Ok(rel) = entry.path().strip_prefix(&config.workspace_root) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if needle.is_empty() || rel_str.to_lowercase().contains(&needle) {
                            results.push(rel_str);
                        }
                    }
                }
            }
            if results.is_empty() {
                tool_ok("No matching files found.")
            } else {
                results.sort();
                tool_ok(results.join("\n"))
            }
        }

        "read_file" => {
            let Some(file_arg) = args.get("path").and_then(|v| v.as_str()) else {
                return tool_err("Missing required parameter: path");
            };
            let abs = match resolve_safe_path(&config.workspace_root, file_arg) {
                Ok(p) => p,
                Err(e) => return tool_err(e),
            };
            let content = match fs::read_to_string(&abs).await {
                Ok(c) => c,
                Err(e) => return tool_err(e.to_string()),
            };
            let lines: Vec<&str> = content.lines().collect();
            let total = lines.len();
            if total == 0 {
                return tool_ok(format!("File: {file_arg} (empty, 0 lines)"));
            }
            let start = args
                .get("start_line")
                .and_then(|v| v.as_u64())
                .map(|n| n.max(1) as usize)
                .unwrap_or(1);
            let end = args
                .get("end_line")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).min(total))
                .unwrap_or((start + 399).min(total));

            if start > total {
                return tool_err(format!("File has {total} lines; start_line {start} is out of range."));
            }
            let rel = abs
                .strip_prefix(&config.workspace_root)
                .unwrap_or(&abs)
                .to_string_lossy()
                .replace('\\', "/");
            let mut out = format!("File: {rel} (lines {start}-{end} of {total})\n");
            for (idx, line) in lines[start - 1..end].iter().enumerate() {
                out.push_str(&format!("{}: {}\n", start + idx, line));
            }
            tool_ok(truncate_text(out))
        }

        "write_file" => {
            let Some(file_arg) = args.get("path").and_then(|v| v.as_str()) else {
                return tool_err("Missing required parameter: path");
            };
            let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
                return tool_err("Missing required parameter: content");
            };
            let abs = match resolve_safe_path(&config.workspace_root, file_arg) {
                Ok(p) => p,
                Err(e) => return tool_err(e),
            };
            if let Some(parent) = abs.parent() {
                if let Err(e) = fs::create_dir_all(parent).await {
                    return tool_err(e.to_string());
                }
            }
            if let Err(e) = fs::write(&abs, content).await {
                return tool_err(e.to_string());
            }
            let rel = abs
                .strip_prefix(&config.workspace_root)
                .unwrap_or(&abs)
                .to_string_lossy()
                .replace('\\', "/");
            tool_ok(format!("Wrote {} bytes to {rel}", content.len()))
        }

        "edit_file" => {
            let Some(file_arg) = args.get("path").and_then(|v| v.as_str()) else {
                return tool_err("Missing required parameter: path");
            };
            let Some(target) = args.get("target").and_then(|v| v.as_str()) else {
                return tool_err("Missing required parameter: target");
            };
            let Some(replacement) = args.get("replacement").and_then(|v| v.as_str()) else {
                return tool_err("Missing required parameter: replacement");
            };
            let replace_all = args
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let abs = match resolve_safe_path(&config.workspace_root, file_arg) {
                Ok(p) => p,
                Err(e) => return tool_err(e),
            };
            let original = match fs::read_to_string(&abs).await {
                Ok(c) => c,
                Err(e) => return tool_err(e.to_string()),
            };
            let count = original.matches(target).count();
            if count == 0 {
                return tool_err("Target text not found in file.");
            }
            if count > 1 && !replace_all {
                return tool_err(format!(
                    "Target text matched {count} times. Provide more context or set replace_all=true."
                ));
            }
            let updated = if replace_all {
                original.replace(target, replacement)
            } else {
                original.replacen(target, replacement, 1)
            };
            if let Err(e) = fs::write(&abs, updated).await {
                return tool_err(e.to_string());
            }
            let rel = abs
                .strip_prefix(&config.workspace_root)
                .unwrap_or(&abs)
                .to_string_lossy()
                .replace('\\', "/");
            tool_ok(format!(
                "Edited {rel} ({} replacement(s)).",
                if replace_all { count } else { 1 }
            ))
        }

        "bash" => {
            if !config.enable_bash {
                return tool_err("bash tool is disabled in configuration.");
            }
            let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
                return tool_err("Missing required parameter: command");
            };
            let cwd_arg = args.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");
            let abs_cwd = match resolve_safe_path(&config.workspace_root, cwd_arg) {
                Ok(p) => p,
                Err(e) => return tool_err(e),
            };
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(config.exec_timeout_ms)
                .clamp(1000, 120_000);

            let mut cmd = Command::new(&config.bash_path);
            cmd.arg("-lc")
                .arg(command)
                .current_dir(&abs_cwd)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }

            let child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => return tool_err(format!("Failed to launch bash ({}): {e}", config.bash_path)),
            };

            match timeout(Duration::from_millis(timeout_ms), child.wait_with_output()).await {
                Ok(Ok(output)) => {
                    let stdout = String::from_utf8_lossy(&output.stdout).trim_end().to_string();
                    let stderr = String::from_utf8_lossy(&output.stderr).trim_end().to_string();
                    let mut parts = Vec::new();
                    if !output.status.success() {
                        parts.push(format!("Exit code: {}", output.status.code().unwrap_or(-1)));
                    }
                    if !stdout.is_empty() {
                        parts.push(format!("STDOUT:\n{stdout}"));
                    }
                    if !stderr.is_empty() {
                        parts.push(format!("STDERR:\n{stderr}"));
                    }
                    let text = if parts.is_empty() {
                        "(command exited 0 with no output)".to_string()
                    } else {
                        truncate_text(parts.join("\n\n"))
                    };
                    if output.status.success() {
                        tool_ok(text)
                    } else {
                        tool_err(text)
                    }
                }
                Ok(Err(e)) => tool_err(format!("Bash execution error: {e}")),
                Err(_) => tool_err(format!("Command timed out after {timeout_ms} ms")),
            }
        }

        _ => tool_err(format!("Unknown tool: {name}")),
    }
}
