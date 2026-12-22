use qaqh_protocol::ExecSessionState;
use qaqh_tools::process::exec_session::ExecSessionView;
use regex::RegexBuilder;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

const MAX_RETAINED_JOBS: usize = 200;
const TAIL_RING_LINES: usize = 80;
const MAX_ERROR_HIGHLIGHTS: usize = 20;
const MAX_LOG_RESPONSE_BYTES: usize = 32 * 1024;
const MAX_HIGHLIGHT_LINE_CHARS: usize = 240;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn looks_like_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error:")
        || lower.contains("error[")
        || lower.contains("failed")
        || lower.contains("failure")
        || lower.contains("panic")
        || lower.contains("traceback")
        || lower.contains("exception")
        || lower.contains("fatal:")
        || lower.starts_with("err ")
        || lower.contains("assertion failed")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Exited(i32),
    Killed(String),
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited(_) => "exited",
            Self::Killed(_) => "killed",
        }
    }

    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Running)
    }

    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Exited(code) => Some(*code),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub job_id: String,
    pub command: String,
    pub cwd: Option<String>,
    pub tty: bool,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub last_output_at_ms: i64,
    pub status: JobStatus,
    pub total_bytes: u64,
    pub total_lines: u64,
    pub log_path: PathBuf,
    pub tail_lines: Vec<String>,
    pub error_highlights: Vec<String>,
}

impl JobSnapshot {
    pub fn runtime_ms(&self) -> i64 {
        let end = self.finished_at_ms.unwrap_or_else(now_ms);
        (end - self.started_at_ms).max(0)
    }

    pub fn idle_ms(&self) -> i64 {
        if self.status.is_terminal() {
            return 0;
        }
        (now_ms() - self.last_output_at_ms).max(0)
    }

    pub fn to_summary_json(&self, tail_limit: usize) -> Value {
        let tail_start = self.tail_lines.len().saturating_sub(tail_limit);
        let tail = self.tail_lines[tail_start..].join("\n");
        let mut obj = json!({
            "job_id": self.job_id,
            "command": truncate_chars(&self.command, 160),
            "status": self.status.as_str(),
            "tty": self.tty,
            "runtime_ms": self.runtime_ms(),
            "idle_ms": self.idle_ms(),
            "total_bytes": self.total_bytes,
            "total_lines": self.total_lines,
            "log_path": self.log_path.to_string_lossy(),
        });
        if let Some(code) = self.status.exit_code() {
            obj["exit_code"] = json!(code);
        } else if let JobStatus::Killed(reason) = &self.status {
            obj["kill_reason"] = json!(reason);
        }
        if let Some(cwd) = &self.cwd {
            obj["cwd"] = json!(cwd);
        }
        if !self.error_highlights.is_empty() {
            obj["error_highlights"] = json!(self.error_highlights);
        }
        if !tail.is_empty() {
            obj["tail"] = json!(tail);
        }
        obj
    }
}

struct JobEntry {
    job_id: String,
    owner_session_id: String,
    command: String,
    cwd: Option<String>,
    tty: bool,
    started_at_ms: i64,
    finished_at_ms: Option<i64>,
    last_output_at_ms: i64,
    status: JobStatus,
    total_bytes: u64,
    total_lines: u64,
    log_path: PathBuf,
    log_file: Option<File>,
    pending_line: String,
    tail_ring: VecDeque<String>,
    error_highlights: VecDeque<String>,
}

impl JobEntry {
    fn snapshot(&self) -> JobSnapshot {
        let mut tail_lines: Vec<String> = self.tail_ring.iter().cloned().collect();
        if !self.pending_line.is_empty() {
            tail_lines.push(self.pending_line.clone());
        }
        JobSnapshot {
            job_id: self.job_id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            tty: self.tty,
            started_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            last_output_at_ms: self.last_output_at_ms,
            status: self.status.clone(),
            total_bytes: self.total_bytes,
            total_lines: self.total_lines,
            log_path: self.log_path.clone(),
            tail_lines,
            error_highlights: self.error_highlights.iter().cloned().collect(),
        }
    }

    fn push_complete_line(&mut self, raw_line: String) {
        let line = raw_line.trim_end_matches('\r').to_string();
        self.total_lines = self.total_lines.saturating_add(1);
        if looks_like_error_line(&line) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                if self.error_highlights.len() >= MAX_ERROR_HIGHLIGHTS {
                    self.error_highlights.pop_front();
                }
                self.error_highlights
                    .push_back(truncate_chars(trimmed, MAX_HIGHLIGHT_LINE_CHARS));
            }
        }
        if self.tail_ring.len() >= TAIL_RING_LINES {
            self.tail_ring.pop_front();
        }
        self.tail_ring.push_back(line);
    }

    fn append_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(text.len() as u64);
        self.last_output_at_ms = now_ms();

        if self.log_file.is_none() {
            if let Some(parent) = self.log_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            self.log_file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log_path)
                .ok();
        }
        if let Some(file) = self.log_file.as_mut() {
            let _ = file.write_all(text.as_bytes());
        }

        let mut start = 0usize;
        let bytes = text.as_bytes();
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                self.pending_line.push_str(&text[start..idx]);
                let completed = std::mem::take(&mut self.pending_line);
                self.push_complete_line(completed);
                start = idx + 1;
            }
        }
        if start < text.len() {
            self.pending_line.push_str(&text[start..]);
            // Guard against unbounded single lines (e.g. progress bars using \r without \n)
            if self.pending_line.len() > 4096 {
                let overflow = std::mem::take(&mut self.pending_line);
                let last_cr = overflow
                    .rsplit('\r')
                    .next()
                    .unwrap_or(&overflow)
                    .to_string();
                self.pending_line = truncate_chars(&last_cr, 1024);
            }
        }
    }

    fn flush_pending(&mut self) {
        if !self.pending_line.is_empty() {
            let tail = std::mem::take(&mut self.pending_line);
            self.push_complete_line(tail);
        }
        if let Some(file) = self.log_file.as_mut() {
            let _ = file.flush();
        }
    }
}

struct RegistryState {
    jobs: HashMap<String, JobEntry>,
    order: VecDeque<String>,
}

#[derive(Clone)]
pub struct JobRegistry {
    log_dir: PathBuf,
    state: Arc<Mutex<RegistryState>>,
    notify: Arc<Notify>,
}

impl std::fmt::Debug for JobRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobRegistry")
            .field("log_dir", &self.log_dir)
            .finish()
    }
}

impl JobRegistry {
    pub fn new() -> Self {
        let log_dir = std::env::temp_dir()
            .join("local-work-mcp-jobs")
            .join(format!("pid-{}", std::process::id()));
        Self::with_log_dir(log_dir)
    }

    pub fn with_log_dir(log_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&log_dir);
        Self {
            log_dir,
            state: Arc::new(Mutex::new(RegistryState {
                jobs: HashMap::new(),
                order: VecDeque::new(),
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    fn log_path_for(&self, job_id: &str) -> PathBuf {
        let safe: String = job_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.log_dir.join(format!("{safe}.log"))
    }

    fn status_from_view(view: &ExecSessionView) -> JobStatus {
        match &view.state {
            ExecSessionState::Running => JobStatus::Running,
            ExecSessionState::Exited { exit_code } => JobStatus::Exited(*exit_code),
            other => JobStatus::Killed(format!("{other:?}")),
        }
    }

    pub fn upsert(&self, view: &ExecSessionView) {
        let mut st = lock(&self.state);
        let status = Self::status_from_view(view);
        if let Some(entry) = st.jobs.get_mut(&view.id) {
            entry.status = status;
            if view.finished_at_ms.is_some() {
                entry.finished_at_ms = view.finished_at_ms;
            }
        } else {
            let log_path = self.log_path_for(&view.id);
            let started = if view.started_at_ms > 0 {
                view.started_at_ms
            } else {
                now_ms()
            };
            st.jobs.insert(
                view.id.clone(),
                JobEntry {
                    job_id: view.id.clone(),
                    owner_session_id: view.owner_session_id.clone(),
                    command: view.command.clone(),
                    cwd: view.cwd.clone(),
                    tty: view.tty,
                    started_at_ms: started,
                    finished_at_ms: view.finished_at_ms,
                    last_output_at_ms: started,
                    status,
                    total_bytes: 0,
                    total_lines: 0,
                    log_path,
                    log_file: None,
                    pending_line: String::new(),
                    tail_ring: VecDeque::new(),
                    error_highlights: VecDeque::new(),
                },
            );
            st.order.push_back(view.id.clone());
            self.prune_locked(&mut st);
        }
        drop(st);
        self.notify.notify_waiters();
    }

    pub fn append_output(&self, job_id: &str, text: &str) {
        let mut st = lock(&self.state);
        if let Some(entry) = st.jobs.get_mut(job_id) {
            entry.append_text(text);
        }
        drop(st);
        self.notify.notify_waiters();
    }

    pub fn finish(&self, view: &ExecSessionView, transcript: &str) {
        let mut st = lock(&self.state);
        let status = Self::status_from_view(view);
        if let Some(entry) = st.jobs.get_mut(&view.id) {
            if entry.total_bytes == 0 && !transcript.is_empty() {
                entry.append_text(transcript);
            }
            entry.flush_pending();
            entry.status = status;
            entry.finished_at_ms = view.finished_at_ms.or_else(|| Some(now_ms()));
            entry.log_file = None; // release file handle once finished
        } else {
            let log_path = self.log_path_for(&view.id);
            let mut entry = JobEntry {
                job_id: view.id.clone(),
                owner_session_id: view.owner_session_id.clone(),
                command: view.command.clone(),
                cwd: view.cwd.clone(),
                tty: view.tty,
                started_at_ms: view.started_at_ms,
                finished_at_ms: view.finished_at_ms.or_else(|| Some(now_ms())),
                last_output_at_ms: now_ms(),
                status,
                total_bytes: 0,
                total_lines: 0,
                log_path,
                log_file: None,
                pending_line: String::new(),
                tail_ring: VecDeque::new(),
                error_highlights: VecDeque::new(),
            };
            if !transcript.is_empty() {
                entry.append_text(transcript);
            }
            entry.flush_pending();
            entry.log_file = None;
            st.jobs.insert(view.id.clone(), entry);
            st.order.push_back(view.id.clone());
            self.prune_locked(&mut st);
        }
        drop(st);
        self.notify.notify_waiters();
    }

    pub fn mark_killed(&self, job_id: &str, reason: &str) {
        let mut st = lock(&self.state);
        if let Some(entry) = st.jobs.get_mut(job_id) {
            if !entry.status.is_terminal() {
                entry.flush_pending();
                entry.status = JobStatus::Killed(reason.to_string());
                entry.finished_at_ms = Some(now_ms());
                entry.log_file = None;
            }
        }
        drop(st);
        self.notify.notify_waiters();
    }

    fn prune_locked(&self, st: &mut RegistryState) {
        while st.jobs.len() > MAX_RETAINED_JOBS {
            if let Some(pos) = st.order.iter().position(|id| {
                st.jobs
                    .get(id)
                    .is_some_and(|e| e.status.is_terminal())
            }) {
                if let Some(old_id) = st.order.remove(pos) {
                    if let Some(removed) = st.jobs.remove(&old_id) {
                        let _ = fs::remove_file(removed.log_path);
                    }
                }
            } else {
                break;
            }
        }
    }

    pub fn get(&self, job_id: &str) -> Option<JobSnapshot> {
        let st = lock(&self.state);
        st.jobs.get(job_id).map(JobEntry::snapshot)
    }

    pub fn list(&self, owner_session_id: Option<&str>, include_finished: bool) -> Vec<JobSnapshot> {
        let st = lock(&self.state);
        let mut out: Vec<JobSnapshot> = st
            .order
            .iter()
            .rev()
            .filter_map(|id| st.jobs.get(id))
            .filter(|e| {
                owner_session_id.is_none_or(|owner| e.owner_session_id == owner)
                    && (include_finished || !e.status.is_terminal())
            })
            .map(JobEntry::snapshot)
            .collect();
        // Put running jobs first while preserving recency within each group
        out.sort_by_key(|s| if s.status.is_terminal() { 1 } else { 0 });
        out
    }

    pub fn running_ids(&self, owner_session_id: Option<&str>) -> Vec<String> {
        self.list(owner_session_id, false)
            .into_iter()
            .map(|s| s.job_id)
            .collect()
    }

    pub fn read_logs(
        &self,
        job_id: &str,
        tail_lines: Option<usize>,
        from_line: Option<usize>,
        max_lines: Option<usize>,
        grep_pattern: Option<&str>,
    ) -> Result<Value, String> {
        let snap = self
            .get(job_id)
            .ok_or_else(|| format!("Unknown job_id '{job_id}'. Call job_ctl({{ action: \"list\" }}) to see known jobs."))?;

        let regex = match grep_pattern.map(str::trim).filter(|s| !s.is_empty()) {
            Some(pat) => Some(
                RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| format!("Invalid grep regex '{pat}': {e}"))?,
            ),
            None => None,
        };

        // Ensure flushed view of the file if still running
        {
            let mut st = lock(&self.state);
            if let Some(entry) = st.jobs.get_mut(job_id) {
                if let Some(f) = entry.log_file.as_mut() {
                    let _ = f.flush();
                }
            }
        }

        let all_lines: Vec<String> = if snap.log_path.exists() {
            let file = File::open(&snap.log_path)
                .map_err(|e| format!("Failed to open job log: {e}"))?;
            BufReader::new(file)
                .lines()
                .map(|r| r.unwrap_or_default().trim_end_matches('\r').to_string())
                .collect()
        } else {
            snap.tail_lines.clone()
        };

        let total_lines = all_lines.len();
        let mut selected: Vec<String> = Vec::new();
        let mut matched_total = 0usize;
        let mut truncated = false;

        if let Some(re) = regex {
            let limit = max_lines.unwrap_or(120).clamp(1, 500);
            let mut bytes = 0usize;
            for (idx, line) in all_lines.iter().enumerate() {
                if re.is_match(line) {
                    matched_total += 1;
                    if selected.len() < limit && bytes < MAX_LOG_RESPONSE_BYTES {
                        let formatted = format!("{}: {}", idx + 1, line);
                        bytes += formatted.len() + 1;
                        selected.push(formatted);
                    } else {
                        truncated = true;
                    }
                }
            }
        } else if let Some(start_1based) = from_line {
            let start_idx = start_1based.saturating_sub(1).min(total_lines);
            let limit = max_lines.unwrap_or(120).clamp(1, 500);
            let mut bytes = 0usize;
            for (offset, line) in all_lines[start_idx..].iter().take(limit).enumerate() {
                let formatted = format!("{}: {}", start_idx + offset + 1, line);
                if bytes + formatted.len() + 1 > MAX_LOG_RESPONSE_BYTES && !selected.is_empty() {
                    truncated = true;
                    break;
                }
                bytes += formatted.len() + 1;
                selected.push(formatted);
            }
            if start_idx + selected.len() < total_lines {
                truncated = true;
            }
        } else {
            let limit = tail_lines.unwrap_or(80).clamp(1, 500);
            let start_idx = total_lines.saturating_sub(limit);
            let mut bytes = 0usize;
            let mut rev_selected: Vec<String> = Vec::new();
            for (offset, line) in all_lines[start_idx..].iter().enumerate().rev() {
                let formatted = format!("{}: {}", start_idx + offset + 1, line);
                if bytes + formatted.len() + 1 > MAX_LOG_RESPONSE_BYTES && !rev_selected.is_empty() {
                    truncated = true;
                    break;
                }
                bytes += formatted.len() + 1;
                rev_selected.push(formatted);
            }
            rev_selected.reverse();
            selected = rev_selected;
            if start_idx > 0 {
                truncated = true;
            }
        }

        let mut out = json!({
            "job_id": snap.job_id,
            "status": snap.status.as_str(),
            "exit_code": snap.status.exit_code(),
            "total_lines": total_lines,
            "total_bytes": snap.total_bytes,
            "returned_lines": selected.len(),
            "truncated": truncated,
            "content": selected.join("\n"),
        });
        if grep_pattern.is_some() {
            out["matched_lines"] = json!(matched_total);
        }
        Ok(out)
    }

    pub async fn wait_for_jobs(
        &self,
        job_ids: &[String],
        wait_all: bool,
        wait_duration: Duration,
        until_regex: Option<&str>,
        tail_lines: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Value, String> {
        if job_ids.is_empty() {
            return Err("Provide `job_id` or non-empty `job_ids`.".to_string());
        }
        let regex = match until_regex.map(str::trim).filter(|s| !s.is_empty()) {
            Some(pat) => Some(
                RegexBuilder::new(pat)
                    .case_insensitive(false)
                    .build()
                    .map_err(|e| format!("Invalid until_regex '{pat}': {e}"))?,
            ),
            None => None,
        };

        let started = Instant::now();
        let deadline = started + wait_duration;

        loop {
            let notified = self.notify.notified();

            let mut snaps: Vec<Option<JobSnapshot>> = Vec::with_capacity(job_ids.len());
            for id in job_ids {
                snaps.push(self.get(id));
            }

            let missing: Vec<&String> = job_ids
                .iter()
                .zip(snaps.iter())
                .filter_map(|(id, s)| s.is_none().then_some(id))
                .collect();

            let mut matched_job: Option<(String, String)> = None;
            if let Some(re) = &regex {
                for snap in snaps.iter().flatten() {
                    if let Some(line) = snap.tail_lines.iter().rev().find(|l| re.is_match(l)) {
                        matched_job = Some((snap.job_id.clone(), line.clone()));
                        break;
                    }
                }
            }

            let existing: Vec<&JobSnapshot> = snaps.iter().flatten().collect();
            let all_terminal = !existing.is_empty()
                && missing.is_empty()
                && existing.iter().all(|s| s.status.is_terminal());
            let any_terminal = existing.iter().any(|s| s.status.is_terminal());

            let cancelled = cancel
                .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire));
            let timed_out = Instant::now() >= deadline;

            let ready = (!missing.is_empty() && existing.is_empty())
                || matched_job.is_some()
                || (wait_all && all_terminal)
                || (!wait_all && any_terminal)
                || cancelled
                || timed_out;

            if ready {
                let status_label = if existing.is_empty() && !missing.is_empty() {
                    "not_found"
                } else if matched_job.is_some() {
                    "matched"
                } else if all_terminal || (!wait_all && any_terminal) {
                    "completed"
                } else if cancelled {
                    "cancelled"
                } else {
                    "running"
                };

                let jobs_json: Vec<Value> = existing
                    .iter()
                    .map(|s| s.to_summary_json(tail_lines))
                    .collect();

                let still_running: Vec<&JobSnapshot> = existing
                    .iter()
                    .copied()
                    .filter(|s| !s.status.is_terminal())
                    .collect();

                let hint = if status_label == "not_found" {
                    "Job id not found. Call job_ctl({ action: \"list\" }) to inspect active/recent jobs."
                        .to_string()
                } else if let Some((ref jid, _)) = matched_job {
                    format!(
                        "Pattern matched on {jid}. Process remains active if still running; call job_ctl to inspect logs or kill."
                    )
                } else if !still_running.is_empty() {
                    let max_idle_s = still_running
                        .iter()
                        .map(|s| s.idle_ms() / 1000)
                        .max()
                        .unwrap_or(0);
                    if max_idle_s >= 25 {
                        format!(
                            "{} job(s) still running (no new output for {}s — may be compiling silently or waiting for input). Call job_wait again, check job_ctl(logs), or kill.",
                            still_running.len(),
                            max_idle_s
                        )
                    } else {
                        format!(
                            "{} job(s) still running (last output {}s ago). Call job_wait again to continue waiting without killing the process.",
                            still_running.len(),
                            max_idle_s
                        )
                    }
                } else {
                    "All awaited job(s) have finished. Use job_ctl({ action: \"logs\", job_id, grep: \"error\" }) for full lossless logs if needed."
                        .to_string()
                };

                let mut res = json!({
                    "status": status_label,
                    "waited_ms": started.elapsed().as_millis() as u64,
                    "jobs": jobs_json,
                    "hint": hint,
                });
                if !missing.is_empty() {
                    res["missing_job_ids"] = json!(missing);
                }
                if let Some((jid, line)) = matched_job {
                    res["matched"] = json!({ "job_id": jid, "line": truncate_chars(&line, 240) });
                }
                return Ok(res);
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            let step = remaining.min(Duration::from_millis(250));
            let _ = tokio::time::timeout(step, notified).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_view(id: &str, state: ExecSessionState) -> ExecSessionView {
        ExecSessionView {
            id: id.to_string(),
            owner_session_id: "sess-1".to_string(),
            origin_turn_id: None,
            origin_call_id: None,
            tty: false,
            command: "cargo test".to_string(),
            cwd: Some(".".to_string()),
            state,
            started_at_ms: now_ms(),
            finished_at_ms: None,
            next_offset: 0,
            output_preview: String::new(),
            preview_start_offset: 0,
            output_complete: false,
            capture_omitted_bytes: 0,
            stream_dropped_bytes: 0,
        }
    }

    #[tokio::test]
    async fn registry_tees_logs_to_disk_and_supports_grep_and_wait() {
        let dir = std::env::temp_dir().join(format!("local-work-jobs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = JobRegistry::with_log_dir(dir.clone());

        let view = fake_view("execs_TEST01", ExecSessionState::Running);
        reg.upsert(&view);
        reg.append_output("execs_TEST01", "Compiling a\nCompiling b\nerror[E0425]: cannot find value `x`\n");

        // Wait wakes immediately on regex match
        let matched = reg
            .wait_for_jobs(
                &["execs_TEST01".to_string()],
                false,
                Duration::from_secs(2),
                Some("E0425"),
                10,
                None,
            )
            .await
            .unwrap();
        assert_eq!(matched["status"], json!("matched"));

        // Spawn delayed completion and ensure wait_for_jobs wakes early
        let reg_bg = reg.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let mut done = fake_view("execs_TEST01", ExecSessionState::Exited { exit_code: 101 });
            done.finished_at_ms = Some(now_ms());
            reg_bg.finish(&done, "");
        });

        let waited = reg
            .wait_for_jobs(
                &["execs_TEST01".to_string()],
                true,
                Duration::from_secs(5),
                None,
                10,
                None,
            )
            .await
            .unwrap();
        assert_eq!(waited["status"], json!("completed"));
        assert_eq!(waited["jobs"][0]["exit_code"], json!(101));
        assert!(waited["waited_ms"].as_u64().unwrap() < 2000);

        // Lossless log grep works even after completion
        let logs = reg
            .read_logs("execs_TEST01", None, None, Some(20), Some("cannot find"))
            .unwrap();
        assert_eq!(logs["matched_lines"], json!(1));
        assert!(logs["content"].as_str().unwrap().contains("3: error[E0425]"));

        let _ = fs::remove_dir_all(&dir);
    }
}
