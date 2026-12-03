use std::sync::{Arc, Mutex};

use qaqh_tool_core::v2::{project_model_failure, ErrorDetail, ErrorStage, ToolFailure};
use rquickjs::{Ctx, Function, Object, Value};
use serde_json::{json, Value as Json};

pub const TOOL_CALL_ERROR_NAME: &str = "ToolCallError";
const MAKE_TOOL_CALL_ERROR_FN: &str = "__qaq_make_tool_error__";

pub fn install_tool_call_error_class<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    ctx.eval::<(), _>(
        r#"
        if (typeof globalThis.ToolCallError !== "function") {
            globalThis.ToolCallError = class ToolCallError extends Error {
                constructor(props) {
                    super(props && typeof props.message === "string" ? props.message : "ToolCallError");
                    this.name = "ToolCallError";
                    if (props && typeof props === "object") {
                        Object.assign(this, props);
                    }
                }
            };
        }
        if (typeof globalThis.__qaq_make_tool_error__ !== "function") {
            Object.defineProperty(globalThis, "__qaq_make_tool_error__", {
                value: (props) => new globalThis.ToolCallError(props),
                writable: false,
                enumerable: false,
                configurable: false
            });
        }
        "#,
    )
}

fn detail_to_json(detail: &ErrorDetail) -> Json {
    use ErrorDetail::*;
    match detail {
        FieldViolation { field, reason } => json!({
            "kind": "field_violation", "field": field, "reason": reason,
        }),
        TextMismatch { path, reason } => json!({
            "kind": "text_mismatch", "path": path, "reason": reason,
        }),
        PathOutsideWorkspace { path } => json!({
            "kind": "path_outside_workspace", "path": path,
        }),
        SandboxBlocked { reason } => json!({ "kind": "sandbox_blocked", "reason": reason }),
        PolicyDenied { reason } => json!({ "kind": "policy_denied", "reason": reason }),
        ProcessExited { exit_code } => json!({
            "kind": "process_exited", "exit_code": exit_code,
        }),
        SkippedAfterFailure { cause_call_id } => json!({
            "kind": "skipped_after_prior_failure", "cause_call_id": cause_call_id,
        }),
        McpFault { server, tool, kind } => json!({
            "kind": "mcp_fault",
            "server": server,
            "tool": tool,
            "mcp_kind": serde_json::to_string(kind).unwrap_or_default().trim_matches('"'),
        }),
        BlobStoreFault { reason } => json!({ "kind": "blob_store_fault", "reason": reason }),
        ResourceMissing { path } => json!({ "kind": "resource_missing", "path": path }),
        IoFault { reason } => json!({ "kind": "io_fault", "reason": reason }),
        ResourceOom {
            scope,
            peak_rss_bytes,
        } => json!({
            "kind": "resource_oom",
            "scope": scope,
            "peak_rss_bytes": peak_rss_bytes,
        }),
    }
}

pub fn throw_tool_call_error<'js>(
    ctx: &Ctx<'js>,
    tool: &str,
    failure: &ToolFailure,
) -> rquickjs::Error {
    let model = project_model_failure(failure);
    let stage = serde_json::to_string(&model.stage).unwrap_or_default();

    let error = match Object::new(ctx.clone()) {
        Ok(object) => object,
        Err(error) => return error,
    };
    if let Err(error) = error.set("name", TOOL_CALL_ERROR_NAME) {
        return error;
    }
    if let Err(error) = error.set("tool", tool) {
        return error;
    }
    if let Err(error) = error.set("stage", stage.trim_matches('"')) {
        return error;
    }
    if let Err(error) = error.set("code", model.code.as_str()) {
        return error;
    }
    if let Err(error) = error.set("retryable", model.retryable) {
        return error;
    }
    let detail_text = serde_json::to_string(&detail_to_json(&model.detail)).unwrap_or_default();
    match ctx.json_parse(detail_text) {
        Ok(value) => {
            if let Err(error) = error.set("detail", value) {
                return error;
            }
        }
        Err(error) => return error,
    }
    if let Err(error) = error.set("hint", model.recovery_hint) {
        return error;
    }
    if let Err(error) = error.set(
        "message",
        format!(
            "tool `{tool}` failed: stage={} code={}",
            model.stage.stage_debug(),
            model.code
        ),
    ) {
        return error;
    }
    let value = if let Ok(make_fn) = ctx.globals().get::<_, Function>(MAKE_TOOL_CALL_ERROR_FN) {
        match make_fn.call::<_, Value>((error.clone(),)) {
            Ok(inst) => inst,
            Err(_) => error.into_value(),
        }
    } else {
        error.into_value()
    };
    ctx.throw(value)
}

pub struct ToolCallErrorView {
    pub tool: Option<String>,
    pub stage: Option<String>,
    pub code: Option<String>,
    pub retryable: Option<bool>,
    pub hint: Option<String>,
}

pub fn view_tool_call_error(value: &Value<'_>) -> Option<ToolCallErrorView> {
    let object = value.as_object()?;
    let name: Option<String> = object.get("name").ok()?;
    if name.as_deref() != Some(TOOL_CALL_ERROR_NAME) {
        return None;
    }
    Some(ToolCallErrorView {
        tool: object.get("tool").ok(),
        stage: object.get("stage").ok(),
        code: object.get("code").ok(),
        retryable: object.get("retryable").ok(),
        hint: object.get("hint").ok(),
    })
}

trait StageDebug {
    fn stage_debug(&self) -> &'static str;
}

impl StageDebug for ErrorStage {
    fn stage_debug(&self) -> &'static str {
        match self {
            ErrorStage::Registry => "Registry",
            ErrorStage::Policy => "Policy",
            ErrorStage::ArgsDecode => "ArgsDecode",
            ErrorStage::Permission => "Permission",
            ErrorStage::Sandbox => "Sandbox",
            ErrorStage::Scheduler => "Scheduler",
            ErrorStage::Execution => "Execution",
            ErrorStage::Timeout => "Timeout",
            ErrorStage::Cancelled => "Cancelled",
            ErrorStage::Transport => "Transport",
            ErrorStage::Resource => "Resource",
        }
    }
}

pub fn console_function<'js>(
    ctx: &Ctx<'js>,
    sink: &Arc<Mutex<Vec<String>>>,
    level: &'static str,
) -> rquickjs::Result<Function<'js>> {
    let sink = Arc::clone(sink);
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, parts: rquickjs::function::Rest<Value<'js>>| -> rquickjs::Result<()> {
            let mut line = String::new();
            for (index, part) in parts.iter().enumerate() {
                if index > 0 {
                    line.push(' ');
                }
                if let Some(text) = part.as_string() {
                    line.push_str(&text.to_string()?);
                } else if let Some(text) = ctx.json_stringify(part.clone())? {
                    line.push_str(&text.to_string()?);
                } else {
                    line.push_str("<unserializable>");
                }
            }
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("[{level}] {line}"));
            Ok(())
        },
    )
}
