//! Native integration with [Herdr](https://herdr.dev) terminal workspace manager.
//!
//! When `uagent` runs inside a Herdr-managed pane (`HERDR_ENV=1`, `HERDR_SOCKET_PATH`,
//! and `HERDR_PANE_ID`), [`HerdrReporter`] streams lifecycle transitions
//! (`working`, `blocked`, `idle`), session identity (`pane.report_agent_session` with
//! `resume_argv`), display metadata (`pane.report_metadata`), and clean exit releases
//! (`pane.release_agent`) over Herdr's Unix domain socket JSON-RPC protocol.
//!
//! All reporting runs on a single ordered background task with short I/O timeouts so
//! a missing, slow, or stalled Herdr socket never blocks the interactive TUI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::events::{ApprovalRequest, RateLimitInfo};

/// Herdr environment marker injected into managed panes (`"1"` when active).
pub const HERDR_ENV_VAR: &str = "HERDR_ENV";
/// Path to the active Herdr server Unix domain socket.
pub const HERDR_SOCKET_PATH_VAR: &str = "HERDR_SOCKET_PATH";
/// Identifier of the Herdr pane hosting this process (e.g. `w1:p1`).
pub const HERDR_PANE_ID_VAR: &str = "HERDR_PANE_ID";
/// Prefix for all Herdr-injected pane environment variables.
pub const HERDR_ENV_PREFIX: &str = "HERDR_";

/// Canonical `source` identifier sent to Herdr in `pane.report_*` RPCs.
pub const HERDR_SOURCE: &str = "herdr:uagent";
/// Canonical `agent` label sent to Herdr in `pane.report_*` RPCs.
pub const HERDR_AGENT: &str = "uagent";

/// Known Herdr pane environment variables scrubbed from wrapped child CLIs so
/// child integrations (pi, claude, codex, opencode, etc.) do not fight `uagent`
/// for the same pane's status authority.
pub const HERDR_SCRUB_ENV_VARS: &[&str] = &[
    "HERDR_ENV",
    "HERDR_SOCKET_PATH",
    "HERDR_PANE_ID",
    "HERDR_TAB_ID",
    "HERDR_WORKSPACE_ID",
    "HERDR_SESSION",
    "HERDR_BIN_PATH",
];

/// Default per-request connect/write/read timeout matching Herdr's own integrations.
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_millis(500);

const CHANNEL_CAPACITY: usize = 256;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Lifecycle state values accepted by Herdr's `pane.report_agent` RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HerdrAgentState {
    Working,
    Idle,
    Blocked,
    Unknown,
}

impl HerdrAgentState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Blocked => "blocked",
            Self::Unknown => "unknown",
        }
    }
}

/// Resolved Herdr socket & pane configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrConfig {
    pub socket_path: PathBuf,
    pub pane_id: String,
    pub source: String,
    pub agent: String,
    pub timeout: Duration,
}

impl HerdrConfig {
    /// Construct a configuration pointing at an explicit socket path and pane ID.
    #[must_use]
    pub fn new(socket_path: impl Into<PathBuf>, pane_id: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.into(),
            pane_id: pane_id.into(),
            source: HERDR_SOURCE.to_owned(),
            agent: HERDR_AGENT.to_owned(),
            timeout: DEFAULT_IO_TIMEOUT,
        }
    }

    /// Override the per-request socket timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Detect Herdr environment variables from the current process environment.
    ///
    /// Returns `Some` only when `HERDR_ENV=1`, `HERDR_SOCKET_PATH`, and `HERDR_PANE_ID`
    /// are all present and non-empty.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        Self::from_env_lookup(|key| std::env::var(key).ok())
    }

    /// Detect Herdr configuration using an arbitrary key lookup function (ideal for tests).
    #[must_use]
    pub fn from_env_lookup<F>(lookup: F) -> Option<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let env_flag = lookup(HERDR_ENV_VAR)?;
        if env_flag.trim() != "1" {
            return None;
        }
        let socket_path = lookup(HERDR_SOCKET_PATH_VAR)?;
        let socket_path = socket_path.trim();
        if socket_path.is_empty() {
            return None;
        }
        let pane_id = lookup(HERDR_PANE_ID_VAR)?;
        let pane_id = pane_id.trim();
        if pane_id.is_empty() {
            return None;
        }
        Some(Self::new(PathBuf::from(socket_path), pane_id.to_owned()))
    }
}

enum WorkerCommand {
    Send(String),
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

struct ActiveReporter {
    config: HerdrConfig,
    tx: mpsc::Sender<WorkerCommand>,
    seq: AtomicU64,
}

/// Non-blocking, ordered client for reporting `uagent` pane state to Herdr.
///
/// When created outside a Herdr pane via [`HerdrReporter::from_env`], all methods
/// are zero-cost no-ops.
#[derive(Clone, Default)]
pub struct HerdrReporter {
    inner: Option<Arc<ActiveReporter>>,
}

impl std::fmt::Debug for HerdrReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HerdrReporter")
            .field("active", &self.inner.is_some())
            .field("config", &self.inner.as_ref().map(|i| &i.config))
            .finish()
    }
}

impl HerdrReporter {
    /// Create a no-op reporter that discards all events.
    #[must_use]
    pub const fn noop() -> Self {
        Self { inner: None }
    }

    /// Automatically activate if running inside a Herdr pane (`HERDR_ENV=1`,
    /// `HERDR_SOCKET_PATH`, `HERDR_PANE_ID`), otherwise return a no-op reporter.
    #[must_use]
    pub fn from_env() -> Self {
        match HerdrConfig::from_env() {
            Some(cfg) => Self::from_config(cfg),
            None => Self::noop(),
        }
    }

    /// Create an active reporter for an explicit [`HerdrConfig`].
    ///
    /// Spawns a single FIFO worker task on the current Tokio runtime. If no Tokio
    /// runtime is active, returns a no-op reporter instead of panicking.
    #[must_use]
    pub fn from_config(config: HerdrConfig) -> Self {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::debug!("herdr reporter disabled: no active tokio runtime");
            return Self::noop();
        };

        let (tx, rx) = mpsc::channel::<WorkerCommand>(CHANNEL_CAPACITY);
        let worker_socket = config.socket_path.clone();
        let worker_timeout = config.timeout;

        handle.spawn(async move {
            run_worker(worker_socket, worker_timeout, rx).await;
        });

        let initial_seq = initial_monotonic_seq();
        Self {
            inner: Some(Arc::new(ActiveReporter {
                config,
                tx,
                seq: AtomicU64::new(initial_seq),
            })),
        }
    }

    /// Returns `true` when reporting to a Herdr pane is active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Return the active [`HerdrConfig`], if enabled.
    #[must_use]
    pub fn config(&self) -> Option<&HerdrConfig> {
        self.inner.as_ref().map(|i| &i.config)
    }

    /// Queue a `pane.report_agent` state transition (`working`, `blocked`, `idle`, `unknown`).
    ///
    /// Non-blocking: drops the message with a debug log if the bounded queue is full.
    pub fn report_state(
        &self,
        state: HerdrAgentState,
        session_id: Option<&str>,
        message: Option<&str>,
    ) {
        let Some(inner) = &self.inner else {
            return;
        };
        let seq = next_seq(&inner.seq);
        let payload = build_report_agent_payload(&inner.config, seq, state, session_id, message);
        enqueue_payload(&inner.tx, payload);
    }

    /// Queue a `pane.report_agent_session` update for session start, resume, or switch.
    ///
    /// Includes `resume_argv = ["uagent", "--resume", session_id]` so Herdr can
    /// restore the exact `uagent` session across server restarts.
    pub fn report_session(&self, session_id: &str, start_source: Option<&str>) {
        let Some(inner) = &self.inner else {
            return;
        };
        if session_id.trim().is_empty() {
            return;
        }
        let seq = next_seq(&inner.seq);
        let payload = build_report_session_payload(&inner.config, seq, session_id, start_source);
        enqueue_payload(&inner.tx, payload);
    }

    /// Queue a `pane.report_metadata` update showing active provider & model in Herdr's UI.
    pub fn report_metadata(&self, provider: &str, model: Option<&str>) {
        let Some(inner) = &self.inner else {
            return;
        };
        let seq = next_seq(&inner.seq);
        let payload = build_report_metadata_payload(&inner.config, seq, provider, model);
        enqueue_payload(&inner.tx, payload);
    }

    /// Queue a `pane.release_agent` notification without waiting for completion.
    pub fn release(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        let seq = next_seq(&inner.seq);
        let payload = build_release_agent_payload(&inner.config, seq);
        enqueue_payload(&inner.tx, payload);
    }

    /// Wait (up to a short bounded timeout) until all previously queued reports have been processed.
    pub async fn flush(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        let (done_tx, done_rx) = oneshot::channel();
        let timeout = inner.config.timeout.max(SHUTDOWN_DRAIN_TIMEOUT);
        if tokio::time::timeout(timeout, inner.tx.send(WorkerCommand::Flush(done_tx)))
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(timeout, done_rx).await;
        }
    }

    /// Send `pane.release_agent`, drain pending messages, and stop the background worker.
    ///
    /// Always completes within a short bounded timeout even if the Herdr socket is dead or stalled.
    pub async fn release_and_shutdown(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        let seq = next_seq(&inner.seq);
        let payload = build_release_agent_payload(&inner.config, seq);
        let timeout = inner.config.timeout.max(SHUTDOWN_DRAIN_TIMEOUT);
        let _ = tokio::time::timeout(timeout, inner.tx.send(WorkerCommand::Send(payload))).await;

        let (done_tx, done_rx) = oneshot::channel();
        if tokio::time::timeout(timeout, inner.tx.send(WorkerCommand::Shutdown(done_tx)))
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(timeout, done_rx).await;
        }
    }
}

/// Build Herdr's `resume_argv` command for resuming a `uagent` session after a Herdr restart.
///
/// Herdr requires the first element to be a plain command name (no path separators).
#[must_use]
pub fn build_resume_argv(session_id: &str) -> Vec<String> {
    vec![
        HERDR_AGENT.to_owned(),
        "--resume".to_owned(),
        session_id.to_owned(),
    ]
}

/// Returns `true` if an environment variable name belongs to Herdr's pane context.
#[must_use]
pub fn is_herdr_env_var(name: &str) -> bool {
    name.starts_with(HERDR_ENV_PREFIX)
}

/// Remove conflicting `HERDR_*` pane environment variables from a child [`tokio::process::Command`]
/// so wrapped coding CLIs (`pi`, `claude`, `codex`, `opencode`, …) cannot report competing
/// pane state or session IDs over `uagent`'s Herdr pane socket.
///
/// Call this *before* applying explicit per-provider `env` overrides from `config.toml`.
pub fn scrub_herdr_env(cmd: &mut tokio::process::Command) {
    for key in HERDR_SCRUB_ENV_VARS {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if let Some(key_str) = key.to_str()
            && is_herdr_env_var(key_str)
        {
            cmd.env_remove(key);
        }
    }
}

/// Returns `true` when a [`RateLimitInfo`] event represents a blocking/rejected rate limit
/// rather than an informational `allowed` or `allowed_warning` quota notice.
#[must_use]
pub fn is_blocking_rate_limit(info: &RateLimitInfo) -> bool {
    let normalized = info.status.trim().to_ascii_lowercase();
    !matches!(normalized.as_str(), "allowed" | "allowed_warning" | "ok")
}

/// Returns `true` when an error message clearly indicates a rate-limit or quota rejection.
#[must_use]
pub fn is_rate_limit_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("429")
        || lower.contains("quota exceeded")
}

/// Format a concise Herdr blocked-state message for an approval request.
#[must_use]
pub fn format_approval_message(req: &ApprovalRequest) -> String {
    let raw = match req.tool_name.as_deref() {
        Some(tool) if !tool.is_empty() && !req.title.contains(tool) => {
            format!("Approval required: {} ({tool})", req.title)
        }
        _ => format!("Approval required: {}", req.title),
    };
    truncate_utf8(&raw, 160)
}

/// Format a concise Herdr blocked-state message for a rate-limit event.
#[must_use]
pub fn format_rate_limit_message(info: &RateLimitInfo) -> String {
    let kind = info.limit_type.as_deref().unwrap_or("quota");
    let raw = match info.message.as_deref() {
        Some(msg) if !msg.trim().is_empty() => {
            format!("Rate limit ({kind}): {} — {}", info.status, msg.trim())
        }
        _ => format!("Rate limit ({kind}): {}", info.status),
    };
    truncate_utf8(&raw, 160)
}

/// Format a concise Herdr blocked-state message for an error string.
#[must_use]
pub fn format_error_message(message: &str) -> String {
    truncate_utf8(message.trim(), 160)
}

/// Verify connectivity to a Herdr Unix socket within `timeout`.
#[cfg(unix)]
pub async fn probe_socket(path: &Path, timeout: Duration) -> std::io::Result<()> {
    tokio::time::timeout(timeout, tokio::net::UnixStream::connect(path))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "herdr socket timed out"))?
        .map(|_| ())
}

/// Verify connectivity to a Herdr socket (unsupported on non-Unix platforms).
#[cfg(not(unix))]
pub async fn probe_socket(_path: &Path, _timeout: Duration) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "herdr unix socket integration is only supported on Unix platforms",
    ))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let boundary = text.floor_char_boundary(max_bytes);
    format!("{}...", &text[..boundary])
}

fn initial_monotonic_seq() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    u64::try_from(nanos).unwrap_or(u64::MAX / 2)
}

fn next_seq(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::Relaxed).saturating_add(1)
}

fn request_id(source: &str, seq: u64) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("{source}:{millis}:{seq}")
}

fn enqueue_payload(tx: &mpsc::Sender<WorkerCommand>, payload: String) {
    if let Err(err) = tx.try_send(WorkerCommand::Send(payload)) {
        tracing::debug!(%err, "dropped herdr report because queue was full or closed");
    }
}

fn build_report_agent_payload(
    config: &HerdrConfig,
    seq: u64,
    state: HerdrAgentState,
    session_id: Option<&str>,
    message: Option<&str>,
) -> String {
    let mut params = serde_json::Map::new();
    params.insert("pane_id".to_owned(), Value::String(config.pane_id.clone()));
    params.insert("source".to_owned(), Value::String(config.source.clone()));
    params.insert("agent".to_owned(), Value::String(config.agent.clone()));
    params.insert("state".to_owned(), Value::String(state.as_str().to_owned()));
    params.insert("seq".to_owned(), json!(seq));

    if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
        params.insert("agent_session_id".to_owned(), Value::String(sid.to_owned()));
        params.insert("resume_argv".to_owned(), json!(build_resume_argv(sid)));
    }
    if let Some(msg) = message.map(str::trim).filter(|m| !m.is_empty()) {
        params.insert("message".to_owned(), Value::String(msg.to_owned()));
    }

    json!({
        "id": request_id(&config.source, seq),
        "method": "pane.report_agent",
        "params": params,
    })
    .to_string()
}

fn build_report_session_payload(
    config: &HerdrConfig,
    seq: u64,
    session_id: &str,
    start_source: Option<&str>,
) -> String {
    let sid = session_id.trim();
    let mut params = serde_json::Map::new();
    params.insert("pane_id".to_owned(), Value::String(config.pane_id.clone()));
    params.insert("source".to_owned(), Value::String(config.source.clone()));
    params.insert("agent".to_owned(), Value::String(config.agent.clone()));
    params.insert("seq".to_owned(), json!(seq));
    params.insert("agent_session_id".to_owned(), Value::String(sid.to_owned()));
    params.insert("resume_argv".to_owned(), json!(build_resume_argv(sid)));

    if let Some(src) = start_source.map(str::trim).filter(|s| !s.is_empty()) {
        params.insert(
            "session_start_source".to_owned(),
            Value::String(src.to_owned()),
        );
    }

    json!({
        "id": request_id(&config.source, seq),
        "method": "pane.report_agent_session",
        "params": params,
    })
    .to_string()
}

fn build_report_metadata_payload(
    config: &HerdrConfig,
    seq: u64,
    provider: &str,
    model: Option<&str>,
) -> String {
    let mut tokens: BTreeMap<&str, Value> = BTreeMap::new();
    tokens.insert("provider", Value::String(provider.to_owned()));
    match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => {
            tokens.insert("model", Value::String(m.to_owned()));
        }
        None => {
            tokens.insert("model", Value::Null);
        }
    }

    json!({
        "id": request_id(&config.source, seq),
        "method": "pane.report_metadata",
        "params": {
            "pane_id": config.pane_id,
            "source": config.source,
            "agent": config.agent,
            "applies_to_source": config.source,
            "display_agent": format!("{} ({provider})", config.agent),
            "tokens": tokens,
            "seq": seq,
        },
    })
    .to_string()
}

fn build_release_agent_payload(config: &HerdrConfig, seq: u64) -> String {
    json!({
        "id": request_id(&config.source, seq),
        "method": "pane.release_agent",
        "params": {
            "pane_id": config.pane_id,
            "source": config.source,
            "agent": config.agent,
            "seq": seq,
        },
    })
    .to_string()
}

async fn run_worker(
    socket_path: PathBuf,
    timeout: Duration,
    mut rx: mpsc::Receiver<WorkerCommand>,
) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            WorkerCommand::Send(payload) => {
                send_once(&socket_path, &payload, timeout).await;
            }
            WorkerCommand::Flush(done) => {
                let _ = done.send(());
            }
            WorkerCommand::Shutdown(done) => {
                let _ = done.send(());
                break;
            }
        }
    }
}

#[cfg(unix)]
async fn send_once(socket_path: &Path, payload: &str, timeout: Duration) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let result = tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(socket_path).await?;
        stream.write_all(payload.as_bytes()).await?;
        stream.write_all(b"\n").await?;
        stream.flush().await?;

        let mut buf = [0_u8; 1024];
        if let Ok(n) = stream.read(&mut buf).await
            && n > 0
            && let Ok(reply) = serde_json::from_slice::<Value>(&buf[..n])
            && let Some(err) = reply.get("error")
        {
            tracing::debug!(
                path = %socket_path.display(),
                error = %err,
                "herdr server returned error for pane report"
            );
        }
        Ok::<(), std::io::Error>(())
    })
    .await;

    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::debug!(
                path = %socket_path.display(),
                %err,
                "herdr socket report failed"
            );
        }
        Err(_) => {
            tracing::debug!(
                path = %socket_path.display(),
                timeout_ms = timeout.as_millis(),
                "herdr socket report timed out"
            );
        }
    }
}

#[cfg(not(unix))]
async fn send_once(_socket_path: &Path, _payload: &str, _timeout: Duration) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_from_env_lookup_requires_all_three_vars() {
        let complete = |k: &str| match k {
            HERDR_ENV_VAR => Some("1".to_owned()),
            HERDR_SOCKET_PATH_VAR => Some("/tmp/herdr.sock".to_owned()),
            HERDR_PANE_ID_VAR => Some("w1:p2".to_owned()),
            _ => None,
        };
        let cfg = HerdrConfig::from_env_lookup(complete).expect("should activate");
        assert_eq!(cfg.socket_path, PathBuf::from("/tmp/herdr.sock"));
        assert_eq!(cfg.pane_id, "w1:p2");
        assert_eq!(cfg.source, HERDR_SOURCE);
        assert_eq!(cfg.agent, HERDR_AGENT);

        // Missing or wrong HERDR_ENV disables integration
        assert!(
            HerdrConfig::from_env_lookup(|k| match k {
                HERDR_ENV_VAR => Some("0".to_owned()),
                HERDR_SOCKET_PATH_VAR => Some("/tmp/herdr.sock".to_owned()),
                HERDR_PANE_ID_VAR => Some("w1:p2".to_owned()),
                _ => None,
            })
            .is_none()
        );
        // Empty socket path disables integration
        assert!(
            HerdrConfig::from_env_lookup(|k| match k {
                HERDR_ENV_VAR => Some("1".to_owned()),
                HERDR_SOCKET_PATH_VAR => Some("   ".to_owned()),
                HERDR_PANE_ID_VAR => Some("w1:p2".to_owned()),
                _ => None,
            })
            .is_none()
        );
        // Missing pane ID disables integration
        assert!(
            HerdrConfig::from_env_lookup(|k| match k {
                HERDR_ENV_VAR => Some("1".to_owned()),
                HERDR_SOCKET_PATH_VAR => Some("/tmp/herdr.sock".to_owned()),
                _ => None,
            })
            .is_none()
        );
    }

    #[test]
    fn rate_limit_classification_ignores_allowed_statuses() {
        assert!(!is_blocking_rate_limit(&RateLimitInfo {
            status: "allowed".to_owned(),
            limit_type: None,
            resets_at: None,
            message: None,
        }));
        assert!(!is_blocking_rate_limit(&RateLimitInfo {
            status: "allowed_warning".to_owned(),
            limit_type: Some("five_hour".to_owned()),
            resets_at: None,
            message: None,
        }));
        assert!(is_blocking_rate_limit(&RateLimitInfo {
            status: "rejected".to_owned(),
            limit_type: Some("five_hour".to_owned()),
            resets_at: None,
            message: Some("try again later".to_owned()),
        }));
        assert!(is_rate_limit_error_message("HTTP 429 Too Many Requests"));
        assert!(is_rate_limit_error_message("Provider rate limit exceeded"));
        assert!(!is_rate_limit_error_message("syntax error in json"));
    }

    #[test]
    fn herdr_env_var_detection() {
        assert!(is_herdr_env_var("HERDR_ENV"));
        assert!(is_herdr_env_var("HERDR_SOCKET_PATH"));
        assert!(is_herdr_env_var("HERDR_PANE_ID"));
        assert!(is_herdr_env_var("HERDR_CUSTOM_FUTURE_VAR"));
        assert!(!is_herdr_env_var("PATH"));
        assert!(!is_herdr_env_var("UAGENT_CONFIG"));
    }

    #[cfg(unix)]
    fn short_test_socket_path(prefix: &str) -> PathBuf {
        let short = uuid::Uuid::new_v4().simple().to_string();
        PathBuf::from("/tmp").join(format!("{prefix}-{}.sock", &short[..8]))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_unix_socket_receives_exact_json_rpc_payloads_in_order() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let sock_path = short_test_socket_path("ua-h");
        let listener = UnixListener::bind(&sock_path).expect("bind mock unix socket");

        let server = tokio::spawn(async move {
            let mut received = Vec::new();
            for _ in 0..6 {
                let (stream, _) = listener.accept().await.expect("accept");
                let (reader, mut writer) = stream.into_split();
                let mut line = String::new();
                let mut buf = BufReader::new(reader);
                buf.read_line(&mut line).await.expect("read line");
                let val: Value = serde_json::from_str(line.trim()).expect("valid json");
                let id = val["id"].as_str().unwrap_or("").to_owned();
                let resp = json!({ "id": id, "result": { "type": "ok" } });
                writer
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .expect("write response");
                received.push(val);
            }
            received
        });

        let reporter = HerdrReporter::from_config(HerdrConfig::new(&sock_path, "w2:p5"));
        assert!(reporter.is_active());

        reporter.report_state(HerdrAgentState::Idle, Some("sess-1"), None);
        reporter.report_session("sess-1", Some("startup"));
        reporter.report_metadata("pi", Some("claude-sonnet"));
        reporter.report_state(HerdrAgentState::Working, Some("sess-1"), None);
        reporter.report_state(
            HerdrAgentState::Blocked,
            Some("sess-1"),
            Some("Approval required: bash"),
        );
        reporter.release_and_shutdown().await;

        let msgs = server.await.expect("server join");
        assert_eq!(msgs.len(), 6);

        // Verify strictly increasing seq across every message.
        let seqs: Vec<u64> = msgs
            .iter()
            .map(|m| m["params"]["seq"].as_u64().expect("uint seq"))
            .collect();
        for pair in seqs.windows(2) {
            assert!(pair[0] < pair[1], "seq must strictly increase: {seqs:?}");
        }

        // 0: initial idle
        assert_eq!(msgs[0]["method"], "pane.report_agent");
        assert_eq!(msgs[0]["params"]["pane_id"], "w2:p5");
        assert_eq!(msgs[0]["params"]["source"], HERDR_SOURCE);
        assert_eq!(msgs[0]["params"]["agent"], HERDR_AGENT);
        assert_eq!(msgs[0]["params"]["state"], "idle");
        assert_eq!(msgs[0]["params"]["agent_session_id"], "sess-1");
        assert_eq!(
            msgs[0]["params"]["resume_argv"],
            json!(["uagent", "--resume", "sess-1"])
        );

        // 1: report_agent_session
        assert_eq!(msgs[1]["method"], "pane.report_agent_session");
        assert_eq!(msgs[1]["params"]["agent_session_id"], "sess-1");
        assert_eq!(msgs[1]["params"]["session_start_source"], "startup");
        assert_eq!(
            msgs[1]["params"]["resume_argv"],
            json!(["uagent", "--resume", "sess-1"])
        );

        // 2: report_metadata
        assert_eq!(msgs[2]["method"], "pane.report_metadata");
        assert_eq!(msgs[2]["params"]["display_agent"], "uagent (pi)");
        assert_eq!(msgs[2]["params"]["tokens"]["provider"], "pi");
        assert_eq!(msgs[2]["params"]["tokens"]["model"], "claude-sonnet");

        // 3: working
        assert_eq!(msgs[3]["method"], "pane.report_agent");
        assert_eq!(msgs[3]["params"]["state"], "working");

        // 4: blocked with message
        assert_eq!(msgs[4]["method"], "pane.report_agent");
        assert_eq!(msgs[4]["params"]["state"], "blocked");
        assert_eq!(msgs[4]["params"]["message"], "Approval required: bash");

        // 5: release_agent
        assert_eq!(msgs[5]["method"], "pane.release_agent");
        assert_eq!(msgs[5]["params"]["pane_id"], "w2:p5");
        assert_eq!(msgs[5]["params"]["source"], HERDR_SOURCE);
        assert_eq!(msgs[5]["params"]["agent"], HERDR_AGENT);

        let _ = std::fs::remove_file(&sock_path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_and_stalled_sockets_never_hang() {
        use tokio::net::UnixListener;

        // 1. Non-existent socket path
        let missing_path = short_test_socket_path("ua-m");
        let reporter = HerdrReporter::from_config(
            HerdrConfig::new(&missing_path, "w1:p1").with_timeout(Duration::from_millis(80)),
        );
        reporter.report_state(HerdrAgentState::Working, Some("s1"), None);
        reporter.release_and_shutdown().await;

        // 2. Stalled socket that accepts connections but never replies or closes
        let stalled_path = short_test_socket_path("ua-s");
        let listener = UnixListener::bind(&stalled_path).expect("bind stalled socket");
        let stall_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let start = std::time::Instant::now();
        let reporter = HerdrReporter::from_config(
            HerdrConfig::new(&stalled_path, "w1:p1").with_timeout(Duration::from_millis(60)),
        );
        reporter.report_state(HerdrAgentState::Working, Some("s1"), None);
        // Synchronous call returns immediately (non-blocking)
        assert!(start.elapsed() < Duration::from_millis(50));
        reporter.flush().await;
        // Worker timed out promptly instead of hanging forever
        assert!(start.elapsed() < Duration::from_millis(600));

        stall_task.abort();
        let _ = std::fs::remove_file(&stalled_path);
    }

    #[tokio::test]
    async fn noop_reporter_is_safe_and_inactive() {
        let reporter = HerdrReporter::noop();
        assert!(!reporter.is_active());
        assert!(reporter.config().is_none());
        reporter.report_state(HerdrAgentState::Working, Some("s1"), None);
        reporter.report_session("s1", Some("startup"));
        reporter.report_metadata("pi", None);
        reporter.release();
        reporter.flush().await;
        reporter.release_and_shutdown().await;
    }
}
