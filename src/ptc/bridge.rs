use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use qaqh_tool_core::v2::ToolFailure;
use rquickjs::{AsyncContext, Object, Value};

use crate::ptc::contract::throw_tool_call_error;

type ToolFnFuture<'js> = Pin<Box<dyn Future<Output = rquickjs::Result<Value<'js>>> + 'js>>;

fn tool_fn<'js>(
    state: Arc<BridgeState>,
    tool: String,
) -> impl Fn(Value<'js>) -> ToolFnFuture<'js> + 'js {
    move |args: Value<'js>| {
        let state = Arc::clone(&state);
        let tool = tool.clone();
        Box::pin(execute_subcall(state, tool, args))
    }
}

pub trait ToolHost: Send + Sync + 'static {
    fn tool_names(&self) -> Vec<String>;

    fn call(
        &self,
        call_id: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, ToolFailure>> + Send>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubCallRecord {
    pub call_id: String,
    pub tool: String,
    pub ok: bool,
    pub failure_code: Option<String>,
}

struct BridgeState {
    host: Arc<dyn ToolHost>,
    parent_call_id: String,
    seq: AtomicU64,
    records: Mutex<Vec<SubCallRecord>>,
}

impl BridgeState {
    fn next_call_id(&self) -> String {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{}:ptc:{}", self.parent_call_id, seq)
    }

    fn record(&self, call_id: String, tool: &str, ok: bool, failure_code: Option<String>) {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(SubCallRecord {
                call_id,
                tool: tool.to_string(),
                ok,
                failure_code,
            });
    }
}

pub struct ToolBridge {
    state: Arc<BridgeState>,
}

impl ToolBridge {
    pub fn new(host: Arc<dyn ToolHost>, parent_call_id: impl Into<String>) -> Self {
        Self {
            state: Arc::new(BridgeState {
                host,
                parent_call_id: parent_call_id.into(),
                seq: AtomicU64::new(0),
                records: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn take_records(&self) -> Vec<SubCallRecord> {
        std::mem::take(&mut self.state.records.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub async fn install(&self, ctx: &AsyncContext) -> rquickjs::Result<()> {
        let names = self.state.host.tool_names();
        let state = Arc::clone(&self.state);
        ctx.async_with(async move |js_ctx| {
            let tools = Object::new(js_ctx.clone())?;
            for name in names {
                let state = Arc::clone(&state);
                let tool_name = name.clone();
                let function = rquickjs::Function::new(
                    js_ctx.clone(),
                    rquickjs::function::Async(tool_fn(state, tool_name)),
                )?;
                tools.set(name.as_str(), function)?;
            }
            js_ctx.globals().set("tools", tools)?;
            Ok(())
        })
        .await
        .map_err(|_job_error| rquickjs::Error::Exception)
        .and_then(|inner| inner)
    }
}

async fn execute_subcall<'js>(
    state: Arc<BridgeState>,
    tool: String,
    args: Value<'js>,
) -> rquickjs::Result<Value<'js>> {
    let call_id = state.next_call_id();
    let ctx = args.ctx().clone();
    let args_json = if args.is_undefined() || args.is_null() {
        "{}".to_string()
    } else {
        match ctx.json_stringify(args.clone())? {
            Some(text) => text.to_string()?,
            None => "{}".to_string(),
        }
    };
    let args_value: serde_json::Value =
        serde_json::from_str(&args_json).unwrap_or(serde_json::Value::Null);

    match state.host.call(&call_id, &tool, args_value).await {
        Ok(value_json) => {
            state.record(call_id, &tool, true, None);
            let text = serde_json::to_string(&value_json).map_err(|error| rquickjs::Error::FromJs {
                from: "json",
                to: "string",
                message: Some(error.to_string()),
            })?;
            ctx.json_parse(text)
        }
        Err(failure) => {
            state.record(call_id, &tool, false, Some(failure.code.as_str().to_string()));
            Err(throw_tool_call_error(&ctx, &tool, &failure))
        }
    }
}
