use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_EVENTS: usize = 300;
const MAX_STREAM_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_EVENT_TEXT_BYTES: usize = 4 * 1024;
const MAX_EVENT_SHORT_TEXT_BYTES: usize = 512;
const STREAM_WAKE_INTERVAL: Duration = Duration::from_millis(120);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn cap_text(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = text.len() - end;
    format!("{}\n…[truncated {omitted} bytes]", &text[..end])
}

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

    pub fn zh_label(self) -> &'static str {
        match self {
            Self::Info => "信息",
            Self::Running => "运行中",
            Self::Ok => "成功",
            Self::Blocked => "已拦截",
            Self::Error => "错误",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub category: String,
    pub schema_pretty: String,
}

#[derive(Debug, Clone)]
pub struct PreviewImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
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
    pub tool_name: Option<String>,
    pub call_id: Option<String>,
    pub exec_session_id: Option<String>,
    pub brief: Option<String>,
    pub live_line: Option<String>,
    pub duration_ms: Option<u64>,
    pub args_pretty: Option<String>,
    pub output_text: Option<String>,
    pub code_delta: Option<String>,
    pub preview_image: Option<PreviewImage>,
}

#[derive(Debug, Clone, Default)]
pub struct ServerSummary {
    pub endpoint_url: String,
    pub listen_url: String,
    pub workspace_root: String,
    pub client_id: String,
    pub client_secret: String,
    pub approval_password: String,
    pub default_shell: String,
    pub default_pty: bool,
    pub code_mode: String,
    pub has_tls: bool,
    pub tool_count: usize,
    pub tools: Vec<ToolDescriptor>,
}

type SummaryRefresher = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct MonitorBus {
    inner: Mutex<MonitorState>,
    waker: Mutex<Option<cpui::Waker>>,
    summary_refresher: Mutex<Option<SummaryRefresher>>,
}

#[derive(Default)]
struct MonitorState {
    next_id: u64,
    events: VecDeque<Arc<MonitorEvent>>,
    summary: ServerSummary,
    total_calls: u64,
    blocked_calls: u64,
    error_calls: u64,
    last_stream_wake: Option<Instant>,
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
        let mut guard = lock(&self.waker);
        *guard = Some(waker);
    }

    fn wake(&self) {
        let guard = lock(&self.waker);
        if let Some(w) = guard.as_ref() {
            w.wake();
        }
    }

    pub fn set_summary(&self, summary: ServerSummary) {
        {
            let mut st = lock(&self.inner);
            st.summary = summary;
        }
        self.wake();
    }

    pub fn set_workspace_root(&self, workspace_root: String) {
        {
            let mut st = lock(&self.inner);
            st.summary.workspace_root = workspace_root;
        }
        self.wake();
    }

    pub fn set_summary_refresher(&self, refresher: SummaryRefresher) {
        *lock(&self.summary_refresher) = Some(refresher);
    }

    pub fn trigger_summary_refresh(&self) {
        let refresher = lock(&self.summary_refresher).clone();
        if let Some(cb) = refresher {
            cb();
        }
    }

    pub fn set_tools_and_mode(&self, code_mode: String, tools: Vec<ToolDescriptor>) {
        {
            let mut st = lock(&self.inner);
            st.summary.code_mode = code_mode;
            st.summary.tool_count = tools.len();
            st.summary.tools = tools;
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
        self.push_structured(
            source,
            title,
            status,
            summary,
            detail,
            None,
            None,
            None,
            None,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_structured(
        &self,
        source: impl Into<String>,
        title: impl Into<String>,
        status: EventStatus,
        summary: impl Into<String>,
        detail: impl Into<String>,
        tool_name: Option<String>,
        duration_ms: Option<u64>,
        args_pretty: Option<String>,
        output_text: Option<String>,
        code_delta: Option<String>,
    ) {
        {
            let mut st = lock(&self.inner);
            st.next_id += 1;
            let id = st.next_id;
            let src = source.into();
            if src == "qaqh-tools" {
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
            } else if status == EventStatus::Blocked {
                st.blocked_calls += 1;
            } else if status == EventStatus::Error {
                st.error_calls += 1;
            }
            st.events.push_front(Arc::new(MonitorEvent {
                id,
                timestamp: format_hms(),
                source: src,
                title: cap_text(title.into(), MAX_EVENT_SHORT_TEXT_BYTES),
                status,
                summary: cap_text(summary.into(), MAX_EVENT_SHORT_TEXT_BYTES),
                detail: cap_text(detail.into(), MAX_EVENT_TEXT_BYTES),
                tool_name,
                call_id: None,
                exec_session_id: None,
                brief: None,
                live_line: None,
                duration_ms,
                args_pretty,
                output_text,
                code_delta,
                preview_image: None,
            }));
            while st.events.len() > MAX_EVENTS {
                st.events.pop_back();
            }
        }
        self.wake();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn begin_tool_call(
        &self,
        call_id: &str,
        tool_name: &str,
        title: impl Into<String>,
        summary: impl Into<String>,
        detail: impl Into<String>,
        brief: Option<String>,
        args_pretty: Option<String>,
        exec_session_id: Option<String>,
    ) {
        {
            let mut st = lock(&self.inner);
            st.next_id += 1;
            let id = st.next_id;
            st.events.push_front(Arc::new(MonitorEvent {
                id,
                timestamp: format_hms(),
                source: "qaqh-tools".to_string(),
                title: cap_text(title.into(), MAX_EVENT_SHORT_TEXT_BYTES),
                status: EventStatus::Running,
                summary: cap_text(summary.into(), MAX_EVENT_SHORT_TEXT_BYTES),
                detail: cap_text(detail.into(), MAX_EVENT_TEXT_BYTES),
                tool_name: Some(tool_name.to_string()),
                call_id: Some(call_id.to_string()),
                exec_session_id,
                brief: brief.map(|b| cap_text(b, MAX_EVENT_SHORT_TEXT_BYTES)),
                live_line: None,
                duration_ms: None,
                args_pretty: args_pretty.map(|a| cap_text(a, MAX_EVENT_TEXT_BYTES)),
                output_text: None,
                code_delta: None,
                preview_image: None,
            }));
            while st.events.len() > MAX_EVENTS {
                st.events.pop_back();
            }
        }
        self.wake();
    }

    pub fn bind_exec_session(&self, call_id: &str, exec_session_id: &str) {
        let mut st = lock(&self.inner);
        if let Some(ev) = st
            .events
            .iter_mut()
            .find(|e| e.call_id.as_deref() == Some(call_id))
        {
            Arc::make_mut(ev).exec_session_id = Some(exec_session_id.to_string());
        }
    }

    pub fn append_exec_stream(&self, exec_session_id: &str, chunk: &str) {
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            return;
        }
        let latest_line = trimmed
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(trimmed);
        let preview_line: String = latest_line.chars().take(100).collect();

        let should_wake = {
            let mut st = lock(&self.inner);
            let Some(ev) = st.events.iter_mut().find(|e| {
                e.status == EventStatus::Running
                    && e.exec_session_id.as_deref() == Some(exec_session_id)
            }) else {
                return;
            };
            let ev = Arc::make_mut(ev);
            ev.live_line = Some(preview_line);
            let out = ev.output_text.get_or_insert_with(String::new);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(trimmed);
            if out.len() > MAX_STREAM_OUTPUT_BYTES {
                let mut start = out.len() - MAX_STREAM_OUTPUT_BYTES;
                while start < out.len() && !out.is_char_boundary(start) {
                    start += 1;
                }
                out.drain(..start);
            }
            let now = Instant::now();
            if st
                .last_stream_wake
                .is_none_or(|prev| now.duration_since(prev) >= STREAM_WAKE_INTERVAL)
            {
                st.last_stream_wake = Some(now);
                true
            } else {
                false
            }
        };
        if should_wake {
            self.wake();
        }
    }

    pub fn update_exec_live_line(&self, exec_session_id: &str, line: impl Into<String>) {
        let line = line.into();
        let updated = {
            let mut st = lock(&self.inner);
            if let Some(ev) = st.events.iter_mut().find(|e| {
                e.status == EventStatus::Running
                    && e.exec_session_id.as_deref() == Some(exec_session_id)
            }) {
                Arc::make_mut(ev).live_line = Some(line);
                true
            } else {
                false
            }
        };
        if updated {
            self.wake();
        }
    }

    pub fn update_call_live_line(&self, call_id: &str, line: impl Into<String>) {
        let line = line.into();
        let updated = {
            let mut st = lock(&self.inner);
            if let Some(ev) = st
                .events
                .iter_mut()
                .find(|e| e.status == EventStatus::Running && e.call_id.as_deref() == Some(call_id))
            {
                Arc::make_mut(ev).live_line = Some(line);
                true
            } else {
                false
            }
        };
        if updated {
            self.wake();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_tool_call(
        &self,
        call_id: &str,
        tool_name: &str,
        title: String,
        status: EventStatus,
        summary: String,
        detail: String,
        brief: Option<String>,
        duration_ms: Option<u64>,
        args_pretty: Option<String>,
        output_text: Option<String>,
        code_delta: Option<String>,
        preview_image: Option<PreviewImage>,
    ) {
        let title = cap_text(title, MAX_EVENT_SHORT_TEXT_BYTES);
        let summary = cap_text(summary, MAX_EVENT_SHORT_TEXT_BYTES);
        let detail = cap_text(detail, MAX_EVENT_TEXT_BYTES);
        let brief = brief.map(|b| cap_text(b, MAX_EVENT_SHORT_TEXT_BYTES));
        let args_pretty = args_pretty.map(|a| cap_text(a, MAX_EVENT_TEXT_BYTES));
        let output_text = output_text.map(|o| cap_text(o, MAX_EVENT_TEXT_BYTES));
        let code_delta = code_delta.map(|c| cap_text(c, MAX_EVENT_TEXT_BYTES));
        {
            let mut st = lock(&self.inner);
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
            if let Some(ev) = st
                .events
                .iter_mut()
                .find(|e| e.call_id.as_deref() == Some(call_id))
            {
                let ev = Arc::make_mut(ev);
                ev.title = title;
                ev.status = status;
                ev.summary = summary;
                ev.detail = detail;
                if brief.is_some() {
                    ev.brief = brief;
                }
                ev.live_line = None;
                ev.duration_ms = duration_ms;
                if args_pretty.is_some() {
                    ev.args_pretty = args_pretty;
                }
                ev.output_text = output_text;
                ev.code_delta = code_delta;
                ev.preview_image = preview_image;
            } else {
                st.next_id += 1;
                let id = st.next_id;
                st.events.push_front(Arc::new(MonitorEvent {
                    id,
                    timestamp: format_hms(),
                    source: "qaqh-tools".to_string(),
                    title,
                    status,
                    summary,
                    detail,
                    tool_name: Some(tool_name.to_string()),
                    call_id: Some(call_id.to_string()),
                    exec_session_id: None,
                    brief,
                    live_line: None,
                    duration_ms,
                    args_pretty,
                    output_text,
                    code_delta,
                    preview_image,
                }));
                while st.events.len() > MAX_EVENTS {
                    st.events.pop_back();
                }
            }
        }
        self.wake();
    }

    pub fn clear(&self) {
        {
            let mut st = lock(&self.inner);
            st.events.clear();
        }
        self.wake();
    }

    pub fn snapshot(&self) -> (ServerSummary, Vec<Arc<MonitorEvent>>, u64, u64, u64) {
        let st = lock(&self.inner);
        (
            st.summary.clone(),
            st.events.iter().cloned().collect(),
            st.total_calls,
            st.blocked_calls,
            st.error_calls,
        )
    }
}
