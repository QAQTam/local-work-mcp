use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_EVENTS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventStatus {
    Info,
    Running,
    Ok,
    Blocked,
    Error,
}

impl EventStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Running => "RUN",
            Self::Ok => "OK",
            Self::Blocked => "BLOCKED",
            Self::Error => "ERR",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MonitorEvent {
    pub id: u64,
    pub timestamp: String,
    pub source: String,
    pub title: String,
    pub status: EventStatus,
    pub summary: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct ServerSummary {
    pub endpoint_url: String,
    pub workspace_root: String,
    pub client_id: String,
    pub approval_password: String,
    pub tool_count: usize,
}

#[derive(Default)]
pub struct MonitorBus {
    inner: Mutex<MonitorState>,
    waker: Mutex<Option<cpui::Waker>>,
}

#[derive(Default)]
struct MonitorState {
    next_id: u64,
    events: VecDeque<MonitorEvent>,
    summary: ServerSummary,
    total_calls: u64,
    blocked_calls: u64,
    error_calls: u64,
}

fn format_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let tod = secs % 86400;
    let h = (tod / 3600 + 8) % 24;
    let m = (tod % 3600) / 60;
    let s = tod % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

impl MonitorBus {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_waker(&self, waker: cpui::Waker) {
        let mut guard = self.waker.lock().unwrap();
        *guard = Some(waker);
    }

    fn wake(&self) {
        if let Some(w) = self.waker.lock().unwrap().as_ref() {
            w.wake();
        }
    }

    pub fn set_summary(&self, summary: ServerSummary) {
        {
            let mut st = self.inner.lock().unwrap();
            st.summary = summary;
        }
        self.wake();
    }

    pub fn push(
        &self,
        source: impl Into<String>,
        title: impl Into<String>,
        status: EventStatus,
        summary: impl Into<String>,
        detail: impl Into<String>,
    ) {
        {
            let mut st = self.inner.lock().unwrap();
            st.next_id += 1;
            let id = st.next_id;
            match status {
                EventStatus::Ok => st.total_calls += 1,
                EventStatus::Blocked => {
                    st.total_calls += 1;
                    st.blocked_calls += 1;
                }
                EventStatus::Error => {
                    st.total_calls += 1;
                    st.error_calls += 1;
                }
                _ => {}
            }
            st.events.push_front(MonitorEvent {
                id,
                timestamp: format_hms(),
                source: source.into(),
                title: title.into(),
                status,
                summary: summary.into(),
                detail: detail.into(),
            });
            while st.events.len() > MAX_EVENTS {
                st.events.pop_back();
            }
        }
        self.wake();
    }

    pub fn clear(&self) {
        {
            let mut st = self.inner.lock().unwrap();
            st.events.clear();
        }
        self.wake();
    }

    pub fn snapshot(&self) -> (ServerSummary, Vec<MonitorEvent>, u64, u64, u64) {
        let st = self.inner.lock().unwrap();
        (
            st.summary.clone(),
            st.events.iter().cloned().collect(),
            st.total_calls,
            st.blocked_calls,
            st.error_calls,
        )
    }
}
