use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rquickjs::{AsyncContext, AsyncRuntime, Ctx, Object, Value};

#[derive(Debug, Clone)]
pub struct SandboxLimits {
    pub memory_limit: usize,
    pub max_stack_size: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            memory_limit: 32 * 1024 * 1024,
            max_stack_size: 1024 * 1024,
        }
    }
}

pub const STATE_GLOBAL: &str = "__qaq_state";

pub struct Sandbox {
    pub interrupt_flag: Arc<AtomicBool>,
    #[allow(dead_code)]
    runtime: AsyncRuntime,
    ctx: AsyncContext,
    console_sink: Arc<Mutex<Vec<String>>>,
}

impl Sandbox {
    pub async fn new(limits: &SandboxLimits) -> rquickjs::Result<Self> {
        let runtime = AsyncRuntime::new()?;
        runtime.set_memory_limit(limits.memory_limit).await;
        runtime.set_max_stack_size(limits.max_stack_size).await;
        let interrupt_flag = Arc::new(AtomicBool::new(false));
        {
            let flag = Arc::clone(&interrupt_flag);
            runtime
                .set_interrupt_handler(Some(Box::new(move || flag.load(Ordering::Relaxed))))
                .await;
        }
        let ctx = AsyncContext::full(&runtime).await?;
        let console_sink = Arc::new(Mutex::new(Vec::new()));
        Ok(Self {
            interrupt_flag,
            runtime,
            ctx,
            console_sink,
        })
    }

    pub(crate) async fn with_context<F, R>(&self, f: F) -> rquickjs::Result<R>
    where
        F: for<'js> FnOnce(&Ctx<'js>) -> rquickjs::Result<R> + 'static,
        R: 'static,
    {
        self.ctx
            .async_with(async move |ctx| f(&ctx))
            .await
            .map_err(|_job_error| rquickjs::Error::Exception)
            .and_then(|inner| inner)
    }

    pub fn take_console(&self) -> Vec<String> {
        std::mem::take(&mut self.console_sink.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub async fn state_is_initialized(&self) -> rquickjs::Result<bool> {
        self.with_context(|ctx| {
            let value: Value = ctx.globals().get(STATE_GLOBAL)?;
            Ok(!value.is_undefined() && !value.is_null())
        })
        .await
    }

    pub async fn reset_state(&self) -> rquickjs::Result<()> {
        self.with_context(|ctx| {
            let state = Object::new(ctx.clone())?;
            ctx.globals().set(STATE_GLOBAL, state)?;
            Ok(())
        })
        .await
    }

    pub async fn clear_state(&self) -> rquickjs::Result<()> {
        self.with_context(|ctx| {
            ctx.globals()
                .set::<_, Value>(STATE_GLOBAL, Value::new_null(ctx.clone()))?;
            Ok(())
        })
        .await
    }

    pub async fn install_console(&self) -> rquickjs::Result<()> {
        let sink = Arc::clone(&self.console_sink);
        self.with_context(move |ctx| {
            let console = Object::new(ctx.clone())?;
            for (key, level) in [
                ("log", "log"),
                ("warn", "warn"),
                ("error", "error"),
                ("info", "log"),
            ] {
                let function = crate::ptc::contract::console_function(ctx, &sink, level)?;
                console.set(key, function)?;
            }
            ctx.globals().set("console", console)?;
            crate::ptc::contract::install_tool_call_error_class(ctx)?;
            Ok(())
        })
        .await
    }

    pub(crate) fn context(&self) -> &AsyncContext {
        &self.ctx
    }
}
