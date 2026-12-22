use qaqh_protocol::{ExecOutputSource, ExecSessionState, ExecStopReason};
use qaqh_tool_core::permission::PermissionLevel;
use qaqh_tool_core::tool_api::{
    CancellationToken, ExecCommandRequest, ExecCommandResult, ExecSessionHost, ResourceOomFact,
    SandboxMode, SandboxSpec, ToolCallContext, ToolCallSource, ToolError, ToolErrorKind,
    WriteStdinRequest,
};
use qaqh_tool_core::v2::{ErrorDetail, ErrorStage, NativeToolRegistry, ToolErrorCode, ToolFailure, V3ToolFailure};
use qaqh_tool_core::{ExecProgressSender, ExecSessionId, ToolCallOutcome, ToolRisk};
use qaqh_tools::permission::ToolCategory;
use qaqh_tools::process::exec_session::capture::ExecOutputWatermark;
use qaqh_tools::process::exec_session::{
    ExecSessionManager, ExecSessionPoll, ExecSessionPublisher, ExecSessionResult, ExecSessionStart,
    ExecSessionView,
};
use qaqh_tools::workspace::authorization::{admit, Admission, ToolInvocation};
use qaqh_tools::workspace::execution::dispatch_authorized_v2;
use qaqh_tools::workspace::registration::build_session_tool_surface;
use qaqh_tools::workspace::todo::MemoryTodoHost;
use qaqh_tools::workspace::ToolManager;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{AppConfig, CodeMode, CodeModeState, WorkspaceState};
use crate::events::{EventStatus, MonitorBus, ToolDescriptor};
use crate::jobs::JobRegistry;
use qaqh_tools::ptc::{
    render_ptc_sdk_instructions, PtcEngine, PtcToolDecl, RunFailureKind, RunOptions, RunOutcome,
    SandboxLimits, ToolHost,
};

const FILTERED_META_TOOLS: &[&str] = &["ask", "tool_search", "tool_call", "search", "read_image"];
const CORE_MCP_TOOLS: &[&str] = &[
    "get_workspace",
    "read",
    "edit",
    "write",
    "apply_patch",
    "glob",
    "grep",
    "exec_command",
    "write_stdin",
    "job_wait",
    "job_ctl",
];
const BASH_TOOLS: &[&str] = &["exec_command", "write_stdin", "job_wait", "job_ctl"];
const DEFAULT_MCP_SESSION_ID: &str = "local-work-mcp-session";
const MAX_PTC_SESSIONS: usize = 16;
const MCP_RUN_CODE_MAX_REPORT_CHARS: usize = 24_000;
const MCP_EXEC_MODEL_FACE_BUDGET_BYTES: u64 = 64 * 1024;
const MCP_EXEC_SPILL_TAIL_CHARS: usize = 1500;
const MCP_WRITE_STDIN_MAX_YIELD_MS: u64 = 40_000;
const MCP_JOB_WAIT_DEFAULT_MS: u64 = 25_000;
const MCP_JOB_WAIT_MAX_MS: u64 = 40_000;
const MCP_RUN_CODE_DEFAULT_TIMEOUT_MS: u64 = 25_000;
const MCP_RUN_CODE_MAX_TIMEOUT_MS: u64 = 40_000;
const PTC_BUDGET_SAFETY_MARGIN_MS: u64 = 2_000;

struct BusExecPublisher {
    bus: Arc<MonitorBus>,
    jobs: JobRegistry,
}

impl std::fmt::Debug for BusExecPublisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BusExecPublisher").finish()
    }
}

impl ExecSessionPublisher for BusExecPublisher {
    fn upsert(&self, view: ExecSessionView) {
        self.jobs.upsert(&view);
        if let Some(call_id) = view.origin_call_id.as_deref() {
            self.bus.bind_exec_session(call_id, view.id.as_str());
        }
    }

    fn output(
        &self,
        exec_session_id: &ExecSessionId,
        _start_offset: u64,
        _end_offset: u64,
        _source: ExecOutputSource,
        text: String,
        _watermark: &ExecOutputWatermark,
        _stream_dropped_bytes: u64,
    ) {
        self.jobs.append_output(exec_session_id.as_str(), &text);
        self.bus.append_exec_stream(exec_session_id.as_str(), &text);
    }

    fn finish(&self, view: ExecSessionView, transcript: String, _truncated: bool) {
        self.jobs.finish(&view, &transcript);
        let exit_msg = match view.state {
            ExecSessionState::Exited { exit_code } => format!("进程已退出 (exit={exit_code})"),
            _ => format!("进程状态: {:?}", view.state),
        };
        self.bus.update_exec_live_line(view.id.as_str(), exit_msg);
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ExecSessionBudget {
    delivered_bytes: u64,
    produced_bytes: u64,
    spilled: bool,
}

#[derive(Debug)]
struct McpExecSpillGate {
    sessions: Mutex<HashMap<String, ExecSessionBudget>>,
    jobs: Option<JobRegistry>,
}

impl Default for McpExecSpillGate {
    fn default() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            jobs: None,
        }
    }
}

impl McpExecSpillGate {
    fn with_jobs(jobs: JobRegistry) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            jobs: Some(jobs),
        }
    }

    fn tail_chars(text: &str, max_chars: usize) -> String {
        let count = text.chars().count();
        if count <= max_chars {
            return text.to_string();
        }
        text.chars().skip(count - max_chars).collect()
    }

    fn highlights_block(&self, exec_session_id: &str) -> String {
        let Some(snap) = self.jobs.as_ref().and_then(|j| j.get(exec_session_id)) else {
            return String::new();
        };
        if snap.error_highlights.is_empty() {
            return String::new();
        }
        let sample = snap
            .error_highlights
            .iter()
            .rev()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        format!("\nKey error/warning lines captured:\n{sample}\n")
    }

    fn apply(&self, result: &mut ExecSessionResult) {
        let Some(exec_session_id) = result.exec_session_id.clone() else {
            return;
        };
        let is_terminal = !matches!(result.outcome, ToolCallOutcome::Yielded { .. });
        let frame_bytes = result.output.len() as u64;
        if frame_bytes == 0 {
            if !is_terminal {
                result.output = format!(
                    "[job {exec_session_id} running in background — call job_wait({{ job_id: \"{exec_session_id}\" }}) to continue waiting (<=40s/call) or job_ctl({{ action: \"logs\", job_id: \"{exec_session_id}\" }})]"
                );
            } else {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(exec_session_id.as_str());
            }
            return;
        }

        enum Verdict {
            Direct,
            Spilled {
                delivered_bytes: u64,
                produced_bytes: u64,
                withheld_bytes: u64,
            },
            Suppressed {
                delivered_bytes: u64,
                produced_bytes: u64,
                withheld_bytes: u64,
            },
        }

        let verdict = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let budget = sessions.entry(exec_session_id.to_string()).or_default();
            budget.produced_bytes = budget.produced_bytes.saturating_add(frame_bytes);
            if budget.spilled {
                Verdict::Suppressed {
                    delivered_bytes: budget.delivered_bytes,
                    produced_bytes: budget.produced_bytes,
                    withheld_bytes: frame_bytes,
                }
            } else if budget.delivered_bytes.saturating_add(frame_bytes)
                > MCP_EXEC_MODEL_FACE_BUDGET_BYTES
            {
                budget.spilled = true;
                Verdict::Spilled {
                    delivered_bytes: budget.delivered_bytes,
                    produced_bytes: budget.produced_bytes,
                    withheld_bytes: frame_bytes,
                }
            } else {
                budget.delivered_bytes = budget.delivered_bytes.saturating_add(frame_bytes);
                Verdict::Direct
            }
        };

        match verdict {
            Verdict::Direct => {
                if !is_terminal {
                    result.output.push_str(&format!(
                        "\n[job {exec_session_id} still running — call job_wait({{ job_id: \"{exec_session_id}\" }}) to wait (<=40s/call) or job_ctl({{ action: \"logs\", job_id: \"{exec_session_id}\" }}) for full logs]"
                    ));
                }
            }
            Verdict::Spilled {
                delivered_bytes,
                produced_bytes,
                withheld_bytes,
            } => {
                let tail = Self::tail_chars(&result.output, MCP_EXEC_SPILL_TAIL_CHARS);
                let highlights = self.highlights_block(exec_session_id.as_str());
                result.output = format!(
                    "[exec output spooled to disk] job {exec_session_id} exceeded {} KiB inline budget (delivered {delivered_bytes} B, produced {produced_bytes} B, spooled {withheld_bytes} B). Full lossless log is preserved — inspect with job_ctl({{ action: \"logs\", job_id: \"{exec_session_id}\", grep: \"error\" }}).{highlights}\nTail:\n{tail}",
                    MCP_EXEC_MODEL_FACE_BUDGET_BYTES / 1024
                );
                result.output_truncated = true;
                result.omitted_bytes = result.omitted_bytes.saturating_add(withheld_bytes);
            }
            Verdict::Suppressed {
                delivered_bytes,
                produced_bytes,
                withheld_bytes,
            } => {
                let tail = Self::tail_chars(&result.output, MCP_EXEC_SPILL_TAIL_CHARS);
                let highlights = self.highlights_block(exec_session_id.as_str());
                let exit_note = result
                    .exit_code
                    .map(|code| format!(", exit_code={code}"))
                    .unwrap_or_default();
                result.output = format!(
                    "[exec output spooled to disk] job {exec_session_id} inline stream compacted (delivered {delivered_bytes} B, produced {produced_bytes} B, spooled {withheld_bytes} B{exit_note}). Full lossless log available via job_ctl({{ action: \"logs\", job_id: \"{exec_session_id}\", tail_lines: 100 }}).{highlights}\nTail:\n{tail}"
                );
                result.output_truncated = true;
                result.omitted_bytes = result.omitted_bytes.saturating_add(withheld_bytes);
            }
        }

        if is_terminal {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(exec_session_id.as_str());
        }
    }
}

#[derive(Debug)]
struct ManagerExecHost {
    manager: Arc<ExecSessionManager>,
    publisher: Arc<dyn ExecSessionPublisher>,
    spill_gate: McpExecSpillGate,
}

impl ManagerExecHost {
    fn to_core_result(result: ExecSessionResult) -> ExecCommandResult {
        ExecCommandResult {
            outcome: result.outcome,
            exec_session_id: result.exec_session_id,
            output: result.output,
            output_truncated: result.output_truncated,
            omitted_bytes: result.omitted_bytes,
            exit_code: result.exit_code,
            timed_out: result.timed_out,
            cancelled: result.cancelled,
            input_bytes_written: result.input_bytes_written,
            resource_oom: result.resource_oom.map(|fact| ResourceOomFact {
                scope: fact.scope,
                peak_rss_bytes: fact.peak_rss_bytes,
                recovery_hint: fact.recovery_hint,
            }),
        }
    }
}

impl ExecSessionHost for ManagerExecHost {
    fn exec_command(
        &self,
        context: &ToolCallContext,
        request: ExecCommandRequest,
    ) -> Result<ExecCommandResult, ToolError> {
        let mut result = self
            .manager
            .start(
                ExecSessionStart {
                    owner_session_id: context.session_id.clone(),
                    origin_turn_id: "LOCAL-WORK".into(),
                    origin_call_id: context.call_id.clone(),
                    command: request.command,
                    cwd: request.cwd,
                    argv: request.argv,
                    env: request.env,
                    tty: request.tty,
                    timeout_ms: request.timeout_ms,
                    yield_time_ms: request.yield_time_ms,
                    max_output_bytes: request.max_output_chars as usize * 4,
                    cancellation: context.cancellation.shared_flag(),
                    sandbox_spec: request.sandbox_spec,
                },
                Arc::clone(&self.publisher),
            )
            .map_err(|error| ToolError::new(ToolErrorKind::Execution, error.message))?;
        self.spill_gate.apply(&mut result);
        Ok(Self::to_core_result(result))
    }

    fn write_stdin(
        &self,
        context: &ToolCallContext,
        request: WriteStdinRequest,
    ) -> Result<ExecCommandResult, ToolError> {
        let mut result = self
            .manager
            .poll(ExecSessionPoll {
                exec_session_id: request.exec_session_id,
                owner_session_id: context.session_id.clone(),
                chars: request.chars,
                yield_time_ms: request.yield_time_ms,
                max_output_bytes: request.max_output_chars as usize * 4,
                cancellation: context.cancellation.shared_flag(),
            })
            .map_err(|error| ToolError::new(ToolErrorKind::Execution, error.message))?;
        self.spill_gate.apply(&mut result);
        Ok(Self::to_core_result(result))
    }
}

struct PtcSessionPool {
    engines: HashMap<String, PtcEngine>,
    order: VecDeque<String>,
}

impl PtcSessionPool {
    fn new() -> Self {
        Self {
            engines: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get_or_spawn(&mut self, session_id: &str) -> PtcEngine {
        if let Some(engine) = self.engines.get(session_id) {
            if let Some(pos) = self.order.iter().position(|s| s == session_id) {
                self.order.remove(pos);
            }
            self.order.push_back(session_id.to_string());
            return engine.clone();
        }
        while self.engines.len() >= MAX_PTC_SESSIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.engines.remove(&oldest);
            } else {
                break;
            }
        }
        let engine = PtcEngine::spawn(SandboxLimits::default());
        self.engines.insert(session_id.to_string(), engine.clone());
        self.order.push_back(session_id.to_string());
        engine
    }

    fn remove(&mut self, session_id: &str) {
        self.engines.remove(session_id);
        if let Some(pos) = self.order.iter().position(|s| s == session_id) {
            self.order.remove(pos);
        }
    }
}

#[derive(Clone)]
pub struct QaqhBridge {
    manager: Arc<Mutex<ToolManager>>,
    registry: NativeToolRegistry,
    exec_manager: Arc<ExecSessionManager>,
    exec_host: Arc<dyn ExecSessionHost>,
    jobs: JobRegistry,
    ptc_sessions: Arc<Mutex<PtcSessionPool>>,
    workspace: WorkspaceState,
    bus: Arc<MonitorBus>,
    call_seq: Arc<AtomicU64>,
    enable_bash: bool,
    all_tools: bool,
    allowed_tools: Vec<String>,
    default_shell: String,
    default_pty: bool,
    exec_timeout_ms: u64,
    code_mode: CodeModeState,
}

impl QaqhBridge {
    #[allow(dead_code)]
    pub fn new(config: Arc<AppConfig>, workspace: WorkspaceState, bus: Arc<MonitorBus>) -> Self {
        let code_mode = CodeModeState::new(config.code_mode, None);
        Self::new_with_code_mode(config, workspace, code_mode, bus)
    }

    pub fn new_with_code_mode(
        config: Arc<AppConfig>,
        workspace: WorkspaceState,
        code_mode: CodeModeState,
        bus: Arc<MonitorBus>,
    ) -> Self {
        if !config.bash_path.trim().is_empty()
            && std::path::Path::new(&config.bash_path).is_file()
        {
            qaqh_tools::process::exec::register_shell(&config.bash_path);
        }
        let todo_host = Arc::new(MemoryTodoHost::default());
        let surface = build_session_tool_surface(todo_host, Vec::new());
        let exec_manager = Arc::new(ExecSessionManager::new());
        let jobs = JobRegistry::new();
        let publisher: Arc<dyn ExecSessionPublisher> = Arc::new(BusExecPublisher {
            bus: Arc::clone(&bus),
            jobs: jobs.clone(),
        });
        let exec_host: Arc<dyn ExecSessionHost> = Arc::new(ManagerExecHost {
            manager: Arc::clone(&exec_manager),
            publisher,
            spill_gate: McpExecSpillGate::with_jobs(jobs.clone()),
        });
        Self {
            manager: surface.manager,
            registry: surface.registry,
            exec_manager,
            exec_host,
            jobs,
            ptc_sessions: Arc::new(Mutex::new(PtcSessionPool::new())),
            workspace,
            bus,
            call_seq: Arc::new(AtomicU64::new(1)),
            enable_bash: config.enable_bash,
            all_tools: config.all_tools,
            allowed_tools: config.allowed_tools.clone(),
            default_shell: config.default_shell.clone(),
            default_pty: config.default_pty,
            exec_timeout_ms: config.exec_timeout_ms,
            code_mode,
        }
    }

    fn ptc_engine_for(&self, session_id: &str) -> PtcEngine {
        self.ptc_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_spawn(session_id)
    }

    pub fn drop_session(&self, session_id: &str) {
        self.ptc_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        let _ = self.exec_manager.shutdown_session(session_id);
    }

    #[cfg(test)]
    pub fn code_mode(&self) -> CodeMode {
        self.code_mode.get()
    }

    pub fn refresh_bus_summary(&self) {
        let mode_label = self.code_mode.get().label().to_string();
        let tools = self.list_tool_descriptors();
        self.bus.set_tools_and_mode(mode_label, tools);
    }

    pub fn is_ptc_subtool_exposed(&self, name: &str) -> bool {
        if name == "run_code" {
            return false;
        }
        if FILTERED_META_TOOLS.contains(&name) {
            return false;
        }
        if !self.enable_bash && BASH_TOOLS.contains(&name) {
            return false;
        }
        if self.all_tools {
            return true;
        }
        if !self.allowed_tools.is_empty() {
            return self.allowed_tools.iter().any(|allowed| allowed == name);
        }
        CORE_MCP_TOOLS.contains(&name)
    }

    pub fn is_tool_exposed(&self, name: &str) -> bool {
        let mode = self.code_mode.get();
        if name == "run_code" {
            return mode != CodeMode::Off;
        }
        if mode == CodeMode::Only {
            return name == "get_workspace";
        }
        self.is_ptc_subtool_exposed(name)
    }

    fn run_code_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Body of `async function __qaq_main__(tools, state, console)` in erasable TypeScript/JS. Call `await tools.<name>(args)` and use `return` or `console.log(...)` for output."
                },
                "timeout_ms": {
                    "type": "integer",
                    "default": MCP_RUN_CODE_DEFAULT_TIMEOUT_MS,
                    "minimum": 250,
                    "maximum": MCP_RUN_CODE_MAX_TIMEOUT_MS,
                    "description": "Watchdog wall-clock budget in ms (default 25000, max 40000 to stay safely inside 60s cloud MCP timeouts)."
                },
                "reset": {
                    "type": "boolean",
                    "default": false,
                    "description": "Reset the persistent cross-turn `state` object before running."
                },
                "brief": {
                    "type": "string",
                    "description": "Optional short summary (<=30 chars) of what this program is doing, shown in the local monitor UI."
                }
            },
            "required": ["code"],
            "additionalProperties": false
        })
    }

    fn compact_ptc_signature(decl: &PtcToolDecl) -> String {
        let required: HashSet<&str> = decl
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut fields: Vec<String> = decl
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|props| {
                let mut keys: Vec<&String> = props
                    .keys()
                    .filter(|k| k.as_str() != "brief")
                    .collect();
                keys.sort_by_key(|k| (!required.contains(k.as_str()), k.as_str()));
                keys.into_iter()
                    .take(6)
                    .map(|k| {
                        if required.contains(k.as_str()) {
                            k.clone()
                        } else {
                            format!("{k}?")
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(total) = decl
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().filter(|k| k.as_str() != "brief").count())
        {
            if total > fields.len() {
                fields.push("…".to_string());
            }
        }
        format!("tools.{}({{{}}})", decl.name, fields.join(", "))
    }

    fn run_code_description(&self) -> String {
        let mut decls = self.ptc_tool_decls();
        decls.sort_by(|a, b| a.name.cmp(&b.name));
        let sigs: Vec<String> = decls.iter().map(Self::compact_ptc_signature).collect();
        format!(
            "Execute an async TypeScript/JavaScript function body in an isolated QuickJS sandbox (`oxc` TS-strip + `rquickjs`). Inside `code`, call `await tools.<name>(args)`, share data across turns via `state` (preserved across normal JS/ToolCallError exceptions; pass `reset: true` to clear), run parallel reads via `Promise.all`/`Promise.allSettled`, and catch typed `ToolCallError {{ tool, stage, code, retryable, detail, hint }}`. Cuts multi-step cloud MCP round-trips; subcall waits auto-clamp to remaining timeout_ms (<=40s). Available `tools`: {}",
            sigs.join("; ")
        )
    }

    fn job_wait_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "Single background job/exec_session_id to wait on."
                },
                "job_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Wait on multiple background jobs concurrently."
                },
                "mode": {
                    "type": "string",
                    "enum": ["any", "all"],
                    "default": "any",
                    "description": "Whether to return as soon as any job completes/matches (`any`, default) or wait for all (`all`)."
                },
                "wait_ms": {
                    "type": "integer",
                    "default": MCP_JOB_WAIT_DEFAULT_MS,
                    "minimum": 250,
                    "maximum": MCP_JOB_WAIT_MAX_MS,
                    "description": "Max wait window for THIS request in ms (default 25000, hard cap 40000 to stay safely inside 60s cloud timeouts). Does NOT kill jobs when wait_ms elapses."
                },
                "until_regex": {
                    "type": "string",
                    "description": "Optional regex; wake early as soon as any awaited job outputs a matching line (e.g. 'Listening on|Compiled')."
                },
                "tail_lines": {
                    "type": "integer",
                    "default": 30,
                    "minimum": 1,
                    "maximum": 200,
                    "description": "Number of recent log lines to include per job."
                },
                "brief": {
                    "type": "string",
                    "description": "Optional short summary (<=30 chars) of what this call is doing, shown in the local monitor UI."
                }
            },
            "additionalProperties": false
        })
    }

    fn job_wait_description() -> &'static str {
        "Wait for one or more long-running background `exec_command` jobs (`exec_session_id` / `job_id`) to finish or match `until_regex`. Safe under 60s cloud timeouts (each call caps wait_ms at 40s and never kills running jobs); call again to keep waiting. Works even if a job finished minutes ago."
    }

    fn job_ctl_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "logs", "kill"],
                    "description": "`list`: list active/recent jobs; `logs`: read or grep full lossless disk log of a job; `kill`: stop a running job."
                },
                "job_id": {
                    "type": "string",
                    "description": "Target job_id (required for `logs` and `kill`)."
                },
                "tail_lines": {
                    "type": "integer",
                    "default": 80,
                    "minimum": 1,
                    "maximum": 500,
                    "description": "For `logs`: return last N lines when neither `from_line` nor `grep` is set."
                },
                "from_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "For `logs`: 1-based start line for paginated reading."
                },
                "max_lines": {
                    "type": "integer",
                    "default": 120,
                    "minimum": 1,
                    "maximum": 500,
                    "description": "For `logs`: max lines to return for `from_line` or `grep`."
                },
                "grep": {
                    "type": "string",
                    "description": "For `logs`: case-insensitive regex filter over the full lossless job log."
                },
                "include_finished": {
                    "type": "boolean",
                    "default": true,
                    "description": "For `list`: include recently finished jobs (default true)."
                },
                "brief": {
                    "type": "string",
                    "description": "Optional short summary (<=30 chars) of what this call is doing, shown in the local monitor UI."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn job_ctl_description() -> &'static str {
        "Manage background `exec_command` jobs: `list` active/recent jobs (recovers ids after any timeout/disconnect), `logs` to read/grep full lossless on-disk logs (never lost to truncation), or `kill` a running job."
    }

    fn ptc_tool_decls(&self) -> Vec<PtcToolDecl> {
        let mut decls = Vec::new();
        if self.is_ptc_subtool_exposed("get_workspace") {
            decls.push(PtcToolDecl {
                name: "get_workspace".to_string(),
                description: self.get_workspace_description(),
                input_schema: Self::get_workspace_schema(),
            });
        }
        if self.is_ptc_subtool_exposed("job_wait") {
            decls.push(PtcToolDecl {
                name: "job_wait".to_string(),
                description: Self::job_wait_description().to_string(),
                input_schema: Self::job_wait_schema(),
            });
        }
        if self.is_ptc_subtool_exposed("job_ctl") {
            decls.push(PtcToolDecl {
                name: "job_ctl".to_string(),
                description: Self::job_ctl_description().to_string(),
                input_schema: Self::job_ctl_schema(),
            });
        }
        for def in self.registry.tool_defs() {
            let name = def.function.name;
            if !self.is_ptc_subtool_exposed(name.as_str()) {
                continue;
            }
            let description = self.patch_tool_description(name.as_str(), def.function.description);
            let input_schema = self.patch_tool_parameters(name.as_str(), def.function.parameters);
            decls.push(PtcToolDecl {
                name,
                description,
                input_schema,
            });
        }
        decls
    }

    pub fn mcp_instructions(&self) -> String {
        if self.code_mode.get() == CodeMode::Off {
            return crate::mcp::SERVER_INSTRUCTIONS.to_string();
        }
        let sdk = render_ptc_sdk_instructions(&self.ptc_tool_decls());
        format!("{}\n\n{sdk}", crate::mcp::SERVER_INSTRUCTIONS)
    }

    fn get_workspace_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "include_entries": {
                    "type": "boolean",
                    "description": "Whether to include top-level entries inside the workspace root (default: true)."
                },
                "brief": {
                    "type": "string",
                    "description": "Optional short summary (<=30 chars) of what this call is doing, shown in the local monitor UI."
                }
            },
            "additionalProperties": false
        })
    }

    fn get_workspace_description(&self) -> String {
        format!(
            "Get the active local workspace root directory, OS, default shell, and top-level directory entries. Current active workspace: `{}` (os={}, default_shell={}).",
            self.workspace.display(),
            std::env::consts::OS,
            self.default_shell
        )
    }

    fn inject_brief_property(params: &mut Value) {
        if let Some(props) = params.get_mut("properties").and_then(|p| p.as_object_mut()) {
            props
                .entry("brief".to_string())
                .or_insert_with(|| {
                    json!({
                        "type": "string",
                        "description": "Optional short summary (<=30 chars) of what this call is doing, shown in the local monitor UI."
                    })
                });
        }
    }

    fn patch_tool_parameters(&self, name: &str, mut params: Value) -> Value {
        let confirm_exposed = self.is_tool_exposed("confirm_apply");
        match name {
            "exec_command" => {
                if let Some(props) = params.get_mut("properties").and_then(|p| p.as_object_mut()) {
                    if !self.default_pty {
                        if let Some(tty_obj) = props.get_mut("tty").and_then(|t| t.as_object_mut()) {
                            tty_obj.insert("default".to_string(), json!(false));
                            tty_obj.insert(
                                "description".to_string(),
                                json!("Allocate PTY (default false; set true only for interactive programs needing stdin)."),
                            );
                        }
                    }
                    if self.exec_timeout_ms > 0 {
                        if let Some(timeout_obj) =
                            props.get_mut("timeout_ms").and_then(|t| t.as_object_mut())
                        {
                            timeout_obj.insert("default".to_string(), json!(self.exec_timeout_ms));
                            timeout_obj.insert(
                                "description".to_string(),
                                json!(format!(
                                    "Hard deadline in ms (default {}ms; stops process tree on expiry).",
                                    self.exec_timeout_ms
                                )),
                            );
                        }
                    }
                }
            }
            "read" => {
                if let Some(props) = params.get_mut("properties").and_then(|p| p.as_object_mut()) {
                    props.remove("if_hash");
                    if let Some(item_props) = props
                        .get_mut("requests")
                        .and_then(|r| r.get_mut("items"))
                        .and_then(|i| i.get_mut("properties"))
                        .and_then(|p| p.as_object_mut())
                    {
                        item_props.remove("if_hash");
                    }
                }
            }
            "write" => {
                if let Some(props) = params.get_mut("properties").and_then(|p| p.as_object_mut()) {
                    props.remove("expected_hash");
                    if !confirm_exposed {
                        props.remove("dry_run");
                    }
                }
            }
            "apply_patch" if !confirm_exposed => {
                if let Some(props) =
                    params.get_mut("properties").and_then(|p| p.as_object_mut())
                {
                    props.remove("dry_run");
                }
            }
            "write_stdin" => {
                if let Some(yield_obj) = params
                    .get_mut("properties")
                    .and_then(|p| p.get_mut("yield_time_ms"))
                    .and_then(|y| y.as_object_mut())
                {
                    yield_obj.insert("maximum".to_string(), json!(MCP_WRITE_STDIN_MAX_YIELD_MS));
                    yield_obj.insert(
                        "description".to_string(),
                        json!(format!(
                            "Wait ms (5000..={MCP_WRITE_STDIN_MAX_YIELD_MS} poll; 250..=30000 send; capped below 60s MCP request timeout)."
                        )),
                    );
                }
            }
            _ => {}
        }
        Self::inject_brief_property(&mut params);
        params
    }

    fn patch_tool_description(&self, name: &str, original: String) -> String {
        match name {
            "read" => "Read text file(s) with line numbers; supports batching up to 8 via `requests`.".to_string(),
            "apply_patch" => "Apply a structured patch wrapped in `*** Begin Patch` ... `*** End Patch` using `*** Update File: <path>`, `*** Add File: <path>`, `*** Delete File: <path>`, bare `@@` hunk headers (not unified `@@ -1,2 +1,2 @@`), and ` `/`+`/`-` line prefixes. Atomic pre-check.".to_string(),
            "exec_command" => {
                let pty_note = if self.default_pty {
                    "PTY enabled by default"
                } else {
                    "defaults to non-PTY; pass `tty: true` only for interactive programs needing stdin"
                };
                if self.exec_timeout_ms > 0 {
                    format!(
                        "Run a shell command ({pty_note}; `yield_time_ms` <=30s controls THIS HTTP wait; background `timeout_ms` defaults to {}ms). Long commands safely detach and return `exec_session_id` (job_id) with full disk logging — use `job_wait` to wait across 60s boundaries and `job_ctl` to inspect/grep logs or kill.",
                        self.exec_timeout_ms
                    )
                } else {
                    format!(
                        "Run a shell command ({pty_note}; `yield_time_ms` <=30s controls THIS HTTP wait). Long commands safely detach and return `exec_session_id` (job_id) with full disk logging — use `job_wait` to wait across 60s boundaries and `job_ctl` to inspect/grep logs or kill."
                    )
                }
            }
            "write_stdin" => format!(
                "Send stdin keystrokes to a running `exec_session_id` (or poll with empty `chars`, capped at {MCP_WRITE_STDIN_MAX_YIELD_MS}ms). For waiting on non-interactive long jobs, prefer `job_wait` and `job_ctl`. Sending non-empty `chars` requires `tty: true`; with `tty: false`, only empty `chars` or `\\u0003` (Ctrl-C) is supported."
            ),
            _ => original,
        }
    }

    fn tool_annotations_for(&self, name: &str) -> Value {
        if name == "get_workspace" {
            return json!({
                "title": "Get Workspace",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            });
        }
        if name == "run_code" {
            return json!({
                "title": "Run Code (PTC)",
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": true
            });
        }
        if name == "job_wait" {
            return json!({
                "title": "Wait for Background Job(s)",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            });
        }
        if name == "job_ctl" {
            return json!({
                "title": "Manage Background Jobs",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            });
        }
        let snapshot = self.registry.snapshot();
        if let Some(tool) = snapshot.get(name) {
            let spec = tool.spec();
            let read_only = spec.risk == ToolRisk::ReadOnly;
            let destructive = matches!(spec.risk, ToolRisk::Write | ToolRisk::Destructive);
            let open_world = matches!(spec.category, ToolCategory::Net)
                || matches!(name, "exec_command" | "write_stdin");
            return json!({
                "readOnlyHint": read_only,
                "destructiveHint": destructive,
                "idempotentHint": spec.capabilities.idempotent,
                "openWorldHint": open_world
            });
        }
        json!({})
    }

    fn extract_brief(args: &mut Value) -> Option<String> {
        args.as_object_mut()
            .and_then(|obj| obj.remove("brief"))
            .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
            .filter(|s| !s.is_empty())
    }

    fn short_path(raw: &str) -> String {
        let trimmed = raw.trim().trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            return ".".to_string();
        }
        trimmed
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(trimmed)
            .to_string()
    }

    fn compact_text(raw: &str, max_chars: usize) -> String {
        let line = raw
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let single_space: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out: String = single_space.chars().take(max_chars).collect();
        if single_space.chars().count() > max_chars {
            out.push('…');
        }
        out
    }

    fn count_patch_files(input: &str) -> usize {
        input
            .lines()
            .filter(|line| {
                line.starts_with("*** Update File: ")
                    || line.starts_with("*** Add File: ")
                    || line.starts_with("*** Delete File: ")
            })
            .count()
    }

    fn format_tool_action(
        name: &str,
        args: &Value,
        status: EventStatus,
        brief: Option<&str>,
        output_hint: Option<&str>,
    ) -> (String, String) {
        let (action_running, action_done, action_err, action_blk, target) = match name {
            "get_workspace" => (
                "正在检查工作区",
                "已检查工作区",
                "检查工作区失败",
                "检查工作区被拦截",
                String::new(),
            ),
            "read" => {
                let tgt = if let Some(reqs) = args.get("requests").and_then(Value::as_array) {
                    if reqs.len() == 1 {
                        reqs[0]
                            .get("path")
                            .or_else(|| reqs[0].get("file_path"))
                            .and_then(Value::as_str)
                            .map(Self::short_path)
                            .unwrap_or_else(|| "文件".to_string())
                    } else {
                        format!("{} 个文件", reqs.len())
                    }
                } else {
                    args.get("path")
                        .or_else(|| args.get("file_path"))
                        .and_then(Value::as_str)
                        .map(Self::short_path)
                        .unwrap_or_else(|| "文件".to_string())
                };
                ("正在读取", "已读取", "读取失败", "读取被拦截", tgt)
            }
            "edit" => {
                let tgt = args
                    .get("file_path")
                    .or_else(|| args.get("path"))
                    .or_else(|| args.get("file"))
                    .and_then(Value::as_str)
                    .map(Self::short_path)
                    .unwrap_or_else(|| "文件".to_string());
                ("正在编辑", "已编辑", "编辑失败", "编辑被拦截", tgt)
            }
            "write" => {
                let tgt = args
                    .get("path")
                    .or_else(|| args.get("file_path"))
                    .and_then(Value::as_str)
                    .map(Self::short_path)
                    .unwrap_or_else(|| "文件".to_string());
                ("正在写入", "已写入", "写入失败", "写入被拦截", tgt)
            }
            "apply_patch" => {
                let n = args
                    .get("input")
                    .or_else(|| args.get("patch"))
                    .and_then(Value::as_str)
                    .map(Self::count_patch_files)
                    .unwrap_or(0);
                let tgt = if n > 0 {
                    format!("{n} 个文件")
                } else {
                    "代码".to_string()
                };
                ("正在应用补丁", "已应用补丁", "应用补丁失败", "应用补丁被拦截", tgt)
            }
            "glob" => {
                let tgt = args
                    .get("pattern")
                    .and_then(Value::as_str)
                    .map(|p| Self::compact_text(p, 32))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "工作区".to_string());
                ("正在查找文件", "已查找文件", "查找文件失败", "查找文件被拦截", tgt)
            }
            "grep" => {
                let tgt = args
                    .get("pattern")
                    .and_then(Value::as_str)
                    .map(|p| format!("\"{}\"", Self::compact_text(p, 28)))
                    .unwrap_or_else(|| "内容".to_string());
                ("正在搜索", "已搜索", "搜索失败", "搜索被拦截", tgt)
            }
            "exec_command" => {
                let tgt = args
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(|c| Self::compact_text(c, 40))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "命令".to_string());
                ("正在运行", "已运行", "运行失败", "命令被拦截", tgt)
            }
            "write_stdin" => {
                let has_chars = args
                    .get("chars")
                    .and_then(Value::as_str)
                    .is_some_and(|c| !c.is_empty());
                if has_chars {
                    ("正在向终端输入", "已发送终端输入", "终端输入失败", "终端输入被拦截", String::new())
                } else {
                    ("正在等待终端输出", "已获取终端输出", "等待终端失败", "终端轮询被拦截", String::new())
                }
            }
            "job_wait" => {
                let tgt = args
                    .get("job_id")
                    .and_then(Value::as_str)
                    .map(|s| Self::compact_text(s, 24))
                    .or_else(|| {
                        args.get("job_ids")
                            .and_then(Value::as_array)
                            .map(|a| format!("{} 个任务", a.len()))
                    })
                    .unwrap_or_else(|| "后台任务".to_string());
                ("正在等待任务", "任务等待返回", "等待任务失败", "等待任务被拦截", tgt)
            }
            "job_ctl" => {
                let act = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("list");
                let tgt = match act {
                    "list" => "任务列表".to_string(),
                    "logs" => "任务日志".to_string(),
                    "kill" => "终止任务".to_string(),
                    other => other.to_string(),
                };
                ("正在管理任务", "已处理任务", "管理任务失败", "管理任务被拦截", tgt)
            }
            "delete" => {
                let tgt = args
                    .get("path")
                    .and_then(Value::as_str)
                    .map(Self::short_path)
                    .unwrap_or_else(|| "文件".to_string());
                ("正在删除", "已删除", "删除失败", "删除被拦截", tgt)
            }
            "web_fetch" => {
                let tgt = args
                    .get("url")
                    .and_then(Value::as_str)
                    .map(|u| Self::compact_text(u, 36))
                    .unwrap_or_else(|| "网页".to_string());
                ("正在抓取网页", "已抓取网页", "抓取网页失败", "抓取网页被拦截", tgt)
            }
            "todo_write" | "todo_update" => (
                "正在更新待办",
                "已更新待办",
                "更新待办失败",
                "更新待办被拦截",
                String::new(),
            ),
            "run_code" => (
                "正在执行代码",
                "已执行代码",
                "执行代码失败",
                "执行代码被拦截",
                "PTC".to_string(),
            ),
            other => (
                "正在执行",
                "已完成",
                "执行失败",
                "执行被拦截",
                other.to_string(),
            ),
        };

        let verb = match status {
            EventStatus::Running | EventStatus::Info => action_running,
            EventStatus::Ok => action_done,
            EventStatus::Blocked => action_blk,
            EventStatus::Error => action_err,
        };
        let title = if target.is_empty() {
            verb.to_string()
        } else {
            format!("{verb} {target}")
        };

        let summary = if let Some(b) = brief.filter(|s| !s.is_empty()) {
            b.to_string()
        } else if let Some(hint) = output_hint.map(str::trim).filter(|s| !s.is_empty()) {
            Self::compact_text(hint, 96)
        } else if !target.is_empty() {
            target
        } else {
            name.to_string()
        };
        (title, summary)
    }

    fn normalize_tool_args(&self, name: &str, mut args: Value) -> Value {
        if name == "exec_command" {
            if let Some(obj) = args.as_object_mut() {
                if !self.default_pty && obj.get("tty").is_none_or(|v| v.is_null()) {
                    obj.insert("tty".to_string(), json!(false));
                }
                if self.exec_timeout_ms > 0
                    && obj.get("timeout_ms").is_none_or(|v| v.is_null())
                {
                    obj.insert("timeout_ms".to_string(), json!(self.exec_timeout_ms));
                }
                if let Some(ms) = obj.get("yield_time_ms").and_then(Value::as_u64) {
                    if ms > 30_000 {
                        obj.insert("yield_time_ms".to_string(), json!(30_000));
                    }
                }
            }
        } else if name == "write_stdin" {
            if let Some(obj) = args.as_object_mut() {
                if let Some(ms) = obj.get("yield_time_ms").and_then(Value::as_u64) {
                    if ms > MCP_WRITE_STDIN_MAX_YIELD_MS {
                        obj.insert("yield_time_ms".to_string(), json!(MCP_WRITE_STDIN_MAX_YIELD_MS));
                    }
                }
            }
        } else if name == "job_wait" {
            if let Some(obj) = args.as_object_mut() {
                if let Some(ms) = obj.get("wait_ms").and_then(Value::as_u64) {
                    obj.insert(
                        "wait_ms".to_string(),
                        json!(ms.clamp(250, MCP_JOB_WAIT_MAX_MS)),
                    );
                }
            }
        }
        args
    }

    fn clamp_args_to_ptc_budget(name: &str, mut args: Value, deadline: Instant) -> Value {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        let usable_ms = remaining_ms.saturating_sub(PTC_BUDGET_SAFETY_MARGIN_MS);
        let Some(obj) = args.as_object_mut() else {
            return args;
        };
        match name {
            "exec_command" => {
                let requested = obj
                    .get("yield_time_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(10_000);
                let clamped = requested.min(usable_ms.max(250)).clamp(250, 30_000);
                obj.insert("yield_time_ms".to_string(), json!(clamped));
            }
            "job_wait" => {
                let requested = obj
                    .get("wait_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(MCP_JOB_WAIT_DEFAULT_MS);
                let clamped = requested
                    .min(usable_ms.max(250))
                    .clamp(250, MCP_JOB_WAIT_MAX_MS);
                obj.insert("wait_ms".to_string(), json!(clamped));
            }
            "write_stdin" => {
                let has_chars = obj
                    .get("chars")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                let (min_ms, max_ms, default_ms) = if has_chars {
                    (250, 30_000, 250)
                } else {
                    (5_000, MCP_WRITE_STDIN_MAX_YIELD_MS, 5_000)
                };
                let requested = obj
                    .get("yield_time_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(default_ms);
                let clamped = requested.min(usable_ms.max(min_ms)).clamp(min_ms, max_ms);
                obj.insert("yield_time_ms".to_string(), json!(clamped));
            }
            _ => {}
        }
        args
    }

    fn cap_report_text(text: String) -> String {
        let total_chars = text.chars().count();
        if total_chars <= MCP_RUN_CODE_MAX_REPORT_CHARS {
            return text;
        }
        let head_budget = MCP_RUN_CODE_MAX_REPORT_CHARS * 2 / 3;
        let tail_budget = MCP_RUN_CODE_MAX_REPORT_CHARS.saturating_sub(head_budget + 240);
        let head: String = text.chars().take(head_budget).collect();
        let tail: String = text
            .chars()
            .skip(total_chars.saturating_sub(tail_budget))
            .collect();
        let omitted = total_chars.saturating_sub(head_budget + tail_budget);
        format!(
            "{head}\n\n…[run_code output truncated: omitted {omitted} chars to stay within cloud MCP budget; narrow your return value or write full results to a file]…\n\n{tail}"
        )
    }

    fn build_workspace_payload(&self, args: &Value) -> (Value, usize) {
        let include_entries = args
            .get("include_entries")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let workspace_root = self.workspace.get();
        let ws_display = self.workspace.display();

        let mut entries_vec: Vec<(String, &'static str)> = Vec::new();
        let mut truncated = false;
        if include_entries {
            if let Ok(read_dir) = std::fs::read_dir(&workspace_root) {
                for item in read_dir.flatten() {
                    let name = item.file_name().to_string_lossy().to_string();
                    let kind = match item.file_type() {
                        Ok(ft) if ft.is_dir() => "dir",
                        Ok(ft) if ft.is_symlink() => "symlink",
                        _ => "file",
                    };
                    entries_vec.push((name, kind));
                }
                entries_vec.sort_by(|a, b| {
                    let rank = |k: &str| if k == "dir" { 0 } else { 1 };
                    rank(a.1).cmp(&rank(b.1)).then_with(|| a.0.cmp(&b.0))
                });
                if entries_vec.len() > 100 {
                    entries_vec.truncate(100);
                    truncated = true;
                }
            }
        }

        let entries_json: Vec<Value> = entries_vec
            .iter()
            .map(|(name, kind)| json!({ "name": name, "kind": kind }))
            .collect();

        let mut payload = json!({
            "workspace_root": ws_display,
            "os": std::env::consts::OS,
            "default_shell": self.default_shell,
            "default_pty": self.default_pty,
            "enable_bash": self.enable_bash,
        });
        if include_entries {
            payload["entries"] = json!(entries_json);
            if truncated {
                payload["entries_truncated"] = json!(true);
            }
        }
        (payload, entries_vec.len())
    }

    fn execute_get_workspace(&self, args: &Value, brief: Option<String>) -> Value {
        let started = Instant::now();
        let ws_display = self.workspace.display();
        let (payload, entry_count) = self.build_workspace_payload(args);

        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let args_pretty = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
        let hint = format!("{ws_display} ({entry_count} 项)");
        let (title, summary) = Self::format_tool_action(
            "get_workspace",
            args,
            EventStatus::Ok,
            brief.as_deref(),
            Some(&hint),
        );
        let call_id = format!("mcp-call-{}", self.call_seq.fetch_add(1, Ordering::Relaxed));
        self.bus.finish_tool_call(
            &call_id,
            "get_workspace",
            title,
            EventStatus::Ok,
            summary,
            format!("Tool: get_workspace\nDuration: {elapsed_ms}ms\nArgs:\n{args_pretty}\n\nOutput:\n{text}"),
            brief,
            Some(elapsed_ms),
            Some(args_pretty),
            Some(text.clone()),
            None,
            None,
        );

        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        })
    }

    fn v3_failure_to_tool_failure(v3: V3ToolFailure, fallback_path: Option<String>) -> ToolFailure {
        let stage = match v3.stage.as_str() {
            "registry" => ErrorStage::Registry,
            "policy" => ErrorStage::Policy,
            "args_decode" => ErrorStage::ArgsDecode,
            "permission" => ErrorStage::Permission,
            "sandbox" => ErrorStage::Sandbox,
            "scheduler" => ErrorStage::Scheduler,
            "timeout" => ErrorStage::Timeout,
            "cancelled" => ErrorStage::Cancelled,
            "transport" => ErrorStage::Transport,
            "resource" => ErrorStage::Resource,
            _ => ErrorStage::Execution,
        };
        let code = ToolErrorCode::try_new(&v3.code).unwrap_or_else(|_| ToolErrorCode::io_fault());
        let path = fallback_path.unwrap_or_default();
        let detail = match v3.code.as_str() {
            "field_violation" => ErrorDetail::FieldViolation {
                field: "arguments".to_string(),
                reason: v3.summary.clone(),
            },
            "text_mismatch" => ErrorDetail::TextMismatch {
                path,
                reason: v3.summary.clone(),
            },
            "path_outside_workspace" => ErrorDetail::PathOutsideWorkspace { path },
            "sandbox_blocked" => ErrorDetail::SandboxBlocked {
                reason: v3.summary.clone(),
            },
            "policy_denied" => ErrorDetail::PolicyDenied {
                reason: v3.summary.clone(),
            },
            "process_exited" => ErrorDetail::ProcessExited { exit_code: -1 },
            "skipped_after_prior_failure" => ErrorDetail::SkippedAfterFailure {
                cause_call_id: String::new(),
            },
            "resource_missing" => ErrorDetail::ResourceMissing { path },
            "resource_oom_killed" => ErrorDetail::ResourceOom {
                scope: "exec".to_string(),
                peak_rss_bytes: None,
            },
            _ => ErrorDetail::IoFault {
                reason: v3.summary.clone(),
            },
        };
        let mut failure = ToolFailure::new(stage, code, detail);
        if v3.retryable {
            failure = failure.as_retryable();
        }
        if let Some(hint) = v3.recovery_hint {
            failure = failure.with_hint(hint);
        }
        failure
    }

    async fn run_job_wait_payload(
        &self,
        args: &Value,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        let mut job_ids: Vec<String> = Vec::new();
        if let Some(single) = args.get("job_id").and_then(Value::as_str).map(str::trim) {
            if !single.is_empty() {
                job_ids.push(single.to_string());
            }
        }
        if let Some(arr) = args.get("job_ids").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !job_ids.iter().any(|x| x == s) {
                        job_ids.push(s.to_string());
                    }
                }
            }
        }
        let wait_all = args
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("all"));
        let wait_ms = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(MCP_JOB_WAIT_DEFAULT_MS)
            .clamp(250, MCP_JOB_WAIT_MAX_MS);
        let until_regex = args.get("until_regex").and_then(Value::as_str);
        let tail_lines = args
            .get("tail_lines")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 200) as usize;

        self.jobs
            .wait_for_jobs(
                &job_ids,
                wait_all,
                Duration::from_millis(wait_ms),
                until_regex,
                tail_lines,
                cancel,
            )
            .await
    }

    fn run_job_ctl_payload(&self, session_id: &str, args: &Value) -> Result<Value, String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match action {
            "list" => {
                let include_finished = args
                    .get("include_finished")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                // Show jobs for this session (or all if using default stateless session)
                let owner_filter = (session_id != DEFAULT_MCP_SESSION_ID).then_some(session_id);
                let snaps = self.jobs.list(owner_filter, include_finished);
                let items: Vec<Value> = snaps.iter().map(|s| s.to_summary_json(8)).collect();
                Ok(json!({
                    "count": items.len(),
                    "jobs": items
                }))
            }
            "logs" => {
                let job_id = args
                    .get("job_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "job_ctl(logs) requires `job_id`.".to_string())?;
                let tail_lines = args
                    .get("tail_lines")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let from_line = args
                    .get("from_line")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let max_lines = args
                    .get("max_lines")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let grep = args.get("grep").and_then(Value::as_str);
                self.jobs
                    .read_logs(job_id, tail_lines, from_line, max_lines, grep)
            }
            "kill" => {
                let job_id = args
                    .get("job_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "job_ctl(kill) requires `job_id`.".to_string())?;
                let id = ExecSessionId::new(job_id.to_string());
                let owner = self
                    .exec_manager
                    .owner_session_id(&id)
                    .unwrap_or_else(|| session_id.to_string());
                let stop_res = self
                    .exec_manager
                    .stop(&owner, &id, ExecStopReason::UserStop);
                let stop_label = match stop_res {
                    qaqh_tools::process::exec_session::StopResult::StopRequested => {
                        self.jobs.mark_killed(job_id, "killed_by_user");
                        "stop_requested"
                    }
                    qaqh_tools::process::exec_session::StopResult::AlreadyFinished => {
                        "already_finished"
                    }
                    qaqh_tools::process::exec_session::StopResult::NotFound => "not_found",
                };
                Ok(json!({
                    "job_id": job_id,
                    "result": stop_label
                }))
            }
            other => Err(format!(
                "Invalid job_ctl action '{other}'. Expected one of: list, logs, kill."
            )),
        }
    }

    async fn execute_job_wait(&self, args: &Value, brief: Option<String>) -> Value {
        let started = Instant::now();
        let seq = self.call_seq.fetch_add(1, Ordering::Relaxed);
        let call_id = format!("mcp-call-{seq}");
        let args_pretty = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
        let (run_title, run_summary) =
            Self::format_tool_action("job_wait", args, EventStatus::Running, brief.as_deref(), None);
        let initial_exec = args
            .get("job_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.bus.begin_tool_call(
            &call_id,
            "job_wait",
            run_title,
            run_summary,
            format!("Tool: job_wait\nArgs:\n{args_pretty}"),
            brief.clone(),
            Some(args_pretty.clone()),
            initial_exec,
        );

        let res = self.run_job_wait_payload(args, None).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let (ok, status, text) = match res {
            Ok(payload) => (
                true,
                EventStatus::Ok,
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
            ),
            Err(err) => (false, EventStatus::Error, err),
        };
        let (done_title, done_summary) = Self::format_tool_action(
            "job_wait",
            args,
            status,
            brief.as_deref(),
            Some(&text),
        );
        self.bus.finish_tool_call(
            &call_id,
            "job_wait",
            done_title,
            status,
            done_summary,
            format!("Tool: job_wait\nDuration: {elapsed_ms}ms\nArgs:\n{args_pretty}\n\nOutput:\n{text}"),
            brief,
            Some(elapsed_ms),
            Some(args_pretty),
            Some(text.clone()),
            None,
            None,
        );
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": !ok
        })
    }

    fn execute_job_ctl(&self, session_id: &str, args: &Value, brief: Option<String>) -> Value {
        let started = Instant::now();
        let seq = self.call_seq.fetch_add(1, Ordering::Relaxed);
        let call_id = format!("mcp-call-{seq}");
        let args_pretty = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
        let res = self.run_job_ctl_payload(session_id, args);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let (ok, status, text) = match res {
            Ok(payload) => (
                true,
                EventStatus::Ok,
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
            ),
            Err(err) => (false, EventStatus::Error, err),
        };
        let (done_title, done_summary) = Self::format_tool_action(
            "job_ctl",
            args,
            status,
            brief.as_deref(),
            Some(&text),
        );
        self.bus.finish_tool_call(
            &call_id,
            "job_ctl",
            done_title,
            status,
            done_summary,
            format!("Tool: job_ctl\nDuration: {elapsed_ms}ms\nArgs:\n{args_pretty}\n\nOutput:\n{text}"),
            brief,
            Some(elapsed_ms),
            Some(args_pretty),
            Some(text.clone()),
            None,
            None,
        );
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": !ok
        })
    }

    #[allow(clippy::result_large_err)]
    #[allow(clippy::too_many_arguments)]
    async fn call_ptc_subcall(
        &self,
        session_id: &str,
        subcall_id: &str,
        parent_call_id: &str,
        name: &str,
        mut args: Value,
        deadline: Instant,
        run_abort: Arc<AtomicBool>,
    ) -> Result<Value, ToolFailure> {
        if !self.is_ptc_subtool_exposed(name) {
            return Err(ToolFailure::new(
                ErrorStage::Policy,
                ToolErrorCode::policy_denied(),
                ErrorDetail::PolicyDenied {
                    reason: format!("tool '{name}' is not enabled in PTC bridge"),
                },
            ));
        }

        let _ = Self::extract_brief(&mut args);
        if name == "get_workspace" {
            self.bus
                .update_call_live_line(parent_call_id, "检查工作区 (get_workspace)");
            let (payload, _) = self.build_workspace_payload(&args);
            let text =
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            return Ok(json!({
                "ok": true,
                "text": text,
                "workspace": payload
            }));
        }
        if name == "job_wait" {
            let clamped = Self::clamp_args_to_ptc_budget("job_wait", args, deadline);
            self.bus
                .update_call_live_line(parent_call_id, "等待后台任务 (job_wait)");
            let payload = self
                .run_job_wait_payload(&clamped, Some(&run_abort))
                .await
                .map_err(|reason| {
                    ToolFailure::new(
                        ErrorStage::ArgsDecode,
                        ToolErrorCode::field_violation(),
                        ErrorDetail::FieldViolation {
                            field: "job_wait".to_string(),
                            reason,
                        },
                    )
                })?;
            let text =
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            return Ok(json!({
                "ok": true,
                "text": text,
                "result": payload
            }));
        }
        if name == "job_ctl" {
            self.bus
                .update_call_live_line(parent_call_id, "管理后台任务 (job_ctl)");
            let payload = self
                .run_job_ctl_payload(session_id, &args)
                .map_err(|reason| {
                    ToolFailure::new(
                        ErrorStage::ArgsDecode,
                        ToolErrorCode::field_violation(),
                        ErrorDetail::FieldViolation {
                            field: "job_ctl".to_string(),
                            reason,
                        },
                    )
                })?;
            let text =
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            return Ok(json!({
                "ok": true,
                "text": text,
                "result": payload
            }));
        }

        let category = self
            .registry
            .snapshot()
            .get(name)
            .map(|t| t.spec().category)
            .ok_or_else(|| {
                ToolFailure::new(
                    ErrorStage::Registry,
                    ToolErrorCode::field_violation(),
                    ErrorDetail::FieldViolation {
                        field: "tool".to_string(),
                        reason: format!("unknown tool '{name}'"),
                    },
                )
            })?;

        if matches!(name, "write" | "apply_patch")
            && !self.is_ptc_subtool_exposed("confirm_apply")
            && args.get("dry_run").and_then(Value::as_bool) == Some(true)
        {
            return Err(ToolFailure::new(
                ErrorStage::ArgsDecode,
                ToolErrorCode::field_violation(),
                ErrorDetail::FieldViolation {
                    field: "dry_run".to_string(),
                    reason: "dry_run=true is disabled because confirm_apply is not exposed"
                        .to_string(),
                },
            ));
        }

        let args = self.normalize_tool_args(name, args);
        let args = Self::clamp_args_to_ptc_budget(name, args, deadline);
        let fallback_path = args
            .get("path")
            .or_else(|| args.get("file_path"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let (live_title, _) =
            Self::format_tool_action(name, &args, EventStatus::Running, None, None);
        self.bus.update_call_live_line(parent_call_id, live_title);

        let workspace_root = self.workspace.get();
        let invocation = ToolInvocation {
            session_id: session_id.to_string(),
            call_id: subcall_id.to_string(),
            tool_name: name.to_string(),
            args,
            category,
        };

        match admit(
            invocation,
            PermissionLevel::SkipPermissions as u8,
            &workspace_root,
            &HashSet::new(),
        ) {
            Admission::ApprovalRequired(challenge) => Err(ToolFailure::new(
                ErrorStage::Permission,
                ToolErrorCode::policy_denied(),
                ErrorDetail::PolicyDenied {
                    reason: challenge.reason().to_string(),
                },
            )),
            Admission::Denied(reason) => Err(ToolFailure::new(
                ErrorStage::Policy,
                ToolErrorCode::policy_denied(),
                ErrorDetail::PolicyDenied { reason },
            )),
            Admission::Authorized(authorized) => {
                // For `write_stdin` polling we can safely cancel on run_abort without killing the
                // background process; for `exec_command` we rely on budget-clamped `yield_time_ms`
                // so a background job isn't killed if `run_code` hits its soft deadline.
                let cancellation = CancellationToken::new();
                if name != "exec_command" {
                    let cancel_tok = cancellation.clone();
                    let abort_flag = Arc::clone(&run_abort);
                    tokio::spawn(async move {
                        while !cancel_tok.is_cancelled() {
                            if abort_flag.load(Ordering::Acquire) {
                                cancel_tok.cancel();
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    });
                }

                let context = ToolCallContext {
                    call_id: subcall_id.to_string(),
                    session_id: session_id.to_string(),
                    workspace_root: workspace_root.clone(),
                    permission_level: PermissionLevel::SkipPermissions,
                    sandbox: SandboxMode::Main,
                    sandbox_spec: SandboxSpec::for_permission(
                        workspace_root,
                        PermissionLevel::SkipPermissions,
                        false,
                    ),
                    exec_default_shell: Some(self.default_shell.clone()),
                    exec_max_output_chars: Some(32_000),
                    timeout: Duration::from_millis(self.exec_timeout_ms),
                    cancellation: cancellation.clone(),
                    exec_progress: None,
                    exec_host: Some(Arc::clone(&self.exec_host)),
                    official_web: None,
                    source: ToolCallSource::Model,
                };
                let dispatched = dispatch_authorized_v2(authorized, context, &self.manager).await;
                // Stop watcher task cleanly once subcall finishes
                cancellation.cancel();
                let Some(res) = dispatched else {
                    return Err(ToolFailure::new(
                        ErrorStage::Registry,
                        ToolErrorCode::field_violation(),
                        ErrorDetail::FieldViolation {
                            field: "tool".to_string(),
                            reason: format!("unknown tool '{name}'"),
                        },
                    ));
                };

                if !res.success {
                    if let Some(failure_v2) = res.failure_v2 {
                        return Err(failure_v2);
                    }
                    if let Some(v3) = res.failure {
                        return Err(Self::v3_failure_to_tool_failure(v3, fallback_path));
                    }
                    return Err(ToolFailure::new(
                        ErrorStage::Execution,
                        ToolErrorCode::io_fault(),
                        ErrorDetail::IoFault {
                            reason: res.content,
                        },
                    ));
                }

                let mut out = json!({
                    "ok": true,
                    "text": res.content,
                });
                if let Some(ToolCallOutcome::Yielded { exec_session_id }) = res.outcome {
                    out["yielded"] = json!(true);
                    out["exec_session_id"] = json!(exec_session_id.as_str());
                }
                Ok(out)
            }
        }
    }

    async fn execute_run_code(
        &self,
        session_id: &str,
        args: Value,
        brief: Option<String>,
    ) -> Value {
        let Some(code) = args.get("code").and_then(Value::as_str).map(str::to_string) else {
            return json!({
                "content": [{ "type": "text", "text": "run_code: missing required string argument `code`." }],
                "isError": true
            });
        };
        if code.trim().is_empty() {
            return json!({
                "content": [{ "type": "text", "text": "run_code: `code` must not be empty." }],
                "isError": true
            });
        }
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(MCP_RUN_CODE_DEFAULT_TIMEOUT_MS)
            .clamp(250, MCP_RUN_CODE_MAX_TIMEOUT_MS);
        let reset_state = args
            .get("reset")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let seq = self.call_seq.fetch_add(1, Ordering::Relaxed);
        let call_id = format!("mcp-call-{seq}");
        let args_pretty = serde_json::to_string_pretty(&args).unwrap_or_else(|_| args.to_string());
        let (run_title, run_summary) = Self::format_tool_action(
            "run_code",
            &args,
            EventStatus::Running,
            brief.as_deref(),
            None,
        );
        self.bus.begin_tool_call(
            &call_id,
            "run_code",
            run_title,
            run_summary,
            format!("Tool: run_code\nArgs:\n{args_pretty}"),
            brief.clone(),
            Some(args_pretty.clone()),
            None,
        );

        let started = Instant::now();
        let deadline = started + Duration::from_millis(timeout_ms);
        let run_abort = Arc::new(AtomicBool::new(false));
        let host = Arc::new(McpPtcHost {
            bridge: self.clone(),
            session_id: session_id.to_string(),
            parent_call_id: call_id.clone(),
            tokio_handle: tokio::runtime::Handle::current(),
            tool_names: self
                .ptc_tool_decls()
                .into_iter()
                .map(|d| d.name)
                .collect(),
            deadline,
            run_abort: Arc::clone(&run_abort),
        });

        let ptc = self.ptc_engine_for(session_id);
        let report_res = ptc
            .run(
                code.clone(),
                host,
                RunOptions {
                    timeout: Duration::from_millis(timeout_ms),
                    reset_state,
                    parent_call_id: call_id.clone(),
                    pause_depth: None,
                    cancel: None,
                    max_subcalls: Some(128),
                    run_abort: Some(run_abort),
                },
            )
            .await;

        let elapsed_ms = started.elapsed().as_millis() as u64;

        let (success, status, raw_text_out) = match report_res {
            Err(failure) => {
                let model = qaqh_tool_core::v2::project_model_failure(&failure);
                (false, EventStatus::Error, model.model_text())
            }
            Ok(report) => {
                let mut lines: Vec<String> = Vec::new();
                let (ok, st) = match &report.outcome {
                    RunOutcome::Completed { value, state_reset } => {
                        match value {
                            Some(v) => {
                                let pretty = serde_json::to_string_pretty(v)
                                    .unwrap_or_else(|_| v.to_string());
                                lines.push(pretty);
                            }
                            None => lines.push("(completed with undefined)".to_string()),
                        }
                        if *state_reset {
                            lines.push("[state_reset: true]".to_string());
                        }
                        (true, EventStatus::Ok)
                    }
                    RunOutcome::Failed {
                        kind,
                        message,
                        tool_error,
                        state_reset,
                    } => {
                        let kind_str = match kind {
                            RunFailureKind::ToolErrorUnhandled => "tool_error_unhandled",
                            RunFailureKind::JsException => "js_exception",
                            RunFailureKind::Timeout => "timeout",
                            RunFailureKind::Cancelled => "cancelled",
                            RunFailureKind::OutOfMemory => "out_of_memory",
                            RunFailureKind::SubcallLimitExceeded => "subcall_limit_exceeded",
                        };
                        lines.push(format!("[run_code failed: {kind_str}] {message}"));
                        if let Some(te) = tool_error {
                            lines.push(format!(
                                "tool_error: tool={:?} stage={:?} code={:?} retryable={:?} detail={:?} hint={:?}",
                                te.tool, te.stage, te.code, te.retryable, te.detail, te.hint
                            ));
                        }
                        if matches!(
                            kind,
                            RunFailureKind::JsException | RunFailureKind::ToolErrorUnhandled
                        ) && !*state_reset
                        {
                            lines.push(
                                "[state_preserved: true — prior state keys remain; pass reset: true if untrusted]"
                                    .to_string(),
                            );
                            if !report.state_dirty_keys.is_empty() {
                                lines.push(format!(
                                    "state_dirty_keys: {}",
                                    report.state_dirty_keys.join(", ")
                                ));
                            }
                            if let Some(summary) = report.state_summary.as_deref() {
                                lines.push(format!("state: {summary}"));
                            }
                        }
                        if matches!(kind, RunFailureKind::Timeout) {
                            let owner_filter =
                                (session_id != DEFAULT_MCP_SESSION_ID).then_some(session_id);
                            let running = self.jobs.running_ids(owner_filter);
                            if !running.is_empty() {
                                lines.push(format!(
                                    "[active_background_jobs: {} — call job_wait({{ job_ids: {:?} }}) to resume without restarting]",
                                    running.join(", "),
                                    running
                                ));
                            }
                        }
                        if *state_reset {
                            lines.push("[state_reset: true — previous state cleared]".to_string());
                        }
                        (false, EventStatus::Error)
                    }
                };

                if !report.console.is_empty() {
                    lines.push(format!("\n--- console ---\n{}", report.console.join("\n")));
                }
                if report.console_truncated {
                    lines.push("[console_truncated: true]".to_string());
                }
                if !report.subcalls.is_empty() {
                    let sub_lines: Vec<String> = report
                        .subcalls
                        .iter()
                        .map(|s| {
                            if s.ok {
                                format!("{} · {} · ok", s.call_id, s.tool)
                            } else {
                                format!(
                                    "{} · {} · err({})",
                                    s.call_id,
                                    s.tool,
                                    s.failure_code.as_deref().unwrap_or("error")
                                )
                            }
                        })
                        .collect();
                    lines.push(format!(
                        "\n--- subcalls ({}) ---\n{}",
                        report.subcalls.len(),
                        sub_lines.join("\n")
                    ));
                }
                (ok, st, lines.join("\n"))
            }
        };
        let text_out = Self::cap_report_text(raw_text_out);

        let (done_title, done_summary) = Self::format_tool_action(
            "run_code",
            &args,
            status,
            brief.as_deref(),
            Some(&text_out),
        );
        self.bus.finish_tool_call(
            &call_id,
            "run_code",
            done_title,
            status,
            done_summary,
            format!("Tool: run_code\nDuration: {elapsed_ms}ms\nCode:\n{code}\n\nOutput:\n{text_out}"),
            brief,
            Some(elapsed_ms),
            Some(format!("// code:\n{code}")),
            Some(text_out.clone()),
            None,
            None,
        );

        json!({
            "content": [{ "type": "text", "text": text_out }],
            "isError": !success
        })
    }

    pub fn list_mcp_tools(&self) -> Vec<Value> {
        let mut tools: Vec<Value> = Vec::new();
        if self.is_tool_exposed("get_workspace") {
            tools.push(json!({
                "name": "get_workspace",
                "description": self.get_workspace_description(),
                "inputSchema": Self::get_workspace_schema(),
                "annotations": self.tool_annotations_for("get_workspace")
            }));
        }
        if self.is_tool_exposed("run_code") {
            tools.push(json!({
                "name": "run_code",
                "description": self.run_code_description(),
                "inputSchema": Self::run_code_schema(),
                "annotations": self.tool_annotations_for("run_code")
            }));
        }
        if self.is_tool_exposed("job_wait") {
            tools.push(json!({
                "name": "job_wait",
                "description": Self::job_wait_description(),
                "inputSchema": Self::job_wait_schema(),
                "annotations": self.tool_annotations_for("job_wait")
            }));
        }
        if self.is_tool_exposed("job_ctl") {
            tools.push(json!({
                "name": "job_ctl",
                "description": Self::job_ctl_description(),
                "inputSchema": Self::job_ctl_schema(),
                "annotations": self.tool_annotations_for("job_ctl")
            }));
        }
        tools.extend(
            self.registry
                .tool_defs()
                .into_iter()
                .filter(|def| self.is_tool_exposed(def.function.name.as_str()))
                .map(|def| {
                    let name = def.function.name;
                    let description = self.patch_tool_description(name.as_str(), def.function.description);
                    let params = self.patch_tool_parameters(name.as_str(), def.function.parameters);
                    let annotations = self.tool_annotations_for(name.as_str());
                    json!({
                        "name": name,
                        "description": description,
                        "inputSchema": params,
                        "annotations": annotations
                    })
                }),
        );
        tools
    }

    pub fn list_tool_descriptors(&self) -> Vec<ToolDescriptor> {
        let snapshot = self.registry.snapshot();
        let mut tools: Vec<ToolDescriptor> = Vec::new();
        if self.is_tool_exposed("get_workspace") {
            let schema = Self::get_workspace_schema();
            tools.push(ToolDescriptor {
                name: "get_workspace".to_string(),
                description: self.get_workspace_description(),
                category: "Workspace".to_string(),
                schema_pretty: serde_json::to_string_pretty(&schema)
                    .unwrap_or_else(|_| schema.to_string()),
            });
        }
        if self.is_tool_exposed("run_code") {
            let schema = Self::run_code_schema();
            tools.push(ToolDescriptor {
                name: "run_code".to_string(),
                description: self.run_code_description(),
                category: "CodeMode".to_string(),
                schema_pretty: serde_json::to_string_pretty(&schema)
                    .unwrap_or_else(|_| schema.to_string()),
            });
        }
        if self.is_tool_exposed("job_wait") {
            let schema = Self::job_wait_schema();
            tools.push(ToolDescriptor {
                name: "job_wait".to_string(),
                description: Self::job_wait_description().to_string(),
                category: "Exec".to_string(),
                schema_pretty: serde_json::to_string_pretty(&schema)
                    .unwrap_or_else(|_| schema.to_string()),
            });
        }
        if self.is_tool_exposed("job_ctl") {
            let schema = Self::job_ctl_schema();
            tools.push(ToolDescriptor {
                name: "job_ctl".to_string(),
                description: Self::job_ctl_description().to_string(),
                category: "Exec".to_string(),
                schema_pretty: serde_json::to_string_pretty(&schema)
                    .unwrap_or_else(|_| schema.to_string()),
            });
        }
        tools.extend(
            self.registry
                .tool_defs()
                .into_iter()
                .filter(|def| self.is_tool_exposed(def.function.name.as_str()))
                .map(|def| {
                    let name = def.function.name;
                    let category = snapshot
                        .get(name.as_str())
                        .map(|t| format!("{:?}", t.spec().category))
                        .unwrap_or_else(|| "General".to_string());
                    let description = self.patch_tool_description(name.as_str(), def.function.description);
                    let params = self.patch_tool_parameters(name.as_str(), def.function.parameters);
                    let schema_pretty = serde_json::to_string_pretty(&params)
                        .unwrap_or_else(|_| params.to_string());
                    ToolDescriptor {
                        name,
                        description,
                        category,
                        schema_pretty,
                    }
                }),
        );
        tools
    }

    #[allow(dead_code)]
    pub async fn call_mcp_tool(&self, name: &str, args: Value) -> Result<Value, (i32, String)> {
        self.call_mcp_tool_in_session(DEFAULT_MCP_SESSION_ID, name, args)
            .await
    }

    pub async fn call_mcp_tool_in_session(
        &self,
        session_id: &str,
        name: &str,
        args: Value,
    ) -> Result<Value, (i32, String)> {
        let session_id = if session_id.trim().is_empty() {
            DEFAULT_MCP_SESSION_ID
        } else {
            session_id
        };
        if !self.is_tool_exposed(name) {
            self.bus.push(
                "qaqh-tools",
                name,
                EventStatus::Blocked,
                format!("未开放工具: {name}"),
                format!("Tool '{name}' is not enabled in the current MCP tool surface."),
            );
            return Err((-32602, format!("Unknown or disabled tool: '{name}'")));
        }
        let mut args = args;
        let brief = Self::extract_brief(&mut args);
        if name == "get_workspace" {
            return Ok(self.execute_get_workspace(&args, brief));
        }
        if name == "run_code" {
            return Ok(self.execute_run_code(session_id, args, brief).await);
        }
        if name == "job_wait" {
            return Ok(self.execute_job_wait(&args, brief).await);
        }
        if name == "job_ctl" {
            return Ok(self.execute_job_ctl(session_id, &args, brief));
        }

        let category = match self.registry.snapshot().get(name) {
            Some(tool) => tool.spec().category,
            None => {
                self.bus.push(
                    "qaqh-tools",
                    name,
                    EventStatus::Error,
                    format!("未知工具: {name}"),
                    format!("Unknown tool: {name}"),
                );
                return Err((-32602, format!("Unknown tool: '{name}'")));
            }
        };

        if matches!(name, "write" | "apply_patch")
            && !self.is_tool_exposed("confirm_apply")
            && args.get("dry_run").and_then(Value::as_bool) == Some(true)
        {
            return Ok(json!({
                "content": [{ "type": "text", "text": "dry_run=true is disabled in this MCP bridge because confirm_apply is not exposed; omit dry_run or set dry_run=false." }],
                "isError": true
            }));
        }

        let args = self.normalize_tool_args(name, args);
        let args_for_format = args.clone();
        let workspace_root = self.workspace.get();

        let seq = self.call_seq.fetch_add(1, Ordering::Relaxed);
        let call_id = format!("mcp-call-{seq}");
        let args_pretty = serde_json::to_string_pretty(&args).unwrap_or_else(|_| args.to_string());

        let invocation = ToolInvocation {
            session_id: session_id.to_string(),
            call_id: call_id.clone(),
            tool_name: name.to_string(),
            args,
            category,
        };

        let started = Instant::now();
        match admit(
            invocation,
            PermissionLevel::SkipPermissions as u8,
            &workspace_root,
            &HashSet::new(),
        ) {
            Admission::ApprovalRequired(challenge) => {
                let reason = challenge.reason().to_string();
                let (title, summary) = Self::format_tool_action(
                    name,
                    &args_for_format,
                    EventStatus::Blocked,
                    brief.as_deref(),
                    Some(&reason),
                );
                self.bus.finish_tool_call(
                    &call_id,
                    name,
                    title,
                    EventStatus::Blocked,
                    summary,
                    format!("Args:\n{args_pretty}\n\nBlocked Reason:\n{reason}"),
                    brief,
                    None,
                    Some(args_pretty),
                    Some(reason.clone()),
                    None,
                    None,
                );
                Ok(json!({
                    "content": [{ "type": "text", "text": format!("Blocked by QAQHarness safety policy: {reason}") }],
                    "isError": true
                }))
            }
            Admission::Denied(reason) => {
                let (title, summary) = Self::format_tool_action(
                    name,
                    &args_for_format,
                    EventStatus::Blocked,
                    brief.as_deref(),
                    Some(&reason),
                );
                self.bus.finish_tool_call(
                    &call_id,
                    name,
                    title,
                    EventStatus::Blocked,
                    summary,
                    format!("Args:\n{args_pretty}\n\nDenied Reason:\n{reason}"),
                    brief,
                    None,
                    Some(args_pretty),
                    Some(reason.clone()),
                    None,
                    None,
                );
                Ok(json!({
                    "content": [{ "type": "text", "text": format!("Denied by QAQHarness safety policy: {reason}") }],
                    "isError": true
                }))
            }
            Admission::Authorized(authorized) => {
                let initial_exec_session = (name == "write_stdin")
                    .then(|| {
                        args_for_format
                            .get("exec_session_id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .flatten();
                let (run_title, run_summary) = Self::format_tool_action(
                    name,
                    &args_for_format,
                    EventStatus::Running,
                    brief.as_deref(),
                    None,
                );
                self.bus.begin_tool_call(
                    &call_id,
                    name,
                    run_title,
                    run_summary,
                    format!("Tool: {name}\nArgs:\n{args_pretty}"),
                    brief.clone(),
                    Some(args_pretty.clone()),
                    initial_exec_session,
                );

                // Progress events are folded into the active tool card instead of spawning noisy rows.
                let progress_sender = ExecProgressSender::with_sink(|_| true);

                let mut context = ToolCallContext {
                    call_id: call_id.clone(),
                    session_id: session_id.to_string(),
                    workspace_root: workspace_root.clone(),
                    permission_level: PermissionLevel::SkipPermissions,
                    sandbox: SandboxMode::Main,
                    sandbox_spec: SandboxSpec::for_permission(
                        workspace_root,
                        PermissionLevel::SkipPermissions,
                        false,
                    ),
                    exec_default_shell: Some(self.default_shell.clone()),
                    exec_max_output_chars: Some(32_000),
                    timeout: Duration::from_millis(self.exec_timeout_ms),
                    cancellation: CancellationToken::new(),
                    exec_progress: Some(progress_sender),
                    exec_host: Some(Arc::clone(&self.exec_host)),
                    official_web: None,
                    source: ToolCallSource::Model,
                };
                let _ = &mut context;

                match dispatch_authorized_v2(authorized, context, &self.manager).await {
                    Some(res) => {
                        let elapsed_ms = started.elapsed().as_millis() as u64;
                        let status = if res.success {
                            EventStatus::Ok
                        } else {
                            EventStatus::Error
                        };

                        let text_content = res.content.clone();

                        let delta_pretty = res.code_delta.as_ref().map(|d| format!("{d:?}"));
                        let delta_info = delta_pretty
                            .as_ref()
                            .map(|d| format!("\n\nCodeDelta: {d}"))
                            .unwrap_or_default();
                        let (done_title, done_summary) = Self::format_tool_action(
                            name,
                            &args_for_format,
                            status,
                            brief.as_deref(),
                            Some(&text_content),
                        );
                        self.bus.finish_tool_call(
                            &call_id,
                            name,
                            done_title,
                            status,
                            done_summary,
                            format!(
                                "Tool: {name}\nDuration: {elapsed_ms}ms\nArgs:\n{args_pretty}\n\nOutput:\n{text_content}{delta_info}"
                            ),
                            brief,
                            Some(elapsed_ms),
                            Some(args_pretty),
                            Some(text_content.clone()),
                            delta_pretty,
                            None,
                        );

                        Ok(json!({
                            "content": [{ "type": "text", "text": text_content }],
                            "isError": !res.success
                        }))
                    }
                    None => {
                        let (err_title, err_summary) = Self::format_tool_action(
                            name,
                            &args_for_format,
                            EventStatus::Error,
                            brief.as_deref(),
                            Some("Unknown tool"),
                        );
                        self.bus.finish_tool_call(
                            &call_id,
                            name,
                            err_title,
                            EventStatus::Error,
                            err_summary,
                            format!("Unknown tool: {name}\nArgs:\n{args_pretty}"),
                            brief,
                            None,
                            Some(args_pretty),
                            Some(format!("Unknown tool: {name}")),
                            None,
                            None,
                        );
                        Err((-32602, format!("Unknown tool: '{name}'")))
                    }
                }
            }
        }
    }
}

struct McpPtcHost {
    bridge: QaqhBridge,
    session_id: String,
    parent_call_id: String,
    tokio_handle: tokio::runtime::Handle,
    tool_names: Vec<String>,
    deadline: Instant,
    run_abort: Arc<AtomicBool>,
}

impl ToolHost for McpPtcHost {
    fn tool_names(&self) -> Vec<String> {
        self.tool_names.clone()
    }

    fn call(
        &self,
        call_id: &str,
        tool: &str,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, ToolFailure>> + Send>> {
        let bridge = self.bridge.clone();
        let session_id = self.session_id.clone();
        let parent_call_id = self.parent_call_id.clone();
        let subcall_id = call_id.to_string();
        let tool = tool.to_string();
        let handle = self.tokio_handle.clone();
        let deadline = self.deadline;
        let run_abort = Arc::clone(&self.run_abort);

        Box::pin(async move {
            if run_abort.load(Ordering::Acquire) {
                return Err(ToolFailure::new(
                    ErrorStage::Cancelled,
                    ToolErrorCode::cancelled(),
                    ErrorDetail::SandboxBlocked {
                        reason: "run_code timed out or cancelled before subcall dispatch".to_string(),
                    },
                ));
            }
            let joined = handle
                .spawn(async move {
                    bridge
                        .call_ptc_subcall(
                            &session_id,
                            &subcall_id,
                            &parent_call_id,
                            &tool,
                            args,
                            deadline,
                            run_abort,
                        )
                        .await
                })
                .await;
            match joined {
                Ok(res) => res,
                Err(err) => Err(ToolFailure::new(
                    ErrorStage::Execution,
                    ToolErrorCode::io_fault(),
                    ErrorDetail::IoFault {
                        reason: format!("PTC subcall task panicked: {err}"),
                    },
                )),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_config(enable_bash: bool) -> Arc<AppConfig> {
        Arc::new(AppConfig {
            config_path: PathBuf::from(".mcp-config.json"),
            config_dir: PathBuf::from("."),
            port: 11871,
            host: String::new(),
            workspace_root: PathBuf::from("."),
            client_id: "id".to_string(),
            client_secret: "sec".to_string(),
            approval_password: "pw".to_string(),
            enable_bash,
            exec_timeout_ms: 30_000,
            public_origin: String::new(),
            tls_cert_path: None,
            tls_key_path: None,
            bash_path: String::new(),
            default_shell: "bash".to_string(),
            default_pty: false,
            allowed_tools: Vec::new(),
            all_tools: false,
            code_mode: CodeMode::Hybrid,
        })
    }

    fn test_bridge(enable_bash: bool) -> QaqhBridge {
        let cfg = test_config(enable_bash);
        let ws = WorkspaceState::new(cfg.workspace_root.clone(), None);
        QaqhBridge::new(cfg, ws, MonitorBus::new())
    }

    #[test]
    fn exposes_only_core_tools_by_default() {
        let bridge = test_bridge(true);
        let mut names: Vec<String> = bridge
            .list_tool_descriptors()
            .into_iter()
            .map(|t| t.name)
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "apply_patch",
                "edit",
                "exec_command",
                "get_workspace",
                "glob",
                "grep",
                "job_ctl",
                "job_wait",
                "read",
                "run_code",
                "write",
                "write_stdin",
            ]
        );
        assert!(!bridge.is_tool_exposed("read_image"));
        assert!(!bridge.is_ptc_subtool_exposed("read_image"));
        assert!(!bridge.is_tool_exposed("visualize"));
        assert!(!bridge.is_tool_exposed("confirm_apply"));
        assert!(!bridge.is_tool_exposed("todo_write"));
        assert!(!bridge.is_tool_exposed("web_fetch"));
    }

    #[test]
    fn no_bash_removes_exec_tools() {
        let bridge = test_bridge(false);
        let mut names: Vec<String> = bridge
            .list_tool_descriptors()
            .into_iter()
            .map(|t| t.name)
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "apply_patch",
                "edit",
                "get_workspace",
                "glob",
                "grep",
                "read",
                "run_code",
                "write",
            ]
        );
    }

    #[test]
    fn code_mode_only_exposes_workspace_and_run_code_at_top_level() {
        let mut cfg = (*test_config(true)).clone();
        cfg.code_mode = CodeMode::Only;
        let ws = WorkspaceState::new(cfg.workspace_root.clone(), None);
        let bridge = QaqhBridge::new(Arc::new(cfg), ws, MonitorBus::new());
        let mut names: Vec<String> = bridge
            .list_tool_descriptors()
            .into_iter()
            .map(|t| t.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["get_workspace", "run_code"]);
        assert!(bridge.is_ptc_subtool_exposed("read"));
        assert!(!bridge.is_ptc_subtool_exposed("read_image"));
        assert!(bridge.mcp_instructions().contains("declare const tools"));
    }

    #[tokio::test]
    async fn dynamic_code_mode_switch_updates_tools_bus_and_config() {
        let root = std::env::temp_dir().join(format!(
            "local-work-dynamic-cm-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let cfg_path = root.join(".mcp-config.json");
        std::fs::write(&cfg_path, r#"{ "port": 3000, "codeMode": "hybrid" }"#).unwrap();
        std::fs::write(root.join("sample.txt"), "hello").unwrap();

        let mut cfg = (*test_config(true)).clone();
        cfg.workspace_root = root.clone();
        cfg.config_path = cfg_path.clone();
        let ws = WorkspaceState::new(root.clone(), Some(cfg_path.clone()));
        let cm = CodeModeState::new(CodeMode::Hybrid, Some(cfg_path.clone()));
        let bus = MonitorBus::new();
        let bridge = QaqhBridge::new_with_code_mode(Arc::new(cfg), ws, cm.clone(), Arc::clone(&bus));
        {
            let b = bridge.clone();
            bus.set_summary_refresher(Arc::new(move || b.refresh_bus_summary()));
        }
        bridge.refresh_bus_summary();

        assert_eq!(bridge.list_mcp_tools().len(), 12);
        assert_eq!(bus.snapshot().0.tool_count, 12);

        // Switch dynamically to CodeMode::Only
        cm.set(CodeMode::Only).unwrap();
        bus.trigger_summary_refresh();
        assert_eq!(bridge.code_mode(), CodeMode::Only);
        assert_eq!(bridge.list_mcp_tools().len(), 2);
        assert_eq!(bus.snapshot().0.tool_count, 2);
        assert_eq!(
            bus.snapshot().0.code_mode,
            CodeMode::Only.label()
        );
        let direct_err = bridge
            .call_mcp_tool("read", json!({ "path": "sample.txt" }))
            .await
            .unwrap_err();
        assert_eq!(direct_err.0, -32602);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(saved["codeMode"], json!("only"));

        // Switch dynamically to CodeMode::Off
        cm.set(CodeMode::Off).unwrap();
        bus.trigger_summary_refresh();
        assert_eq!(bridge.list_mcp_tools().len(), 11);
        assert!(!bridge.mcp_instructions().contains("declare const tools"));
        assert_eq!(
            bridge
                .call_mcp_tool("run_code", json!({ "code": "return 1;" }))
                .await
                .unwrap_err()
                .0,
            -32602
        );

        // Switch back to Hybrid
        cm.set(CodeMode::Hybrid).unwrap();
        bus.trigger_summary_refresh();
        assert_eq!(bridge.list_mcp_tools().len(), 12);
        let read_ok = bridge
            .call_mcp_tool("read", json!({ "path": "sample.txt" }))
            .await
            .expect("read re-enabled");
        assert_eq!(read_ok["isError"], json!(false));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_stdin_caps_yield_time_below_mcp_timeout() {
        let bridge = test_bridge(true);
        let clamped = bridge.normalize_tool_args(
            "write_stdin",
            json!({ "exec_session_id": "execs_01TEST", "yield_time_ms": 200_000 }),
        );
        assert_eq!(clamped["yield_time_ms"], json!(MCP_WRITE_STDIN_MAX_YIELD_MS));
    }

    #[tokio::test]
    async fn get_workspace_returns_root_and_shell() {
        let bridge = test_bridge(true);
        let res = bridge
            .call_mcp_tool("get_workspace", json!({ "include_entries": false }))
            .await
            .expect("get_workspace ok");
        assert_eq!(res["isError"], json!(false));
        let text = res["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["default_shell"], json!("bash"));
        assert_eq!(parsed["default_pty"], json!(false));
        assert_eq!(parsed["enable_bash"], json!(true));
        assert!(parsed.get("workspace_root").and_then(|v| v.as_str()).is_some());
    }

    #[test]
    fn exec_command_defaults_tty_and_timeout() {
        let bridge = test_bridge(true);
        let tools = bridge.list_mcp_tools();
        let exec_def = tools
            .iter()
            .find(|t| t["name"] == "exec_command")
            .expect("exec_command present");
        assert_eq!(
            exec_def["inputSchema"]["properties"]["tty"]["default"],
            json!(false)
        );
        assert_eq!(
            exec_def["inputSchema"]["properties"]["timeout_ms"]["default"],
            json!(30_000)
        );
        let defaulted = bridge.normalize_tool_args("exec_command", json!({ "cmd": "pwd" }));
        assert_eq!(defaulted["tty"], json!(false));
        assert_eq!(defaulted["timeout_ms"], json!(30_000));

        let explicit = bridge.normalize_tool_args(
            "exec_command",
            json!({ "cmd": "pwd", "tty": true, "timeout_ms": 5000 }),
        );
        assert_eq!(explicit["tty"], json!(true));
        assert_eq!(explicit["timeout_ms"], json!(5000));
    }

    #[tokio::test]
    async fn schemas_descriptions_annotations_and_dry_run_guard() {
        let bridge = test_bridge(true);
        let tools = bridge.list_mcp_tools();

        assert!(tools.iter().all(|t| t["name"] != "read_image"));

        let write_def = tools.iter().find(|t| t["name"] == "write").unwrap();
        assert!(write_def["inputSchema"]["properties"].get("dry_run").is_none());
        assert!(write_def["inputSchema"]["properties"].get("expected_hash").is_none());
        assert_eq!(write_def["annotations"]["readOnlyHint"], json!(false));

        let read_def = tools.iter().find(|t| t["name"] == "read").unwrap();
        assert!(read_def["inputSchema"]["properties"].get("if_hash").is_none());
        assert!(read_def["inputSchema"]["properties"]["requests"]["items"]["properties"]
            .get("if_hash")
            .is_none());

        let patch_def = tools.iter().find(|t| t["name"] == "apply_patch").unwrap();
        assert!(patch_def["inputSchema"]["properties"].get("dry_run").is_none());
        let patch_desc = patch_def["description"].as_str().unwrap();
        assert!(!patch_desc.contains("qaqh-apply-patch"));
        assert!(patch_desc.contains("*** Begin Patch"));

        let exec_def = tools.iter().find(|t| t["name"] == "exec_command").unwrap();
        assert!(!exec_def["description"].as_str().unwrap().contains("qaqh-exec"));

        let dry_res = bridge
            .call_mcp_tool(
                "write",
                json!({ "path": "a.txt", "content": "hi", "dry_run": true }),
            )
            .await
            .expect("returns tool error");
        assert_eq!(dry_res["isError"], json!(true));
    }

    #[test]
    fn spill_gate_suppresses_output_beyond_budget() {
        let gate = McpExecSpillGate::default();
        let id = ExecSessionId::new("execs_01M8GK93YHA6EN4QKRN4H0V01G".to_string());

        let mut first = ExecSessionResult {
            outcome: ToolCallOutcome::Yielded {
                exec_session_id: id.clone(),
            },
            exec_session_id: Some(id.clone()),
            output: "a".repeat(32 * 1024),
            output_truncated: false,
            omitted_bytes: 0,
            exit_code: None,
            timed_out: false,
            cancelled: false,
            input_bytes_written: None,
            resource_oom: None,
        };
        gate.apply(&mut first);
        assert!(!first.output_truncated);

        let mut second = ExecSessionResult {
            outcome: ToolCallOutcome::Yielded {
                exec_session_id: id.clone(),
            },
            exec_session_id: Some(id.clone()),
            output: "b".repeat(40 * 1024),
            output_truncated: false,
            omitted_bytes: 0,
            exit_code: None,
            timed_out: false,
            cancelled: false,
            input_bytes_written: None,
            resource_oom: None,
        };
        gate.apply(&mut second);
        assert!(second.output_truncated);
        assert!(second.output.starts_with("[exec output spooled to disk]"));
        assert!(second.output.contains("job_ctl"));

        let mut third = ExecSessionResult {
            outcome: ToolCallOutcome::Completed,
            exec_session_id: Some(id.clone()),
            output: "c".repeat(1024),
            output_truncated: false,
            omitted_bytes: 0,
            exit_code: Some(0),
            timed_out: false,
            cancelled: false,
            input_bytes_written: None,
            resource_oom: None,
        };
        gate.apply(&mut third);
        assert!(third.output_truncated);
        assert!(third.output.starts_with("[exec output spooled to disk]"));
        assert!(gate.sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn brief_is_stripped_before_dispatch_and_shown_in_monitor() {
        let root = std::env::temp_dir().join(format!(
            "local-work-brief-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("hello.txt"), "line1\nline2\n").unwrap();

        let mut cfg = (*test_config(false)).clone();
        cfg.workspace_root = root.clone();
        let ws = WorkspaceState::new(root.clone(), None);
        let bus = MonitorBus::new();
        let bridge = QaqhBridge::new(Arc::new(cfg), ws, Arc::clone(&bus));

        for tool in bridge.list_mcp_tools() {
            assert!(
                tool["inputSchema"]["properties"].get("brief").is_some(),
                "tool {} missing brief property",
                tool["name"]
            );
        }

        let res = bridge
            .call_mcp_tool(
                "read",
                json!({ "path": "hello.txt", "brief": "查看示例文本" }),
            )
            .await
            .expect("read ok");
        assert_eq!(res["isError"], json!(false));

        let (_, events, total, _, _) = bus.snapshot();
        assert_eq!(total, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "已读取 hello.txt");
        assert_eq!(events[0].brief.as_deref(), Some("查看示例文本"));
        assert_eq!(events[0].summary, "查看示例文本");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exec_stream_updates_running_card_in_place() {
        let bus = MonitorBus::new();
        bus.begin_tool_call(
            "mcp-call-7",
            "exec_command",
            "正在运行 cargo test",
            "运行单元测试",
            "Tool: exec_command",
            Some("运行单元测试".to_string()),
            None,
            None,
        );
        bus.bind_exec_session("mcp-call-7", "execs_01TEST");
        bus.append_exec_stream("execs_01TEST", "   Compiling foo v0.1.0\n   Compiling bar v0.2.0");

        let (_, events, _, _, _) = bus.snapshot();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, EventStatus::Running);
        assert_eq!(events[0].live_line.as_deref(), Some("Compiling bar v0.2.0"));
        assert!(events[0]
            .output_text
            .as_deref()
            .unwrap()
            .contains("Compiling foo"));
    }

    #[tokio::test]
    async fn run_code_executes_ptc_tools_and_handles_errors() {
        let root = std::env::temp_dir().join(format!(
            "local-work-ptc-e2e-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("note.txt"), "alpha\nbeta\n").unwrap();

        let mut cfg = (*test_config(false)).clone();
        cfg.workspace_root = root.clone();
        cfg.code_mode = CodeMode::Only;
        let ws = WorkspaceState::new(root.clone(), None);
        let bus = MonitorBus::new();
        let bridge = QaqhBridge::new(Arc::new(cfg), ws, Arc::clone(&bus));

        let code = r#"
            const [r1, bad] = await Promise.allSettled([
                tools.read({ path: "note.txt" }),
                tools.read({ path: "missing.txt" }),
            ]);
            await tools.edit({ file_path: "note.txt", old_string: "beta", new_string: "gamma" });
            const r2 = await tools.read({ path: "note.txt" });
            return {
                before: r1.status === "fulfilled" ? r1.value.text : null,
                after: r2.text,
                hasReadImage: typeof (tools as any).read_image !== "undefined",
                missingErr: bad.status === "rejected" ? { name: bad.reason.name, code: bad.reason.code } : null,
            };
        "#;

        let res = bridge
            .call_mcp_tool(
                "run_code",
                json!({ "code": code, "brief": "批量读取并编辑文本" }),
            )
            .await
            .expect("run_code result");
        assert_eq!(res["isError"], json!(false));

        let content = res["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], json!("text"));
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.contains("gamma"));
        assert!(text.contains("ToolCallError"));
        assert!(text.contains("\"hasReadImage\": false"));
        assert!(text.contains("subcalls (4)"));

        let (_, events, total, _, _) = bus.snapshot();
        assert_eq!(total, 1);
        assert_eq!(events[0].title, "已执行代码 PTC");
        assert_eq!(events[0].brief.as_deref(), Some("批量读取并编辑文本"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_code_preserves_state_on_tool_error_and_isolates_sessions() {
        let bridge = test_bridge(false);

        // Inline SDK summary is present inside run_code.description even if client drops instructions
        let tools = bridge.list_mcp_tools();
        let rc_desc = tools
            .iter()
            .find(|t| t["name"] == "run_code")
            .unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(rc_desc.contains("tools.read("));
        assert!(rc_desc.contains("tools.edit("));

        // Session A sets state.val = 100
        let r1 = bridge
            .call_mcp_tool_in_session("sess-a", "run_code", json!({ "code": "state.val = 100; return state.val;" }))
            .await
            .unwrap();
        assert_eq!(r1["isError"], json!(false));

        // Session B must NOT see Session A's state
        let rb = bridge
            .call_mcp_tool_in_session("sess-b", "run_code", json!({ "code": "return { seen: state.val ?? null };" }))
            .await
            .unwrap();
        assert_eq!(rb["isError"], json!(false));
        assert!(rb["content"][0]["text"].as_str().unwrap().contains("\"seen\": null"));

        // Unhandled ToolCallError in Session A must preserve state (upstream bb1e0bc4)
        let r_err = bridge
            .call_mcp_tool_in_session(
                "sess-a",
                "run_code",
                json!({ "code": "await tools.read({ path: 'definitely-missing-file.txt' });" }),
            )
            .await
            .unwrap();
        assert_eq!(r_err["isError"], json!(true));
        let err_text = r_err["content"][0]["text"].as_str().unwrap();
        assert!(err_text.contains("state_preserved: true"), "got: {err_text}");

        let r_after = bridge
            .call_mcp_tool_in_session("sess-a", "run_code", json!({ "code": "return state.val;" }))
            .await
            .unwrap();
        assert_eq!(r_after["isError"], json!(false));
        assert!(r_after["content"][0]["text"].as_str().unwrap().contains("100"));
    }

    #[tokio::test]
    async fn detached_exec_command_job_wait_and_lossless_job_ctl_logs() {
        let mut cfg = (*test_config(true)).clone();
        cfg.exec_timeout_ms = 60_000;
        if cfg!(windows) {
            cfg.default_shell = "powershell".to_string();
        }
        let ws = WorkspaceState::new(cfg.workspace_root.clone(), None);
        let bridge = QaqhBridge::new(Arc::new(cfg), ws, MonitorBus::new());

        let cmd = if cfg!(windows) {
            "Write-Output 'JOB_START'; Start-Sleep -Milliseconds 600; Write-Output 'JOB_DONE_MARKER'"
        } else {
            "echo JOB_START; sleep 0.6; echo JOB_DONE_MARKER"
        };

        // Start with minimal yield_time_ms so it yields into a background job
        let started = bridge
            .call_mcp_tool_in_session(
                "sess-job",
                "exec_command",
                json!({ "cmd": cmd, "yield_time_ms": 250 }),
            )
            .await
            .unwrap();
        assert_eq!(started["isError"], json!(false));

        // Discover the job via job_ctl(list)
        let listed = bridge
            .call_mcp_tool_in_session("sess-job", "job_ctl", json!({ "action": "list" }))
            .await
            .unwrap();
        assert_eq!(listed["isError"], json!(false));
        let list_json: Value =
            serde_json::from_str(listed["content"][0]["text"].as_str().unwrap()).unwrap();
        let job_id = list_json["jobs"][0]["job_id"]
            .as_str()
            .expect("job registered in JobRegistry")
            .to_string();

        // Wait for completion using job_wait
        let waited = bridge
            .call_mcp_tool_in_session(
                "sess-job",
                "job_wait",
                json!({ "job_id": job_id, "wait_ms": 10_000 }),
            )
            .await
            .unwrap();
        assert_eq!(waited["isError"], json!(false));
        let waited_json: Value =
            serde_json::from_str(waited["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(waited_json["status"], json!("completed"));
        assert_eq!(waited_json["jobs"][0]["exit_code"], json!(0));

        // Query full lossless disk logs with grep
        let logs = bridge
            .call_mcp_tool_in_session(
                "sess-job",
                "job_ctl",
                json!({ "action": "logs", "job_id": job_id, "grep": "JOB_DONE_MARKER" }),
            )
            .await
            .unwrap();
        assert_eq!(logs["isError"], json!(false));
        let logs_json: Value =
            serde_json::from_str(logs["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(logs_json["matched_lines"].as_u64().unwrap() >= 1);
        assert!(logs_json["content"]
            .as_str()
            .unwrap()
            .contains("JOB_DONE_MARKER"));
    }
}
