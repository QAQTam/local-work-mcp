use qaqh_protocol::{ExecOutputSource, ExecSessionState};
use qaqh_tool_core::permission::PermissionLevel;
use qaqh_tool_core::tool_api::{
    CancellationToken, ExecCommandRequest, ExecCommandResult, ExecSessionHost, ResourceOomFact,
    SandboxMode, SandboxSpec, ToolCallContext, ToolCallSource, ToolError, ToolErrorKind,
    WriteStdinRequest,
};
use qaqh_tool_core::v2::NativeToolRegistry;
use qaqh_tool_core::{ExecProgressSender, ExecSessionId};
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
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::events::{EventStatus, MonitorBus};

const FILTERED_META_TOOLS: &[&str] = &["ask", "tool_search", "tool_call", "search"];

struct BusExecPublisher {
    bus: Arc<MonitorBus>,
}

impl std::fmt::Debug for BusExecPublisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BusExecPublisher").finish()
    }
}

impl ExecSessionPublisher for BusExecPublisher {
    fn upsert(&self, view: ExecSessionView) {
        self.bus.push(
            "exec_session",
            format!("PTY/进程 {}", view.id),
            EventStatus::Running,
            view.command.clone(),
            format!("exec_session_id: {}\ncommand: {}", view.id, view.command),
        );
    }

    fn output(
        &self,
        exec_session_id: &ExecSessionId,
        _start_offset: u64,
        _end_offset: u64,
        source: ExecOutputSource,
        text: String,
        _watermark: &ExecOutputWatermark,
        _stream_dropped_bytes: u64,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let preview: String = trimmed.chars().take(120).collect();
        self.bus.push(
            "exec_stream",
            format!("{} ({:?})", exec_session_id.as_str(), source),
            EventStatus::Info,
            preview,
            trimmed.to_string(),
        );
    }

    fn finish(&self, view: ExecSessionView, transcript: String, truncated: bool) {
        let status = match view.state {
            ExecSessionState::Exited { exit_code: 0 } => EventStatus::Ok,
            _ => EventStatus::Error,
        };
        let summary = format!(
            "state={:?}, truncated={truncated}, cmd={}",
            view.state, view.command
        );
        self.bus.push(
            "exec_session",
            format!("进程结束 {}", view.id),
            status,
            summary,
            transcript,
        );
    }
}

#[derive(Debug)]
struct ManagerExecHost {
    manager: Arc<ExecSessionManager>,
    publisher: Arc<dyn ExecSessionPublisher>,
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
        self.manager
            .start(
                ExecSessionStart {
                    owner_session_id: context.session_id.clone(),
                    origin_turn_id: "GEMINI-MCP".into(),
                    origin_call_id: context.call_id.clone(),
                    command: request.command,
                    cwd: request.cwd,
                    argv: request.argv,
                    env: request.env,
                    tty: request.tty,
                    timeout_ms: request.timeout_ms,
                    yield_time_ms: request.yield_time_ms,
                    max_output_bytes: request.max_output_chars as usize * 4,
                    cancellation: Arc::new(AtomicBool::new(false)),
                    sandbox_spec: request.sandbox_spec,
                },
                Arc::clone(&self.publisher),
            )
            .map(Self::to_core_result)
            .map_err(|error| ToolError::new(ToolErrorKind::Execution, error.message))
    }

    fn write_stdin(
        &self,
        context: &ToolCallContext,
        request: WriteStdinRequest,
    ) -> Result<ExecCommandResult, ToolError> {
        self.manager
            .poll(ExecSessionPoll {
                exec_session_id: request.exec_session_id,
                owner_session_id: context.session_id.clone(),
                chars: request.chars,
                yield_time_ms: request.yield_time_ms,
                max_output_bytes: request.max_output_chars as usize * 4,
                cancellation: Arc::new(AtomicBool::new(false)),
            })
            .map(Self::to_core_result)
            .map_err(|error| ToolError::new(ToolErrorKind::Execution, error.message))
    }
}

#[derive(Clone)]
pub struct QaqhBridge {
    manager: Arc<Mutex<ToolManager>>,
    registry: NativeToolRegistry,
    exec_host: Arc<dyn ExecSessionHost>,
    workspace_root: PathBuf,
    bus: Arc<MonitorBus>,
    call_seq: Arc<AtomicU64>,
}

impl QaqhBridge {
    pub fn new(workspace_root: PathBuf, bus: Arc<MonitorBus>) -> Self {
        let todo_host = Arc::new(MemoryTodoHost::default());
        let surface = build_session_tool_surface(todo_host, Vec::new());
        let exec_manager = Arc::new(ExecSessionManager::new());
        let publisher: Arc<dyn ExecSessionPublisher> = Arc::new(BusExecPublisher {
            bus: Arc::clone(&bus),
        });
        let exec_host: Arc<dyn ExecSessionHost> = Arc::new(ManagerExecHost {
            manager: exec_manager,
            publisher,
        });
        Self {
            manager: surface.manager,
            registry: surface.registry,
            exec_host,
            workspace_root,
            bus,
            call_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn list_mcp_tools(&self) -> Vec<Value> {
        self.registry
            .tool_defs()
            .into_iter()
            .filter(|def| !FILTERED_META_TOOLS.contains(&def.function.name.as_str()))
            .map(|def| {
                json!({
                    "name": def.function.name,
                    "description": def.function.description,
                    "inputSchema": def.function.parameters
                })
            })
            .collect()
    }

    pub async fn call_mcp_tool(&self, name: &str, args: Value) -> Value {
        if FILTERED_META_TOOLS.contains(&name) {
            return json!({
                "content": [{ "type": "text", "text": format!("Tool '{name}' is disabled in remote MCP bridge.") }],
                "isError": true
            });
        }

        let seq = self.call_seq.fetch_add(1, Ordering::Relaxed);
        let call_id = format!("mcp-call-{seq}");
        let args_pretty = serde_json::to_string_pretty(&args).unwrap_or_else(|_| args.to_string());
        let args_summary: String = args.to_string().chars().take(100).collect();

        let category = self
            .registry
            .snapshot()
            .get(name)
            .map(|t| t.spec().category)
            .unwrap_or(ToolCategory::Write);

        let invocation = ToolInvocation {
            session_id: "gemini-mcp-session".to_string(),
            call_id: call_id.clone(),
            tool_name: name.to_string(),
            args,
            category,
        };

        let started = Instant::now();
        match admit(
            invocation,
            PermissionLevel::SkipPermissions as u8,
            &self.workspace_root,
            &HashSet::new(),
        ) {
            Admission::ApprovalRequired(challenge) => {
                let reason = challenge.reason().to_string();
                self.bus.push(
                    "qaqh-tools",
                    name,
                    EventStatus::Blocked,
                    format!("审批拦截: {reason}"),
                    format!("Args:\n{args_pretty}\n\nBlocked Reason:\n{reason}"),
                );
                json!({
                    "content": [{ "type": "text", "text": format!("Blocked by QAQHarness safety policy: {reason}") }],
                    "isError": true
                })
            }
            Admission::Denied(reason) => {
                self.bus.push(
                    "qaqh-tools",
                    name,
                    EventStatus::Blocked,
                    format!("策略拒绝: {reason}"),
                    format!("Args:\n{args_pretty}\n\nDenied Reason:\n{reason}"),
                );
                json!({
                    "content": [{ "type": "text", "text": format!("Denied by QAQHarness safety policy: {reason}") }],
                    "isError": true
                })
            }
            Admission::Authorized(authorized) => {
                let bus_for_progress = Arc::clone(&self.bus);
                let tool_name_for_progress = name.to_string();
                let progress_sender = ExecProgressSender::with_sink(move |ev| {
                    let line = format!("{:?}", ev);
                    let preview: String = line.chars().take(100).collect();
                    bus_for_progress.push(
                        "progress",
                        &tool_name_for_progress,
                        EventStatus::Running,
                        preview,
                        line,
                    );
                    true
                });

                let mut context = ToolCallContext {
                    call_id,
                    session_id: "gemini-mcp-session".to_string(),
                    workspace_root: self.workspace_root.clone(),
                    permission_level: PermissionLevel::SkipPermissions,
                    sandbox: SandboxMode::Main,
                    sandbox_spec: SandboxSpec::for_permission(
                        self.workspace_root.clone(),
                        PermissionLevel::SkipPermissions,
                        false,
                    ),
                    exec_default_shell: None,
                    exec_max_output_chars: Some(32_000),
                    timeout: Duration::ZERO,
                    cancellation: CancellationToken::new(),
                    exec_progress: Some(progress_sender),
                    exec_host: Some(Arc::clone(&self.exec_host)),
                    official_web: None,
                    source: ToolCallSource::Model,
                };
                let _ = &mut context;

                match dispatch_authorized_v2(authorized, context, &self.manager).await {
                    Some(res) => {
                        let elapsed_ms = started.elapsed().as_millis();
                        let status = if res.success {
                            EventStatus::Ok
                        } else {
                            EventStatus::Error
                        };
                        let out_preview: String = res.content.chars().take(120).collect();
                        let delta_info = res
                            .code_delta
                            .as_ref()
                            .map(|d| format!("\n\nCodeDelta: {:?}", d))
                            .unwrap_or_default();
                        self.bus.push(
                            "qaqh-tools",
                            format!("{name} ({elapsed_ms}ms)"),
                            status,
                            format!("{args_summary} -> {out_preview}"),
                            format!(
                                "Tool: {name}\nDuration: {elapsed_ms}ms\nArgs:\n{args_pretty}\n\nOutput:\n{}{delta_info}",
                                res.content
                            ),
                        );

                        json!({
                            "content": [{ "type": "text", "text": res.content }],
                            "isError": !res.success
                        })
                    }
                    None => {
                        self.bus.push(
                            "qaqh-tools",
                            name,
                            EventStatus::Error,
                            format!("未知工具: {name}"),
                            format!("Unknown tool: {name}\nArgs:\n{args_pretty}"),
                        );
                        json!({
                            "content": [{ "type": "text", "text": format!("Unknown tool: {name}") }],
                            "isError": true
                        })
                    }
                }
            }
        }
    }
}
