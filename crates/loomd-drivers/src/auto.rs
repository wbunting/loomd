//! A logical session with one concrete child at a time. Only this task consumes
//! child events; failed attempts never complete the caller's turn.
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use loomd_core::{
    ApprovalDecision, ApprovalMode, Config, CoreError, DriverCapabilities, DriverFactory,
    DriverSession, ModelInfo, Result, RuntimeEvent, SessionStartOptions, SlashCommandInfo,
    StopReason, ThinkingLevel, UiDialogResponse,
};
use loomd_pi_compat::PiCompatRegistry;
use tokio::sync::{mpsc, oneshot, watch};

type CloseReply = oneshot::Sender<std::result::Result<(), String>>;

type Child = Arc<dyn DriverSession>;
type Events = mpsc::UnboundedReceiver<RuntimeEvent>;
// Retirement drops the event stream immediately; only the driver survives a close retry.
type RankedChild = (Child, Option<Events>);
/// A subscription belongs to the ranked session, not to its current child.
struct Active {
    child: RwLock<Option<Child>>,
    changes: watch::Sender<u64>,
    forwarder: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}
impl Active {
    fn replace(&self, child: Option<Child>) {
        let mut task = self.forwarder.lock().unwrap();
        if let Some(old) = task.take() {
            old.abort();
        }
        let changes = child.as_ref().and_then(|c| c.config_option_changes());
        *self.child.write().unwrap() = child;
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
        if let Some(mut rx) = changes {
            let tx = self.changes.clone();
            *task = Some(tokio::spawn(async move {
                while rx.changed().await.is_ok() {
                    tx.send_modify(|n| *n = n.wrapping_add(1));
                }
            }));
        }
    }
}

fn writable_option(option: &serde_json::Value) -> bool {
    option["id"]
        .as_str()
        .is_some_and(|id| !matches!(id, "model" | "approval" | "provider"))
        && option["category"] != "model"
}

fn error(message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        provider: "auto".into(),
        message: message.into(),
    }
}

fn unavailable(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    loomd_core::herdr::is_rate_limit_error_message(&lower)
        || [
            "quota reached",
            "quota exhausted",
            "usage limit",
            "resource_exhausted",
            "overloaded",
            "service unavailable",
            "temporarily unavailable",
            "connection refused",
            "connection reset",
            "closed stdout",
            "process exited",
            "502 bad gateway",
            "503",
            "504 gateway",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

fn antigravity_quota_banner(text: &str) -> Option<&str> {
    let line = text.trim_end().rsplit('\n').next()?.trim();
    let reset = line.strip_prefix("⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in ")?.strip_suffix('.')?;
    (!reset.is_empty()
        && reset
            .bytes()
            .all(|b| b.is_ascii_digit() || b"dhms ".contains(&b)))
    .then_some(line)
}

/// Keep the freshest context, without splitting a UTF-8 character or growing
/// memory with every streamed chunk for the lifetime of the session.
fn append_tail(buf: &mut String, text: &str) {
    buf.push_str(text);
    if buf.len() > 16_000 {
        buf.drain(..buf.ceil_char_boundary(buf.len() - 16_000));
    }
}

struct Chain {
    config: Config,
    factory: Arc<dyn DriverFactory>,
    compat: PiCompatRegistry,
    opts: SessionStartOptions,
    approval_mode: Arc<RwLock<ApprovalMode>>,
    index: usize,
    tx: mpsc::UnboundedSender<RuntimeEvent>,
}

impl Chain {
    fn notice(&self, message: String) {
        let _ = self.tx.send(RuntimeEvent::Notice {
            level: "info".into(),
            message,
        });
    }
    async fn open(&mut self) -> Result<(Child, Events)> {
        let mut last = "no candidates left; start a new session to retry".to_owned();
        while let Some(entry) = self.config.defaults.ranking.get(self.index) {
            let cfg = self.config.provider(&entry.provider)?;
            let mut opts = self.opts.clone();
            opts.approval = *self.approval_mode.read().unwrap();
            opts.provider_name.clone_from(&entry.provider);
            opts.model = entry.model.clone().or_else(|| cfg.model.clone());
            opts.resume_native_id = None;
            opts.require_model = true;
            opts.pin_model = opts.model.is_some();
            opts.emit_unsolicited_events = false;
            opts.effort.clone_from(&entry.effort);
            if let Some(level) = entry
                .effort
                .as_deref()
                .and_then(|e| e.parse::<ThinkingLevel>().ok())
            {
                opts.thinking_level = Some(level);
            }
            // Auto sessions can change harnesses mid-turn. Keep portable declarative
            // resources, but don't start a frontend-bound JS sidecar for a transient child.
            self.compat
                .prepare_session(&self.config.pi_compat, cfg.driver, &mut opts)
                .await;
            let label = format!(
                "{}{}{}",
                entry.provider,
                opts.model
                    .as_ref()
                    .map_or(String::new(), |m| format!(" ({m})")),
                entry
                    .effort
                    .as_ref()
                    .map_or(String::new(), |e| format!(" [{e}]"))
            );
            match tokio::time::timeout(
                Duration::from_secs(45),
                self.factory.start(&entry.provider, cfg, opts),
            )
            .await
            {
                Ok(Ok(pair)) => {
                    self.notice(format!("Auto selected {label}"));
                    return Ok(pair);
                }
                Ok(Err(err)) => last = format!("{label}: {err}"),
                Err(_) => last = format!("{label}: startup timed out"),
            }
            self.notice(format!("Auto skipped {last}"));
            self.index += 1;
        }
        Err(error(format!("auto ranking exhausted: {last}")))
    }
}

struct AutoSession {
    local_approval_revision: AtomicU64,
    active: Arc<Active>,
    approval_mode: Arc<RwLock<ApprovalMode>>,
    busy: Arc<AtomicBool>,
    prompts: mpsc::UnboundedSender<String>,
    cancel: watch::Sender<u64>,
    close: mpsc::UnboundedSender<CloseReply>,
    stopped: Arc<AtomicBool>,
}

type ApprovalWrite = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
impl AutoSession {
    fn stage_approval(&self, mode: ApprovalMode) -> (u64, Result<(Child, ApprovalWrite)>) {
        let active = self.active.child.read().unwrap();
        let _policy = self.approval_mode.read().unwrap();
        let revision = self.local_approval_revision.load(Ordering::Relaxed);
        let staged = active
            .as_ref()
            .map(|child| (child.clone(), child.clone().prepare_approval_write(mode)))
            .ok_or_else(|| error("no active provider"));
        (revision, staged)
    }
    async fn finish_approval(
        &self,
        mode: ApprovalMode,
        revision: u64,
        (child, write): (Child, ApprovalWrite),
    ) -> Result<()> {
        write.await?;
        // Commit before retirement (so the replacement inherits this policy),
        // or reject the write. Never update the chain on a retired child's word.
        let active = self.active.child.read().unwrap();
        if !active
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&child, current))
        {
            return Err(error("ranked approval target changed"));
        }
        let mut policy = self.approval_mode.write().unwrap();
        if self.local_approval_revision.load(Ordering::Relaxed) != revision {
            return Err(error("approval write superseded"));
        }
        *policy = mode;
        Ok(())
    }
    fn child(&self) -> Result<Child> {
        self.active
            .child
            .read()
            .unwrap()
            .clone()
            .ok_or_else(|| error("no active provider"))
    }
}

#[async_trait]
impl DriverSession for AutoSession {
    fn provider_name(&self) -> &'static str {
        "auto"
    }
    fn native_session_id(&self) -> Option<String> {
        None
    }
    fn current_model(&self) -> Option<String> {
        self.child().ok().map(|c| {
            c.current_model().map_or_else(
                || c.provider_name().into(),
                |m| format!("{}:{m}", c.provider_name()),
            )
        })
    }
    fn capabilities(&self) -> DriverCapabilities {
        if let Ok(child) = self.child() {
            let mut caps = child.capabilities();
            caps.supports_streaming = true;
            caps.supports_approvals = true;
            caps.supports_cancel = true;
            caps.supports_model_switch = false;
            return caps;
        }
        DriverCapabilities {
            supports_streaming: true,
            supports_approvals: true,
            supports_cancel: true,
            ..Default::default()
        }
    }
    async fn send_prompt(&self, prompt: &str) -> Result<()> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(error("turn already running"));
        }
        self.prompts.send(prompt.into()).map_err(|_| {
            self.busy.store(false, Ordering::SeqCst);
            error("ranked session is closing")
        })
    }
    async fn interrupt(&self) -> Result<()> {
        if self.busy.load(Ordering::SeqCst) {
            self.cancel
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        Ok(())
    }
    async fn respond_approval(&self, id: &str, decision: ApprovalDecision) -> Result<()> {
        self.child()?.respond_approval(id, decision).await
    }
    async fn respond_ui_dialog(&self, id: &str, response: UiDialogResponse) -> Result<()> {
        self.child()?.respond_ui_dialog(id, response).await
    }
    async fn list_commands(&self) -> Result<Vec<SlashCommandInfo>> {
        self.child()?.list_commands().await
    }
    fn set_local_approval(&self, mode: ApprovalMode) -> bool {
        let child = self.active.child.read().unwrap();
        if child.as_ref().is_some_and(|c| c.set_local_approval(mode)) {
            let mut policy = self.approval_mode.write().unwrap();
            self.local_approval_revision.fetch_add(1, Ordering::Relaxed);
            *policy = mode;
            true
        } else {
            false
        }
    }
    fn prepare_approval_write(
        self: Arc<Self>,
        mode: ApprovalMode,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>> {
        let (revision, write) = self.stage_approval(mode);
        Box::pin(async move { self.finish_approval(mode, revision, write?).await })
    }
    async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
        let (revision, write) = self.stage_approval(mode);
        self.finish_approval(mode, revision, write?).await
    }
    async fn set_model(&self, _: &str) -> Result<()> {
        Err(error("auto models are selected by defaults.ranking"))
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        self.child()?.list_models().await
    }
    fn config_option_changes(&self) -> Option<watch::Receiver<u64>> {
        Some(self.active.changes.subscribe())
    }
    async fn config_options(&self) -> Result<Vec<serde_json::Value>> {
        let child = self.active.child.read().unwrap().clone();
        let Some(child) = child else {
            return Ok(Vec::new());
        };
        Ok(child
            .config_options()
            .await?
            .into_iter()
            .filter(writable_option)
            .collect())
    }
    async fn live_config_options(&self) -> Result<Vec<serde_json::Value>> {
        let child = self.active.child.read().unwrap().clone();
        let Some(child) = child else {
            return Ok(Vec::new());
        };
        Ok(child
            .live_config_options()
            .await?
            .into_iter()
            .filter(writable_option)
            .collect())
    }
    async fn prepare_option_target(&self, id: &str) -> Result<Option<Child>> {
        let child = self.child()?;
        if !child
            .config_options_for_write()
            .await?
            .iter()
            .any(|opt| opt["id"] == id && writable_option(opt))
        {
            return Err(error(format!("not a writable ranked option: {id}")));
        }
        Ok(Some(child))
    }
    async fn set_prepared_option(
        &self,
        target: Option<Child>,
        id: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        let current = self.child()?;
        if !target.is_some_and(|child| Arc::ptr_eq(&child, &current)) {
            return Err(error("ranked option target changed"));
        }
        current.set_config_option(id, value).await
    }
    async fn set_config_option(&self, id: &str, value: &serde_json::Value) -> Result<()> {
        self.set_prepared_option(self.prepare_option_target(id).await?, id, value)
            .await
    }
    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        self.child().ok().and_then(|c| c.current_thinking_level())
    }
    async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
        self.child()?.set_thinking_level(level).await
    }
    async fn available_thinking_levels(&self) -> Result<Vec<ThinkingLevel>> {
        self.child()?.available_thinking_levels().await
    }
    async fn steer(&self, prompt: &str) -> Result<()> {
        self.child()?.steer(prompt).await
    }
    async fn follow_up(&self, prompt: &str) -> Result<()> {
        self.child()?.follow_up(prompt).await
    }
    async fn clear_queued_messages(&self) -> Result<Vec<String>> {
        self.child()?.clear_queued_messages().await
    }
    async fn compact(&self, instructions: Option<&str>) -> Result<Option<String>> {
        self.child()?.compact(instructions).await
    }
    async fn set_session_name(&self, name: &str) -> Result<()> {
        self.child()?.set_session_name(name).await
    }
    async fn close(&self) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        if self.close.send(tx).is_ok()
            && let Ok(result) = rx.await
        {
            return result.map_err(error);
        }
        if self.stopped.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(error("ranked worker exited without confirming shutdown"))
        }
    }
}

pub(crate) async fn start(
    config: &Config,
    factory: Arc<dyn DriverFactory>,
    compat: &PiCompatRegistry,
    opts: SessionStartOptions,
) -> Result<(Child, Events)> {
    if config.defaults.ranking.is_empty() {
        return Err(error("auto requires a nonempty defaults.ranking"));
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let mut config = config.clone();
    config.pi_compat.ts_bridge = loomd_core::TsBridgeMode::Off;
    let approval_mode = Arc::new(RwLock::new(opts.approval));
    let mut chain = Chain {
        approval_mode: approval_mode.clone(),
        config,
        factory,
        compat: compat.clone(),
        opts,
        index: 0,
        tx,
    };
    let initial = chain.open().await?;
    let active = Arc::new(Active {
        child: RwLock::new(None),
        changes: watch::channel(0).0,
        forwarder: Default::default(),
    });
    active.replace(Some(initial.0.clone()));
    let busy = Arc::new(AtomicBool::new(false));
    let (prompts, mut requests) = mpsc::unbounded_channel::<String>();
    let (cancel, mut cancelled) = watch::channel(0);
    let (close, mut closing) = mpsc::unbounded_channel::<CloseReply>();
    let stopped = Arc::new(AtomicBool::new(false));
    let session = AutoSession {
        local_approval_revision: AtomicU64::new(0),
        active: active.clone(),
        approval_mode,
        busy: busy.clone(),
        prompts,
        cancel,
        close,
        stopped: stopped.clone(),
    };
    tokio::spawn(async move {
        let mut child = Some((initial.0, Some(initial.1)));
        let mut history = String::new();
        let mut reply = loop {
            let prompt = tokio::select! { biased; req = closing.recv() => break req, p = requests.recv() => match p {Some(p)=>p,None=>break None} };
            // A new user turn can retry a previously exhausted ranking, but a
            // single prompt never wraps around to an already-failed candidate.
            if chain.index >= chain.config.defaults.ranking.len() {
                chain.index = 0;
            }
            let mut work = String::new();
            let outcome = tokio::select! { biased;
                req = closing.recv() => break req,
                _ = cancelled.changed() => Ok((StopReason::Cancelled,None)),
                res = run_turn(&mut chain, &active, &mut child, &history, &prompt, &mut work) => res,
            };
            let (mut reason, usage) = outcome.unwrap_or_else(|e| {
                let _ = chain.tx.send(RuntimeEvent::Error {
                    message: e.to_string(),
                    fatal: true,
                });
                (StopReason::Error, None)
            });
            if reason == StopReason::Cancelled
                && let Err(err) = retire(&active, &mut child).await
            {
                let _ = chain.tx.send(RuntimeEvent::Error {
                    message: err.to_string(),
                    fatal: true,
                });
                reason = StopReason::Error;
            }
            append_tail(&mut history, "\nUser: ");
            append_tail(&mut history, &prompt);
            append_tail(&mut history, "\nAssistant: ");
            append_tail(&mut history, &work);
            cancelled.borrow_and_update();
            let retiring = child.as_ref().is_some_and(|(_, events)| events.is_none());
            if retiring {
                requests.close();
            }
            busy.store(false, Ordering::SeqCst);
            let _ = chain.tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: reason,
                usage,
            });
            if retiring {
                break closing.recv().await;
            }
        };
        // An abandoned turn may still emit events. Keep the child owned solely
        // for cleanup; never consume its stream on behalf of another prompt.
        requests.close();
        if busy.swap(false, Ordering::SeqCst) {
            let _ = chain.tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                usage: None,
            });
        }
        loop {
            let result = retire(&active, &mut child).await.map_err(|e| e.to_string());
            let success = result.is_ok();
            if success {
                stopped.store(true, Ordering::Release);
            }
            if let Some(tx) = reply.take() {
                let _ = tx.send(result);
            }
            if success {
                break;
            }
            reply = closing.recv().await;
            if reply.is_none() {
                break;
            }
        }
    });
    Ok((Arc::new(session), rx))
}

async fn retire(active: &Active, child: &mut Option<RankedChild>) -> Result<()> {
    if let Some((driver, events)) = child.as_mut() {
        if events.is_some() {
            // Keep a private handle for cleanup, but no longer delegate calls to it.
            active.replace(None);
            drop(events.take());
        }
        driver.close().await?;
        *child = None;
    }
    Ok(())
}

type Outcome = (StopReason, Option<loomd_core::UsageStats>);
async fn run_turn(
    chain: &mut Chain,
    active: &Active,
    child: &mut Option<RankedChild>,
    history: &str,
    prompt: &str,
    work: &mut String,
) -> Result<Outcome> {
    loop {
        let body = if child.is_none() {
            let pair = chain.open().await?;
            active.replace(Some(pair.0.clone()));
            *child = Some((pair.0, Some(pair.1)));
            format!(
                "<loomd_handoff>\nPrior conversation:\n{history}\nPartial work on the current request:\n{work}\n</loomd_handoff>\nContinue the request below. Verify the workspace and tool effects before acting; do not repeat completed actions.\n\n{prompt}"
            )
        } else {
            prompt.to_owned()
        };
        let (driver, events) = child.as_mut().unwrap();
        let events = events
            .as_mut()
            .ok_or_else(|| error("ranked child is retiring"))?;
        let provider = driver.provider_name().to_owned();
        // Antigravity ACP can deliver the quota rejection as an ordinary
        // message chunk followed by a *successful* end_turn (no RPC error).
        // Match only the standalone vendor banner at the end of the stream,
        // never arbitrary assistant prose mentioning quota.
        let mut text_tail = String::new();
        let mut pre_events = std::collections::VecDeque::new();
        let send_result = {
            let send_fut = driver.send_prompt(&body);
            tokio::pin!(send_fut);
            let mut events_open = true;
            loop {
                tokio::select! {
                    biased;
                    res = &mut send_fut => break res,
                    maybe_evt = events.recv(), if events_open => match maybe_evt {
                        Some(evt @ (RuntimeEvent::ApprovalRequested(_) | RuntimeEvent::UiDialogRequested(_))) => {
                            let _ = chain.tx.send(evt);
                        }
                        Some(evt) => pre_events.push_back(evt),
                        None => events_open = false,
                    }
                }
            }
        };
        let failure = match send_result {
            Err(e)
                if matches!(e, CoreError::ProcessExited { .. }) || unavailable(&e.to_string()) =>
            {
                e.to_string()
            }
            Err(e) => return Err(e),
            Ok(()) => loop {
                let next_event = match pre_events.pop_front() {
                    Some(evt) => Some(evt),
                    None => events.recv().await,
                };
                let Some(event) = next_event else {
                    break "provider closed its event stream".into();
                };
                match &event {
                    RuntimeEvent::TurnCompleted { stop_reason, usage } => {
                        if matches!(stop_reason, StopReason::EndTurn | StopReason::Error)
                            && chain.config.provider(&provider)?.driver
                                == loomd_core::DriverKind::Acp
                            && let Some(banner) = antigravity_quota_banner(&text_tail)
                        {
                            break banner.to_owned();
                        }
                        return Ok((stop_reason.clone(), usage.clone()));
                    }
                    RuntimeEvent::Error { message, fatal } if *fatal || unavailable(message) => {
                        break message.clone();
                    }
                    RuntimeEvent::RateLimit(info)
                        if matches!(
                            info.status.to_ascii_lowercase().as_str(),
                            "rejected" | "blocked" | "exceeded" | "exhausted" | "rate_limited"
                        ) =>
                    {
                        break format!("rate limit: {}", info.status);
                    }
                    RuntimeEvent::TextDelta { text } => {
                        append_tail(&mut text_tail, text);
                        append_tail(work, text);
                    }
                    RuntimeEvent::ToolCall {
                        id,
                        title,
                        status,
                        input,
                        output,
                        ..
                    } => append_tail(
                        work,
                        &format!(
                            "\n[tool {id}: {title} {status:?}] {} {}\n",
                            input.as_ref().map(ToString::to_string).unwrap_or_default(),
                            output.as_deref().unwrap_or_default()
                        ),
                    ),
                    RuntimeEvent::SessionStarted { .. } => {
                        let model = driver
                            .current_model()
                            .map_or_else(|| provider.clone(), |m| format!("{provider}:{m}"));
                        let _ = chain.tx.send(RuntimeEvent::SessionStarted {
                            provider: provider.clone(),
                            native_session_id: None,
                            model: Some(model),
                        });
                        continue;
                    }
                    _ => (),
                }
                let _ = chain.tx.send(event);
            },
        };
        retire(active, child).await?;
        chain.index += 1;
        if chain.index == chain.config.defaults.ranking.len() {
            return Err(error(format!(
                "auto ranking exhausted after {provider}: {failure}"
            )));
        }
        chain.notice(format!("Auto handoff from {provider}: {failure}"));
    }
}
