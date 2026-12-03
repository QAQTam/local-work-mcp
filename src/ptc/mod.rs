pub mod bridge;
pub mod contract;
pub mod runner;
pub mod sandbox;
pub mod sdk;
pub mod strip;

use std::sync::Arc;

use qaqh_tool_core::v2::{ErrorDetail, ErrorStage, ToolErrorCode, ToolFailure};
use tokio::sync::{mpsc, oneshot};

pub use bridge::ToolHost;
pub use runner::{run_function_body, RunFailureKind, RunOptions, RunOutcome, RunReport};
pub use sandbox::{Sandbox, SandboxLimits};
pub use sdk::{render_ptc_sdk_instructions, PtcToolDecl};

enum PtcCommand {
    Run {
        code: String,
        host: Arc<dyn ToolHost>,
        options: RunOptions,
        reply: oneshot::Sender<Result<RunReport, ToolFailure>>,
    },
    Reset {
        reply: oneshot::Sender<Result<(), String>>,
    },
}

#[derive(Clone)]
pub struct PtcEngine {
    tx: mpsc::UnboundedSender<PtcCommand>,
}

impl std::fmt::Debug for PtcEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtcEngine").finish()
    }
}

impl PtcEngine {
    pub fn spawn(limits: SandboxLimits) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<PtcCommand>();
        let _ = std::thread::Builder::new()
            .name("ptc-qjs-vm".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&rt, async move {
                    let mut sandbox = Sandbox::new(&limits).await.ok();
                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            PtcCommand::Run {
                                code,
                                host,
                                options,
                                reply,
                            } => {
                                let res = match sandbox.as_ref() {
                                    Some(sb) => {
                                        run_function_body(sb, host, &code, &options).await
                                    }
                                    None => {
                                        sandbox = Sandbox::new(&limits).await.ok();
                                        match sandbox.as_ref() {
                                            Some(sb) => {
                                                run_function_body(sb, host, &code, &options).await
                                            }
                                            None => Err(ToolFailure::new(
                                                ErrorStage::Sandbox,
                                                ToolErrorCode::sandbox_blocked(),
                                                ErrorDetail::SandboxBlocked {
                                                    reason: "failed to initialize rquickjs sandbox"
                                                        .to_string(),
                                                },
                                            )),
                                        }
                                    }
                                };
                                let _ = reply.send(res);
                            }
                            PtcCommand::Reset { reply } => {
                                let res = match sandbox.as_ref() {
                                    Some(sb) => sb.clear_state().await.map_err(|e| e.to_string()),
                                    None => Ok(()),
                                };
                                let _ = reply.send(res);
                            }
                        }
                    }
                });
            });
        Self { tx }
    }

    #[allow(clippy::result_large_err)]
    pub async fn run(
        &self,
        code: String,
        host: Arc<dyn ToolHost>,
        options: RunOptions,
    ) -> Result<RunReport, ToolFailure> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(PtcCommand::Run {
                code,
                host,
                options,
                reply: reply_tx,
            })
            .map_err(|_| {
                ToolFailure::new(
                    ErrorStage::Transport,
                    ToolErrorCode::io_fault(),
                    ErrorDetail::IoFault {
                        reason: "PTC VM thread is not running".to_string(),
                    },
                )
            })?;
        reply_rx.await.map_err(|_| {
            ToolFailure::new(
                ErrorStage::Transport,
                ToolErrorCode::io_fault(),
                ErrorDetail::IoFault {
                    reason: "PTC VM dropped response channel".to_string(),
                },
            )
        })?
    }

    #[allow(dead_code)]
    pub async fn reset_state(&self) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(PtcCommand::Reset { reply: reply_tx })
            .map_err(|_| "PTC VM thread stopped".to_string())?;
        reply_rx
            .await
            .map_err(|_| "PTC VM dropped reset channel".to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::time::Duration;

    struct StubHost;

    impl ToolHost for StubHost {
        fn tool_names(&self) -> Vec<String> {
            vec!["echo".to_string(), "fail".to_string()]
        }

        fn call(
            &self,
            _call_id: &str,
            tool: &str,
            args: serde_json::Value,
        ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, ToolFailure>> + Send>> {
            let tool = tool.to_string();
            Box::pin(async move {
                match tool.as_str() {
                    "echo" => Ok(serde_json::json!({ "ok": true, "echo": args })),
                    "fail" => Err(ToolFailure::new(
                        ErrorStage::Execution,
                        ToolErrorCode::text_mismatch(),
                        ErrorDetail::TextMismatch {
                            path: "demo.txt".to_string(),
                            reason: "anchor missing".to_string(),
                        },
                    )
                    .with_hint("re-read demo.txt")),
                    _ => Err(ToolFailure::new(
                        ErrorStage::Registry,
                        ToolErrorCode::field_violation(),
                        ErrorDetail::FieldViolation {
                            field: "tool".to_string(),
                            reason: "unknown".to_string(),
                        },
                    )),
                }
            })
        }
    }

    #[tokio::test]
    async fn ptc_engine_runs_ts_allsettled_state_and_hard_gates() {
        let engine = PtcEngine::spawn(SandboxLimits::default());
        let host: Arc<dyn ToolHost> = Arc::new(StubHost);

        // 1. TS strip + Promise.allSettled + ToolCallError if-line + state persistence
        let rep = engine
            .run(
                r#"
                interface Out { ok: string[]; errCode?: string }
                state.count = (state.count ?? 0) + 1;
                const settled = await Promise.allSettled([
                    tools.echo({ n: 1 }),
                    tools.fail({}),
                ]);
                const ok = settled
                    .filter((r) => r.status === "fulfilled")
                    .map((r: any) => r.value.echo.n);
                const err = settled.find((r) => r.status === "rejected") as any;
                const out: Out = { ok, errCode: err?.reason?.code };
                console.log("state.count=", state.count);
                return { out, count: state.count };
                "#
                .to_string(),
                Arc::clone(&host),
                RunOptions {
                    timeout: Duration::from_secs(5),
                    reset_state: false,
                    parent_call_id: "t1".to_string(),
                },
            )
            .await
            .expect("ptc run ok");
        assert!(matches!(rep.outcome, RunOutcome::Completed { .. }));
        assert_eq!(rep.subcalls.len(), 2);
        assert_eq!(rep.subcalls[0].call_id, "t1:ptc:1");
        assert!(rep.subcalls[0].ok);
        assert_eq!(rep.subcalls[1].call_id, "t1:ptc:2");
        assert!(!rep.subcalls[1].ok);
        assert_eq!(rep.subcalls[1].failure_code.as_deref(), Some("text_mismatch"));
        if let RunOutcome::Completed { value: Some(v), .. } = rep.outcome {
            assert_eq!(v["count"], serde_json::json!(1));
            assert_eq!(v["out"]["errCode"], serde_json::json!("text_mismatch"));
        } else {
            panic!("unexpected outcome");
        }

        // 2. State persists on next turn
        let rep2 = engine
            .run(
                "state.count = (state.count ?? 0) + 1; return state.count;".to_string(),
                Arc::clone(&host),
                RunOptions {
                    timeout: Duration::from_secs(5),
                    reset_state: false,
                    parent_call_id: "t2".to_string(),
                },
            )
            .await
            .expect("turn 2 ok");
        assert!(matches!(
            rep2.outcome,
            RunOutcome::Completed {
                value: Some(serde_json::Value::Number(ref n)),
                state_reset: false
            } if n.as_u64() == Some(2)
        ));

        // 3. Hard gate: OOM uncatchable
        let oom = engine
            .run(
                r#"try { return "x".repeat(64 * 1024 * 1024); } catch (e) { return "caught"; }"#
                    .to_string(),
                Arc::clone(&host),
                RunOptions {
                    timeout: Duration::from_secs(5),
                    reset_state: false,
                    parent_call_id: "t3".to_string(),
                },
            )
            .await
            .expect("oom returns report");
        assert!(matches!(
            oom.outcome,
            RunOutcome::Failed {
                kind: RunFailureKind::OutOfMemory,
                state_reset: true,
                ..
            }
        ));

        // 4. Hard gate: infinite loop uncatchable interrupt
        let timeout_rep = engine
            .run(
                r#"try { while (true) {} } catch (e) { return "caught"; }"#.to_string(),
                Arc::clone(&host),
                RunOptions {
                    timeout: Duration::from_millis(300),
                    reset_state: false,
                    parent_call_id: "t4".to_string(),
                },
            )
            .await
            .expect("timeout returns report");
        assert!(matches!(
            timeout_rep.outcome,
            RunOutcome::Failed {
                kind: RunFailureKind::Timeout,
                state_reset: true,
                ..
            }
        ));

        // 5. Hard gate: zero environment
        let env_rep = engine
            .run(
                r#"return [typeof process, typeof require, typeof fetch, typeof Bun, typeof Deno];"#
                    .to_string(),
                Arc::clone(&host),
                RunOptions {
                    timeout: Duration::from_secs(5),
                    reset_state: false,
                    parent_call_id: "t5".to_string(),
                },
            )
            .await
            .expect("env probe ok");
        assert!(matches!(
            env_rep.outcome,
            RunOutcome::Completed {
                value: Some(ref v),
                ..
            } if *v == serde_json::json!(["undefined", "undefined", "undefined", "undefined", "undefined"])
        ));
    }
}
