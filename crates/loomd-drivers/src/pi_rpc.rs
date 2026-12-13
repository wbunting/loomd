use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use loomd_core::driver::PromptDispatch;
use loomd_core::{
    ApprovalDecision, ApprovalMode, ApprovalOption, ApprovalOptionKind, ApprovalRequest, CoreError,
    DriverCapabilities, DriverSession, ModelInfo, ProviderConfig, ProviderDriver, Result,
    RuntimeEvent, SessionStartOptions, SlashCommandInfo, StopReason, ThinkingLevel, ToolCallStatus,
    UiDialogKind, UiDialogRequest, UiDialogResponse, UiWidgetPlacement, UsageStats,
};
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::process::Child;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot, watch};

use crate::process::{shutdown_child, spawn_line_process};

#[derive(Clone, Copy, Eq, PartialEq)]
enum PiRpcKind {
    Other,
    Prompt,
    GetState,
}

struct PendingPiRpc {
    kind: PiRpcKind,
    reply: oneshot::Sender<std::result::Result<Value, String>>,
}

type PiPendingMap = Arc<Mutex<Option<HashMap<String, PendingPiRpc>>>>;

struct PreResponseCompletion {
    stop_reason: StopReason,
    error_message: Option<String>,
    usage: Option<UsageStats>,
    already_emitted: bool,
    from_settled: bool,
}

enum PromptPhase {
    Idle,
    Pending {
        had_active_run: bool,
        saw_agent_start: bool,
        /// Events observed while a prior run was active before acceptance resolved.
        /// Flushed if the prompt was accepted with `disposition == "queued"`, dropped otherwise.
        queued_buffered_events: Vec<RuntimeEvent>,
        /// Settlement observed while `had_active_run` was still true. If the prompt is
        /// accepted with `disposition == "queued"`, this settlement spans the queued prompt too.
        prior_run_settled: Option<PreResponseCompletion>,
        /// Events observed after Pi was idle (or after `saw_agent_start`) before the prompt response.
        buffered_events: Vec<RuntimeEvent>,
        /// Completion observed for the newly started prompt before its response arrived.
        completed_before_response: Option<PreResponseCompletion>,
    },
    Active,
}

fn emit_or_buffer(
    prompt_phase: &std::sync::Mutex<PromptPhase>,
    emit_unsolicited: bool,
    events_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    evt: RuntimeEvent,
) {
    let mut phase = prompt_phase.lock().unwrap();
    if emit_unsolicited || matches!(*phase, PromptPhase::Active) {
        let _ = events_tx.send(evt);
    } else if let PromptPhase::Pending {
        had_active_run,
        saw_agent_start,
        queued_buffered_events,
        buffered_events,
        ..
    } = &mut *phase
    {
        if !*had_active_run || *saw_agent_start {
            buffered_events.push(evt);
        } else {
            queued_buffered_events.push(evt);
        }
    }
}

fn should_forward_extension_ui(
    prompt_phase: &std::sync::Mutex<PromptPhase>,
    emit_unsolicited: bool,
) -> bool {
    if emit_unsolicited {
        return true;
    }
    let phase = prompt_phase.lock().unwrap();
    matches!(
        *phase,
        PromptPhase::Active
            | PromptPhase::Pending {
                had_active_run: false,
                ..
            }
            | PromptPhase::Pending {
                saw_agent_start: true,
                ..
            }
    )
}

fn is_pi_already_processing_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("already processing") && lower.contains("streamingbehavior")
}

fn is_pi_compacting_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("compaction is in progress")
        || lower.contains("while compaction")
        || lower.contains("while compacting")
}

/// Native Pi Coding Agent JSONL RPC driver (`pi --mode rpc`).
#[derive(Debug, Default)]
pub struct PiRpcDriver;

struct PendingDispatchGuard {
    counter: Arc<AtomicUsize>,
}

impl PendingDispatchGuard {
    fn new(prompt_phase: &std::sync::Mutex<PromptPhase>, counter: Arc<AtomicUsize>) -> Self {
        let _phase = prompt_phase.lock().unwrap();
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for PendingDispatchGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct PiRpcSession {
    provider_name: String,
    approval_mode: Arc<std::sync::RwLock<ApprovalMode>>,
    session_id: RwLock<Option<String>>,
    current_model: RwLock<Option<String>>,
    thinking_level: RwLock<Option<ThinkingLevel>>,
    context_window: Arc<RwLock<Option<u64>>>,
    emit_unsolicited_events: bool,
    events_tx: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<RuntimeEvent>>>>,
    run_active: Arc<AtomicBool>,
    run_state_tx: watch::Sender<bool>,
    compacting: Arc<AtomicBool>,
    compacting_state_tx: watch::Sender<bool>,
    uses_agent_settled: Arc<AtomicBool>,
    prompt_phase: Arc<std::sync::Mutex<PromptPhase>>,
    pending_dispatches: Arc<AtomicUsize>,
    prompt_epoch: watch::Sender<u64>,
    next_id: AtomicU64,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending_rpc: PiPendingMap,
    child: Arc<Mutex<Child>>,
}

impl PiRpcSession {
    async fn rpc_command(&self, mut cmd: Value) -> Result<Value> {
        let kind = match cmd.get("type").and_then(Value::as_str) {
            Some("prompt") => PiRpcKind::Prompt,
            Some("get_state") => PiRpcKind::GetState,
            _ => PiRpcKind::Other,
        };
        let id = format!("pi-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        if let Some(obj) = cmd.as_object_mut() {
            obj.insert("id".to_owned(), Value::String(id.clone()));
        }
        let (tx, rx) = oneshot::channel();
        self.pending_rpc
            .lock()
            .await
            .as_mut()
            .ok_or_else(|| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdout closed".into(),
            })?
            .insert(id, PendingPiRpc { kind, reply: tx });

        self.stdin_tx
            .send(cmd.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })?;

        let result = rx.await.map_err(|_| CoreError::ProcessExited {
            provider: self.provider_name.clone(),
            detail: "pi process exited before RPC response".to_owned(),
        })?;
        result.map_err(|message| CoreError::Protocol {
            provider: self.provider_name.clone(),
            message,
        })
    }

    async fn query_provider_busy(&self) -> bool {
        let Ok(state) = self.rpc_command(json!({ "type": "get_state" })).await else {
            return false;
        };
        state.get("isStreaming").and_then(Value::as_bool) == Some(true)
            || state.get("isCompacting").and_then(Value::as_bool) == Some(true)
    }

    async fn dispatch_registered_with_guard(
        &self,
        prompt: &str,
        registration: Option<watch::Receiver<u64>>,
        _guard: PendingDispatchGuard,
    ) -> Result<PromptDispatch> {
        let mut cancelled = registration.unwrap_or_else(|| self.prompt_epoch.subscribe());
        if cancelled.has_changed().unwrap_or(true) {
            return Ok(PromptDispatch::CancelledBeforeSend);
        }
        let epoch = *cancelled.borrow();

        let mut force_follow_up = false;
        let mut run_state_rx = self.run_state_tx.subscribe();
        let mut compacting_state_rx = self.compacting_state_tx.subscribe();

        for _ in 0..8 {
            if *self.prompt_epoch.borrow() != epoch {
                return Ok(PromptDispatch::CancelledBeforeSend);
            }

            if self.compacting.load(Ordering::Acquire) {
                let wait_compaction =
                    compacting_state_rx.wait_for(|is_compacting| !*is_compacting);
                tokio::select! {
                    biased;
                    _ = cancelled.changed() => return Ok(PromptDispatch::CancelledBeforeSend),
                    res = wait_compaction => {
                        if res.is_err() {
                            return Err(CoreError::ProcessExited {
                                provider: self.provider_name.clone(),
                                detail: "pi process exited while waiting for compaction".into(),
                            });
                        }
                    }
                }
                continue;
            }

            // Take a single snapshot of busy state and settlement support so an
            // unconfirmed/legacy session never queues `followUp` onto a background run
            // that started between separate atomic loads.
            let active = self.run_active.load(Ordering::Acquire);
            let settled_supported = self.uses_agent_settled.load(Ordering::Acquire);

            if active && !settled_supported {
                force_follow_up = false;
                let wait_idle = run_state_rx.wait_for(|is_active| !*is_active);
                tokio::select! {
                    biased;
                    _ = cancelled.changed() => return Ok(PromptDispatch::CancelledBeforeSend),
                    res = wait_idle => {
                        if res.is_err() {
                            return Err(CoreError::ProcessExited {
                                provider: self.provider_name.clone(),
                                detail: "pi process exited while waiting for idle".into(),
                            });
                        }
                    }
                }
                continue;
            }

            let id = format!("pi-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
            let mut need_idle_wait = false;
            let (tx, rx) = oneshot::channel();
            {
                let mut table = tokio::select! {
                    biased;
                    _ = cancelled.changed() => return Ok(PromptDispatch::CancelledBeforeSend),
                    guard = self.pending_rpc.lock() => guard,
                };
                // Hold the epoch read guard and `prompt_phase` mutex across final
                // busy/epoch validation, phase/RPC registration, and stdin enqueue so
                // cancellation/interrupt and reader completion/idle transitions are
                // strictly ordered with prompt registration.
                let generation = self.prompt_epoch.borrow();
                if *generation != epoch {
                    return Ok(PromptDispatch::CancelledBeforeSend);
                }
                let mut phase = self.prompt_phase.lock().unwrap();
                let currently_compacting = self.compacting.load(Ordering::Acquire);
                let currently_active = self.run_active.load(Ordering::Acquire);
                let currently_settled = self.uses_agent_settled.load(Ordering::Acquire);
                if currently_compacting || (currently_active && !currently_settled) {
                    need_idle_wait = true;
                } else {
                    let pending = table.as_mut().ok_or_else(|| CoreError::ProcessExited {
                        provider: self.provider_name.clone(),
                        detail: "stdout closed".into(),
                    })?;
                    let had_active_run = currently_active && currently_settled;
                    let mut cmd = json!({
                        "id": id,
                        "type": "prompt",
                        "message": prompt
                    });
                    if force_follow_up || had_active_run {
                        cmd["streamingBehavior"] = Value::String("followUp".to_owned());
                    }
                    *phase = PromptPhase::Pending {
                        had_active_run,
                        saw_agent_start: false,
                        queued_buffered_events: Vec::new(),
                        prior_run_settled: None,
                        buffered_events: Vec::new(),
                        completed_before_response: None,
                    };
                    pending.insert(
                        id.clone(),
                        PendingPiRpc {
                            kind: PiRpcKind::Prompt,
                            reply: tx,
                        },
                    );
                    if self.stdin_tx.send(cmd.to_string()).is_err() {
                        pending.remove(&id);
                        if matches!(*phase, PromptPhase::Pending { .. }) {
                            *phase = PromptPhase::Idle;
                        }
                        return Err(CoreError::ProcessExited {
                            provider: self.provider_name.clone(),
                            detail: "stdin channel closed".to_owned(),
                        });
                    }
                }
            }
            if need_idle_wait {
                continue;
            }

            let rpc_res = rx
                .await
                .map_err(|_| CoreError::ProcessExited {
                    provider: self.provider_name.clone(),
                    detail: "pi process exited before RPC response".to_owned(),
                })
                .and_then(|res| {
                    res.map_err(|message| CoreError::Protocol {
                        provider: self.provider_name.clone(),
                        message,
                    })
                });

            match rpc_res {
                Ok(_) => return Ok(PromptDispatch::Sent),
                Err(CoreError::Protocol { ref message, .. })
                    if is_pi_compacting_error(message) =>
                {
                    if *self.prompt_epoch.borrow() != epoch {
                        return Ok(PromptDispatch::CancelledBeforeSend);
                    }
                    if self.compacting.load(Ordering::Acquire) {
                        continue;
                    }
                    let _busy = tokio::select! {
                        biased;
                        _ = cancelled.changed() => return Ok(PromptDispatch::CancelledBeforeSend),
                        busy = self.query_provider_busy() => busy,
                    };
                    continue;
                }
                Err(CoreError::Protocol { ref message, .. })
                    if is_pi_already_processing_error(message) && !force_follow_up =>
                {
                    if *self.prompt_epoch.borrow() != epoch {
                        return Ok(PromptDispatch::CancelledBeforeSend);
                    }
                    if self.uses_agent_settled.load(Ordering::Acquire) {
                        force_follow_up = true;
                        continue;
                    }
                    if self.run_active.load(Ordering::Acquire) {
                        continue;
                    }
                    // `get_state` applies `isStreaming`/`isCompacting` inside the stdout
                    // reader in exact stream order, so a newer `agent_end`/`agent_settled`
                    // cannot be overwritten by a stale busy snapshot.
                    let busy = tokio::select! {
                        biased;
                        _ = cancelled.changed() => return Ok(PromptDispatch::CancelledBeforeSend),
                        busy = self.query_provider_busy() => busy,
                    };
                    if busy {
                        continue;
                    }
                    if self.uses_agent_settled.load(Ordering::Acquire) {
                        force_follow_up = true;
                    }
                }
                Err(err) => {
                    let mut phase = self.prompt_phase.lock().unwrap();
                    if matches!(*phase, PromptPhase::Pending { .. }) {
                        *phase = PromptPhase::Idle;
                    }
                    return Err(err);
                }
            }
        }

        Err(CoreError::Protocol {
            provider: self.provider_name.clone(),
            message: "pi remained busy across prompt dispatch retries".into(),
        })
    }
}

#[async_trait]
impl ProviderDriver for PiRpcDriver {
    async fn start_session(
        &self,
        provider_cfg: &ProviderConfig,
        opts: SessionStartOptions,
    ) -> Result<(
        Arc<dyn DriverSession>,
        mpsc::UnboundedReceiver<RuntimeEvent>,
    )> {
        let program = provider_cfg
            .command
            .first()
            .ok_or_else(|| CoreError::Config("Pi provider command is empty".to_owned()))?;
        let mut args = provider_cfg.command[1..].to_vec();
        if !args.iter().any(|a| a == "--mode") {
            args.push("--mode".to_owned());
            args.push("rpc".to_owned());
        }
        if let Some(ref model) = opts.model {
            args.push("--model".to_owned());
            args.push(model.clone());
        }
        if let Some(level) = opts
            .effort
            .as_deref()
            .or_else(|| opts.thinking_level.map(ThinkingLevel::as_str))
        {
            args.push("--thinking".to_owned());
            args.push(level.to_owned());
        }
        if let Some(ref resume_id) = opts.resume_native_id {
            args.push("--session".to_owned());
            args.push(resume_id.clone());
        }
        for skill in &opts.extra_pi_skills {
            args.push("--skill".to_owned());
            args.push(skill.to_string_lossy().into_owned());
        }
        for prompt_tpl in &opts.extra_pi_prompts {
            args.push("--prompt-template".to_owned());
            args.push(prompt_tpl.to_string_lossy().into_owned());
        }
        for ext in &opts.extra_pi_extensions {
            args.push("--extension".to_owned());
            args.push(ext.to_string_lossy().into_owned());
        }

        let spawned = spawn_line_process(
            &opts.provider_name,
            program,
            &args,
            &opts.cwd,
            &provider_cfg.env,
        )?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let pending_rpc: PiPendingMap = Arc::new(Mutex::new(Some(HashMap::new())));
        let context_window: Arc<RwLock<Option<u64>>> = Arc::new(RwLock::new(None));

        let reader_rpc = Arc::clone(&pending_rpc);
        let reader_ctx_win = Arc::clone(&context_window);
        let reader_events = events_tx.clone();
        let session_events_tx = Arc::new(std::sync::Mutex::new(Some(events_tx.clone())));
        let reader_events_slot = Arc::clone(&session_events_tx);
        let reader_stdin = spawned.stdin_tx.clone();
        let reader_provider = opts.provider_name.clone();
        let approval_mode = Arc::new(std::sync::RwLock::new(opts.approval));
        let reader_approval = Arc::clone(&approval_mode);
        let emit_unsolicited = opts.emit_unsolicited_events;
        let run_active = Arc::new(AtomicBool::new(false));
        let reader_run_active = Arc::clone(&run_active);
        let (run_state_tx, _) = watch::channel(false);
        let reader_run_state_tx = run_state_tx.clone();
        let compacting = Arc::new(AtomicBool::new(false));
        let reader_compacting = Arc::clone(&compacting);
        let (compacting_state_tx, _) = watch::channel(false);
        let reader_compacting_state_tx = compacting_state_tx.clone();
        let uses_agent_settled_flag = Arc::new(AtomicBool::new(false));
        let reader_uses_agent_settled = Arc::clone(&uses_agent_settled_flag);
        let prompt_phase = Arc::new(std::sync::Mutex::new(PromptPhase::Idle));
        let reader_prompt_phase = Arc::clone(&prompt_phase);
        let pending_dispatches = Arc::new(AtomicUsize::new(0));
        let reader_pending_dispatches = Arc::clone(&pending_dispatches);
        let (prompt_epoch, _) = watch::channel(0u64);

        tokio::spawn(async move {
            let mut lines = spawned.stdout.lines();
            let mut last_usage: Option<UsageStats> = None;
            let mut uses_agent_settled = false;
            let mut emitted_for_last_agent_end = false;
            let mut pending_stop_reason: Option<StopReason> = None;
            let mut pending_error_message: Option<String> = None;

            let set_run_active = |active: bool| {
                reader_run_active.store(active, Ordering::Release);
                let _ = reader_run_state_tx.send_replace(active);
            };
            let set_compacting = |active: bool| {
                reader_compacting.store(active, Ordering::Release);
                let _ = reader_compacting_state_tx.send_replace(active);
            };

            let record_completion_locked = |phase: &mut PromptPhase,
                                            stop_reason: StopReason,
                                            error_message: Option<String>,
                                            usage: Option<UsageStats>,
                                            from_settled: bool| {
                match phase {
                    PromptPhase::Active => {
                        if stop_reason == StopReason::Error
                            && let Some(message) = error_message
                        {
                            let _ = reader_events.send(RuntimeEvent::Error {
                                message,
                                fatal: false,
                            });
                        }
                        let _ = reader_events.send(RuntimeEvent::TurnCompleted {
                            stop_reason,
                            usage,
                        });
                        *phase = PromptPhase::Idle;
                    }
                    PromptPhase::Pending {
                        had_active_run,
                        saw_agent_start,
                        prior_run_settled,
                        completed_before_response,
                        ..
                    } => {
                        if *had_active_run && !*saw_agent_start {
                            // Closes the prior active run; keep it private while our requested
                            // prompt is still pending so an unrelated background completion
                            // cannot mark the user's turn idle. If our prompt is later accepted
                            // as `disposition == "queued"`, this settlement spans our prompt too.
                            *had_active_run = false;
                            if from_settled {
                                *prior_run_settled = Some(PreResponseCompletion {
                                    stop_reason,
                                    error_message,
                                    usage,
                                    already_emitted: false,
                                    from_settled: true,
                                });
                            }
                        } else {
                            // Keep a pending requested prompt's completion private until its
                            // response resolves whether `agent_settled` is required (even for
                            // interactive sessions), so provisional `agent_end` cannot mark the
                            // turn idle before settlement.
                            *completed_before_response = Some(PreResponseCompletion {
                                stop_reason,
                                error_message,
                                usage,
                                already_emitted: false,
                                from_settled,
                            });
                        }
                    }
                    PromptPhase::Idle => {
                        if emit_unsolicited
                            && reader_pending_dispatches.load(Ordering::Acquire) == 0
                        {
                            #[cfg(test)]
                            tests::pause_before_idle_completion_publish(&reader_provider);
                            if stop_reason == StopReason::Error
                                && let Some(message) = error_message
                            {
                                let _ = reader_events.send(RuntimeEvent::Error {
                                    message,
                                    fatal: false,
                                });
                            }
                            let _ = reader_events.send(RuntimeEvent::TurnCompleted {
                                stop_reason,
                                usage,
                            });
                        }
                    }
                }
            };

            let emit_completion = |done: PreResponseCompletion| {
                if !done.already_emitted {
                    if done.stop_reason == StopReason::Error
                        && let Some(message) = done.error_message
                    {
                        let _ = reader_events.send(RuntimeEvent::Error {
                            message,
                            fatal: false,
                        });
                    }
                    let _ = reader_events.send(RuntimeEvent::TurnCompleted {
                        stop_reason: done.stop_reason,
                        usage: done.usage,
                    });
                }
            };

            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or_default();

                match msg_type {
                    "response" => {
                        if let Some(id) = msg.get("id").and_then(Value::as_str)
                            && let Some(pending) = reader_rpc
                                .lock()
                                .await
                                .as_mut()
                                .and_then(|pending| pending.remove(id))
                        {
                            let success =
                                msg.get("success").and_then(Value::as_bool).unwrap_or(false);
                            if success {
                                let data = msg.get("data").cloned().unwrap_or(Value::Null);
                                match pending.kind {
                                    PiRpcKind::GetState => {
                                        let streaming =
                                            data.get("isStreaming").and_then(Value::as_bool)
                                                == Some(true);
                                        let is_compacting =
                                            data.get("isCompacting").and_then(Value::as_bool)
                                                == Some(true);
                                        if streaming || is_compacting {
                                            let _phase = reader_prompt_phase.lock().unwrap();
                                            if streaming {
                                                set_run_active(true);
                                            }
                                            if is_compacting {
                                                set_compacting(true);
                                            }
                                        }
                                    }
                                    PiRpcKind::Prompt => {
                                        let disposition =
                                            data.get("disposition").and_then(Value::as_str);
                                        if disposition.is_some() {
                                            uses_agent_settled = true;
                                            reader_uses_agent_settled
                                                .store(true, Ordering::Release);
                                        }
                                        let prev = std::mem::replace(
                                            &mut *reader_prompt_phase.lock().unwrap(),
                                            PromptPhase::Idle,
                                        );
                                        let (
                                            saw_agent_start,
                                            queued_buffered,
                                            prior_settled,
                                            buffered,
                                            completed,
                                        ) = match prev {
                                            PromptPhase::Pending {
                                                saw_agent_start,
                                                queued_buffered_events,
                                                prior_run_settled,
                                                buffered_events,
                                                completed_before_response,
                                                ..
                                            } => (
                                                saw_agent_start,
                                                queued_buffered_events,
                                                prior_run_settled,
                                                buffered_events,
                                                completed_before_response,
                                            ),
                                            _ => (false, Vec::new(), None, Vec::new(), None),
                                        };
                                        if disposition == Some("queued") {
                                            for evt in queued_buffered {
                                                let _ = reader_events.send(evt);
                                            }
                                        }
                                        for evt in buffered {
                                            let _ = reader_events.send(evt);
                                        }
                                        let effective_done = if disposition == Some("queued") {
                                            completed.or(prior_settled)
                                        } else {
                                            completed
                                        };
                                        if disposition == Some("handled") {
                                            if let Some(done) = effective_done {
                                                emit_completion(done);
                                            } else {
                                                let _ = reader_events.send(
                                                    RuntimeEvent::TurnCompleted {
                                                        stop_reason: StopReason::EndTurn,
                                                        usage: None,
                                                    },
                                                );
                                            }
                                        } else if let Some(done) = effective_done {
                                            if !uses_agent_settled || done.from_settled {
                                                emit_completion(done);
                                            } else {
                                                // Provisional legacy `agent_end` arrived before
                                                // this response established `agent_settled` support.
                                                // Keep the turn active until `agent_settled`.
                                                pending_stop_reason = Some(done.stop_reason);
                                                pending_error_message = done.error_message;
                                                last_usage = done.usage;
                                                emitted_for_last_agent_end = done.already_emitted;
                                                let mut phase = reader_prompt_phase.lock().unwrap();
                                                *phase = PromptPhase::Active;
                                                set_run_active(true);
                                            }
                                        } else {
                                            {
                                                let mut phase = reader_prompt_phase.lock().unwrap();
                                                *phase = PromptPhase::Active;
                                                set_run_active(true);
                                            }
                                            emitted_for_last_agent_end = false;
                                            if !saw_agent_start && disposition != Some("queued") {
                                                pending_stop_reason = None;
                                                pending_error_message = None;
                                                last_usage = None;
                                            }
                                        }
                                    }
                                    PiRpcKind::Other => {}
                                }
                                let _ = pending.reply.send(Ok(data));
                            } else {
                                if pending.kind == PiRpcKind::Prompt {
                                    let mut phase = reader_prompt_phase.lock().unwrap();
                                    if matches!(*phase, PromptPhase::Pending { .. }) {
                                        let prev = std::mem::replace(&mut *phase, PromptPhase::Idle);
                                        if emit_unsolicited
                                            && let PromptPhase::Pending {
                                                completed_before_response,
                                                prior_run_settled,
                                                ..
                                            } = prev
                                            && let Some(done) =
                                                completed_before_response.or(prior_run_settled)
                                        {
                                            emit_completion(done);
                                        }
                                    }
                                }
                                let err = msg
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("pi RPC command failed")
                                    .to_owned();
                                let _ = pending.reply.send(Err(err));
                            }
                        }
                    }
                    "agent_start" => {
                        let mut phase = reader_prompt_phase.lock().unwrap();
                        set_run_active(true);
                        emitted_for_last_agent_end = false;
                        pending_stop_reason = None;
                        pending_error_message = None;
                        if let PromptPhase::Pending {
                            had_active_run,
                            saw_agent_start,
                            ..
                        } = &mut *phase
                            && !*had_active_run
                        {
                            *saw_agent_start = true;
                        }
                    }
                    "compaction_start" => {
                        let _phase = reader_prompt_phase.lock().unwrap();
                        set_compacting(true);
                    }
                    "compaction_end" => {
                        let _phase = reader_prompt_phase.lock().unwrap();
                        set_compacting(false);
                    }
                    "auto_retry_end" => match msg.get("success").and_then(Value::as_bool) {
                        Some(true) => {
                            pending_stop_reason = None;
                            pending_error_message = None;
                        }
                        Some(false) => {
                            if let Some(err) = msg.get("finalError").and_then(Value::as_str) {
                                pending_stop_reason = Some(StopReason::Error);
                                pending_error_message = Some(err.to_owned());
                            }
                        }
                        None => {}
                    },
                    "extension_ui_request" => {
                        let forward_ui =
                            should_forward_extension_ui(&reader_prompt_phase, emit_unsolicited);
                        handle_pi_extension_ui(
                            *reader_approval.read().unwrap(),
                            forward_ui,
                            &msg,
                            &reader_stdin,
                            &reader_events,
                        );
                    }
                    "message_update" => {
                        if let Some(evt) = msg.get("assistantMessageEvent") {
                            let evt_type =
                                evt.get("type").and_then(Value::as_str).unwrap_or_default();
                            match evt_type {
                                "text_delta" => {
                                    if let Some(delta) = evt.get("delta").and_then(Value::as_str)
                                        && !delta.is_empty()
                                    {
                                        emit_or_buffer(
                                            &reader_prompt_phase,
                                            emit_unsolicited,
                                            &reader_events,
                                            RuntimeEvent::TextDelta {
                                                text: delta.to_owned(),
                                            },
                                        );
                                    }
                                }
                                "thinking_delta" => {
                                    if let Some(delta) = evt.get("delta").and_then(Value::as_str)
                                        && !delta.is_empty()
                                    {
                                        emit_or_buffer(
                                            &reader_prompt_phase,
                                            emit_unsolicited,
                                            &reader_events,
                                            RuntimeEvent::ThinkingDelta {
                                                text: delta.to_owned(),
                                            },
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "tool_execution_start" => {
                        let id = msg
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let title = msg
                            .get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        emit_or_buffer(
                            &reader_prompt_phase,
                            emit_unsolicited,
                            &reader_events,
                            RuntimeEvent::ToolCall {
                                id,
                                title: title.clone(),
                                kind: Some(title),
                                status: ToolCallStatus::InProgress,
                                input: msg.get("args").cloned(),
                                output: None,
                            },
                        );
                    }
                    "tool_execution_end" => {
                        let id = msg
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let title = msg
                            .get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let is_error = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                        let output = msg.get("result").and_then(extract_pi_tool_output);
                        emit_or_buffer(
                            &reader_prompt_phase,
                            emit_unsolicited,
                            &reader_events,
                            RuntimeEvent::ToolCall {
                                id,
                                title: title.clone(),
                                kind: Some(title),
                                status: if is_error {
                                    ToolCallStatus::Failed
                                } else {
                                    ToolCallStatus::Completed
                                },
                                input: None,
                                output,
                            },
                        );
                    }
                    "turn_end" => {
                        if let Some(u) = msg.pointer("/message/usage") {
                            let input_t = u.get("input").and_then(Value::as_u64);
                            let output_t = u.get("output").and_then(Value::as_u64);
                            let cache_read = u.get("cacheRead").and_then(Value::as_u64);
                            let cache_write = u.get("cacheWrite").and_then(Value::as_u64);
                            let total_ctx =
                                u.get("totalTokens").and_then(Value::as_u64).or_else(|| {
                                    Some(
                                        input_t.unwrap_or(0)
                                            + cache_read.unwrap_or(0)
                                            + cache_write.unwrap_or(0),
                                    )
                                });
                            let stats = UsageStats {
                                input_tokens: input_t,
                                output_tokens: output_t,
                                cache_read_tokens: cache_read,
                                cache_write_tokens: cache_write,
                                cost_usd: u.pointer("/cost/total").and_then(Value::as_f64),
                                context_tokens: total_ctx,
                                context_window: *reader_ctx_win.read().await,
                            };
                            emit_or_buffer(
                                &reader_prompt_phase,
                                emit_unsolicited,
                                &reader_events,
                                RuntimeEvent::Usage(stats.clone()),
                            );
                            last_usage = Some(stats);
                        }
                    }
                    "agent_end" => {
                        let last = msg
                            .get("messages")
                            .and_then(Value::as_array)
                            .and_then(|msgs| {
                                msgs.iter().rev().find(|m| {
                                    m.get("role").and_then(Value::as_str) == Some("assistant")
                                })
                            });
                        let (stop_reason, error_message) = match last
                            .and_then(|m| m.get("stopReason"))
                            .and_then(Value::as_str)
                        {
                            Some("error") => {
                                let message = last
                                    .and_then(|m| m.get("errorMessage"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("Pi returned an error")
                                    .to_owned();
                                (StopReason::Error, Some(message))
                            }
                            Some("aborted") => (StopReason::Cancelled, None),
                            _ => (StopReason::EndTurn, None),
                        };
                        let will_retry = msg
                            .get("willRetry")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if will_retry || uses_agent_settled {
                            pending_stop_reason = Some(stop_reason);
                            pending_error_message = error_message;
                        } else {
                            {
                                let mut phase = reader_prompt_phase.lock().unwrap();
                                emitted_for_last_agent_end = true;
                                let usage = last_usage.take();
                                record_completion_locked(
                                    &mut phase,
                                    stop_reason,
                                    error_message,
                                    usage,
                                    false,
                                );
                                set_run_active(false);
                            }
                            #[cfg(test)]
                            tests::pause_after_legacy_idle_publish(&reader_provider).await;
                        }
                    }
                    "agent_settled" => {
                        let mut phase = reader_prompt_phase.lock().unwrap();
                        uses_agent_settled = true;
                        reader_uses_agent_settled.store(true, Ordering::Release);
                        let aborted = msg
                            .get("aborted")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let stop_reason = if aborted {
                            StopReason::Cancelled
                        } else {
                            pending_stop_reason.take().unwrap_or(StopReason::EndTurn)
                        };
                        let error_message = pending_error_message.take();
                        let usage = last_usage.take();
                        if !emitted_for_last_agent_end {
                            record_completion_locked(
                                &mut phase,
                                stop_reason,
                                error_message,
                                usage,
                                true,
                            );
                        } else if let PromptPhase::Pending {
                            completed_before_response: Some(done),
                            ..
                        } = &mut *phase
                            && !done.from_settled
                        {
                            done.from_settled = true;
                            if aborted {
                                done.stop_reason = StopReason::Cancelled;
                                done.error_message = None;
                            }
                        }
                        emitted_for_last_agent_end = false;
                        set_run_active(false);
                        set_compacting(false);
                    }
                    _ => {
                        tracing::trace!(provider = %reader_provider, %msg_type, "pi event");
                    }
                }
            }

            // Atomically close the table: fail pending requests and reject new ones after EOF.
            {
                let mut phase = reader_prompt_phase.lock().unwrap();
                *phase = PromptPhase::Idle;
                set_run_active(false);
                set_compacting(false);
            }
            reader_rpc.lock().await.take();
            reader_events_slot.lock().unwrap().take();
        });

        let session = Arc::new(PiRpcSession {
            provider_name: opts.provider_name.clone(),
            approval_mode,
            session_id: RwLock::new(opts.resume_native_id.clone()),
            current_model: RwLock::new(opts.model.clone()),
            thinking_level: RwLock::new(opts.thinking_level),
            context_window,
            emit_unsolicited_events: emit_unsolicited,
            events_tx: session_events_tx,
            run_active,
            run_state_tx,
            compacting,
            compacting_state_tx,
            uses_agent_settled: uses_agent_settled_flag,
            prompt_phase,
            pending_dispatches,
            prompt_epoch,
            next_id: AtomicU64::new(1),
            stdin_tx: spawned.stdin_tx,
            pending_rpc,
            child: spawned.child,
        });

        // Query initial state (active model + thinking level + context window + session ID)
        let state = session.rpc_command(json!({ "type": "get_state" })).await;
        let state = if opts.require_model {
            Some(state?)
        } else {
            state.ok()
        };
        if let Some(state) = state {
            if let Some(level) = opts.effort.as_deref()
                && state.get("thinkingLevel").and_then(Value::as_str) != Some(level)
            {
                return Err(CoreError::Protocol {
                    provider: opts.provider_name,
                    message: format!("Pi did not select requested thinking level {level}"),
                });
            }
            if let Some(model_id) = state.pointer("/model/id").and_then(Value::as_str) {
                let provider_prefix = state
                    .pointer("/model/provider")
                    .and_then(Value::as_str)
                    .map_or_else(|| model_id.to_owned(), |p| format!("{p}/{model_id}"));
                if opts.require_model
                    && let Some(requested) = opts.model.as_deref()
                    && requested != model_id
                    && requested != provider_prefix
                {
                    return Err(CoreError::Protocol {
                        provider: opts.provider_name,
                        message: format!(
                            "Pi selected {provider_prefix} instead of requested model '{requested}'"
                        ),
                    });
                }
                *session.current_model.write().await = Some(provider_prefix);
            }
            if let Some(cw) = state
                .pointer("/model/contextWindow")
                .and_then(Value::as_u64)
            {
                *session.context_window.write().await = Some(cw);
            }
            if let Some(level_str) = state.get("thinkingLevel").and_then(Value::as_str)
                && let Ok(level) = level_str.parse::<ThinkingLevel>()
            {
                *session.thinking_level.write().await = Some(level);
            }
            if let Some(sid) = state
                .get("sessionFile")
                .or_else(|| state.get("sessionId"))
                .and_then(Value::as_str)
            {
                *session.session_id.write().await = Some(sid.to_owned());
            }
        }

        let _ = events_tx.send(RuntimeEvent::SessionStarted {
            provider: opts.provider_name,
            native_session_id: session.session_id.read().await.clone(),
            model: session.current_model.read().await.clone(),
        });

        Ok((session, events_rx))
    }
}

#[async_trait]
impl DriverSession for PiRpcSession {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn native_session_id(&self) -> Option<String> {
        self.session_id.try_read().ok().and_then(|g| g.clone())
    }

    fn current_model(&self) -> Option<String> {
        self.current_model.try_read().ok().and_then(|g| g.clone())
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_thinking: true,
            supports_approvals: true,
            supports_cancel: true,
            supports_session_resume: true,
            supports_model_switch: true,
        }
    }

    fn prompt_epoch(&self) -> Option<watch::Receiver<u64>> {
        Some(self.prompt_epoch.subscribe())
    }

    fn cancel_pending_prompt(&self) {
        self.prompt_epoch
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    async fn send_prompt(&self, prompt: &str) -> Result<()> {
        if self.dispatch_prompt(prompt).await? == PromptDispatch::CancelledBeforeSend
            && let Some(tx) = self.events_tx.lock().unwrap().as_ref()
        {
            let _ = tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                usage: None,
            });
        }
        Ok(())
    }

    async fn dispatch_prompt(&self, prompt: &str) -> Result<PromptDispatch> {
        self.dispatch_registered(prompt, self.prompt_epoch()).await
    }

    fn start_registered_prompt(
        self: Arc<Self>,
        prompt: String,
        registration: Option<watch::Receiver<u64>>,
    ) -> Pin<Box<dyn Future<Output = Result<PromptDispatch>> + Send + 'static>> {
        let guard =
            PendingDispatchGuard::new(&self.prompt_phase, Arc::clone(&self.pending_dispatches));
        Box::pin(async move {
            self.dispatch_registered_with_guard(&prompt, registration, guard)
                .await
        })
    }

    async fn dispatch_registered(
        &self,
        prompt: &str,
        registration: Option<watch::Receiver<u64>>,
    ) -> Result<PromptDispatch> {
        let guard =
            PendingDispatchGuard::new(&self.prompt_phase, Arc::clone(&self.pending_dispatches));
        self.dispatch_registered_with_guard(prompt, registration, guard)
            .await
    }

    async fn interrupt(&self) -> Result<()> {
        let abort_id = format!("pi-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (abort_tx, abort_rx) = oneshot::channel();
        let mut abort_sent = false;
        {
            let mut table = self.pending_rpc.lock().await;
            self.prompt_epoch.send_modify(|epoch| {
                *epoch = epoch.wrapping_add(1);
                if !self.emit_unsolicited_events && self.uses_agent_settled.load(Ordering::Acquire)
                {
                    let clear_id = format!("pi-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
                    let _ = self.stdin_tx.send(
                        json!({
                            "id": clear_id,
                            "type": "clear_queue"
                        })
                        .to_string(),
                    );
                }
                if let Some(pending) = table.as_mut() {
                    let abort_cmd = json!({
                        "id": abort_id,
                        "type": "abort"
                    });
                    pending.insert(
                        abort_id.clone(),
                        PendingPiRpc {
                            kind: PiRpcKind::Other,
                            reply: abort_tx,
                        },
                    );
                    if self.stdin_tx.send(abort_cmd.to_string()).is_ok() {
                        abort_sent = true;
                    } else {
                        pending.remove(&abort_id);
                    }
                }
            });
        }
        if abort_sent {
            let _ = abort_rx.await;
        }
        Ok(())
    }

    async fn respond_approval(&self, request_id: &str, decision: ApprovalDecision) -> Result<()> {
        let resp = match decision {
            ApprovalDecision::AllowOnce { .. } | ApprovalDecision::AllowSession { .. } => json!({
                "type": "extension_ui_response",
                "id": request_id,
                "confirmed": true
            }),
            ApprovalDecision::Deny { .. } => json!({
                "type": "extension_ui_response",
                "id": request_id,
                "confirmed": false
            }),
            ApprovalDecision::Cancel => json!({
                "type": "extension_ui_response",
                "id": request_id,
                "cancelled": true
            }),
        };
        self.stdin_tx
            .send(resp.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })
    }

    async fn respond_ui_dialog(&self, request_id: &str, response: UiDialogResponse) -> Result<()> {
        let resp = match response {
            UiDialogResponse::Confirmed { confirmed } => json!({
                "type": "extension_ui_response",
                "id": request_id,
                "confirmed": confirmed
            }),
            UiDialogResponse::Value { value } => json!({
                "type": "extension_ui_response",
                "id": request_id,
                "value": value
            }),
            UiDialogResponse::Cancelled => json!({
                "type": "extension_ui_response",
                "id": request_id,
                "cancelled": true
            }),
        };
        self.stdin_tx
            .send(resp.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })
    }

    async fn list_commands(&self) -> Result<Vec<SlashCommandInfo>> {
        let Ok(data) = self.rpc_command(json!({ "type": "get_commands" })).await else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        if let Some(arr) = data.get("commands").and_then(Value::as_array) {
            for item in arr {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let source = item
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("pi")
                        .to_owned();
                    out.push(SlashCommandInfo {
                        name: name.trim_start_matches('/').to_owned(),
                        description,
                        source,
                    });
                }
            }
        }
        Ok(out)
    }

    fn set_local_approval(&self, mode: ApprovalMode) -> bool {
        *self.approval_mode.write().unwrap() = mode;
        true
    }
    async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
        self.set_local_approval(mode);
        Ok(())
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        let (provider, model_id) = match model.split_once('/') {
            Some((p, id)) => (p, id),
            None => ("", model),
        };
        let mut cmd = json!({
            "type": "set_model",
            "modelId": model_id
        });
        if !provider.is_empty()
            && let Some(obj) = cmd.as_object_mut()
        {
            obj.insert("provider".to_owned(), Value::String(provider.to_owned()));
        }
        let data = self.rpc_command(cmd).await?;
        if let Some(cw) = data.get("contextWindow").and_then(Value::as_u64) {
            *self.context_window.write().await = Some(cw);
        }
        let resolved = data
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || model.to_owned(),
                |id| {
                    data.get("provider")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map_or_else(|| id.to_owned(), |p| format!("{p}/{id}"))
                },
            );
        *self.current_model.write().await = Some(resolved);
        Ok(())
    }

    async fn config_options(&self) -> Result<Vec<Value>> {
        let levels = match self
            .rpc_command(json!({"type": "get_available_thinking_levels"}))
            .await
        {
            Ok(levels) => levels,
            // Older Pi implementations may not expose effort discovery. Omit only
            // that picker; transport failures and other command errors still propagate.
            Err(CoreError::Protocol { message, .. })
                if [
                    "unknown command",
                    "unsupported command",
                    "unrecognized command",
                    "method not found",
                ]
                .iter()
                .any(|prefix| message.trim().to_ascii_lowercase().starts_with(prefix)) =>
            {
                return Ok(Vec::new());
            }
            Err(err) => return Err(err),
        };
        let options: Vec<Value> = levels["levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|level| json!({"value": level, "name": level}))
            .collect();
        if options.len() < 2 {
            return Ok(Vec::new());
        }
        let state = self.rpc_command(json!({"type": "get_state"})).await?;
        Ok(vec![json!({
            "id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
            "currentValue": state["thinkingLevel"], "options": options
        })])
    }

    async fn set_config_option(&self, id: &str, value: &Value) -> Result<()> {
        if id != "effort" {
            return Err(CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: format!("unsupported config option: {id}"),
            });
        }
        self.rpc_command(json!({"type": "set_thinking_level", "level": value}))
            .await?;
        let state = self.rpc_command(json!({"type": "get_state"})).await?;
        if state["thinkingLevel"] != *value {
            return Err(CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: "Pi did not confirm requested effort".into(),
            });
        }
        *self.thinking_level.write().await = state["thinkingLevel"]
            .as_str()
            .and_then(|level| level.parse().ok());
        Ok(())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let data = self
            .rpc_command(json!({ "type": "get_available_models" }))
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = data.get("models").and_then(Value::as_array) {
            for m in arr {
                if let Some(id) = m
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let provider = m
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let full_id = match &provider {
                        Some(p) => format!("{p}/{id}"),
                        None => id.to_owned(),
                    };
                    let name = m
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&full_id)
                        .to_owned();
                    let context_window = m.get("contextWindow").and_then(Value::as_u64);
                    let supports_reasoning = m.get("reasoning").and_then(Value::as_bool);
                    out.push(ModelInfo {
                        id: full_id,
                        name,
                        provider,
                        context_window,
                        supports_reasoning,
                    });
                }
            }
        }
        Ok(out)
    }

    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        self.thinking_level.try_read().ok().and_then(|g| *g)
    }

    async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
        let _ = self
            .rpc_command(json!({
                "type": "set_thinking_level",
                "level": level.as_str()
            }))
            .await?;
        *self.thinking_level.write().await = Some(level);
        Ok(())
    }

    async fn available_thinking_levels(&self) -> Result<Vec<ThinkingLevel>> {
        let Ok(data) = self
            .rpc_command(json!({ "type": "get_available_thinking_levels" }))
            .await
        else {
            return Ok(ThinkingLevel::standard().to_vec());
        };
        let levels: Vec<ThinkingLevel> = data
            .get("levels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| s.parse::<ThinkingLevel>().ok())
                    .collect()
            })
            .unwrap_or_default();
        if levels.is_empty() {
            Ok(ThinkingLevel::standard().to_vec())
        } else {
            Ok(levels)
        }
    }

    async fn steer(&self, prompt: &str) -> Result<()> {
        let _ = self
            .rpc_command(json!({
                "type": "steer",
                "message": prompt
            }))
            .await?;
        Ok(())
    }

    async fn follow_up(&self, prompt: &str) -> Result<()> {
        let _ = self
            .rpc_command(json!({
                "type": "follow_up",
                "message": prompt
            }))
            .await?;
        Ok(())
    }

    async fn clear_queued_messages(&self) -> Result<Vec<String>> {
        let Ok(data) = self.rpc_command(json!({ "type": "clear_queue" })).await else {
            return Ok(Vec::new());
        };
        let mut cleared = Vec::new();
        for key in ["steering", "followUp"] {
            if let Some(items) = data.get(key).and_then(Value::as_array) {
                for item in items {
                    if let Some(text) = item.as_str()
                        && !text.is_empty()
                    {
                        cleared.push(text.to_owned());
                    }
                }
            }
        }
        Ok(cleared)
    }

    async fn compact(&self, instructions: Option<&str>) -> Result<Option<String>> {
        let mut cmd = json!({ "type": "compact" });
        if let Some(inst) = instructions.filter(|s| !s.trim().is_empty())
            && let Some(obj) = cmd.as_object_mut()
        {
            obj.insert(
                "customInstructions".to_owned(),
                Value::String(inst.to_owned()),
            );
        }
        let data = self.rpc_command(cmd).await?;
        let before = data.get("tokensBefore").and_then(Value::as_u64);
        let after = data.get("estimatedTokensAfter").and_then(Value::as_u64);
        let summary = match (before, after) {
            (Some(b), Some(a)) => Some(format!("Compacted context ({b} -> ~{a} tokens)")),
            (Some(b), None) => Some(format!("Compacted context (was {b} tokens)")),
            _ => Some("Context compacted.".to_owned()),
        };
        Ok(summary)
    }

    async fn set_session_name(&self, name: &str) -> Result<()> {
        let _ = self
            .rpc_command(json!({
                "type": "set_session_name",
                "name": name
            }))
            .await;
        Ok(())
    }

    async fn close(&self) -> Result<()> {
        shutdown_child(&self.child).await?;
        Ok(())
    }
}

fn extract_pi_tool_output(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return Some(s.to_owned());
    }
    if let Some(arr) = val.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    if let Some(text) = val.get("text").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    if val.is_null() {
        None
    } else {
        Some(val.to_string())
    }
}

fn handle_pi_extension_ui(
    approval_mode: ApprovalMode,
    forward_turn_events: bool,
    msg: &Value,
    stdin_tx: &mpsc::UnboundedSender<String>,
    events_tx: &mpsc::UnboundedSender<RuntimeEvent>,
) {
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(id) = msg.get("id").and_then(Value::as_str) else {
        return;
    };

    match method {
        "confirm" => match approval_mode {
            ApprovalMode::Yolo => {
                let _ = stdin_tx.send(
                    json!({
                        "type": "extension_ui_response",
                        "id": id,
                        "confirmed": true
                    })
                    .to_string(),
                );
            }
            ApprovalMode::Plan => {
                let _ = stdin_tx.send(
                    json!({
                        "type": "extension_ui_response",
                        "id": id,
                        "confirmed": false
                    })
                    .to_string(),
                );
            }
            ApprovalMode::Ask | ApprovalMode::AutoEdit => {
                if !forward_turn_events {
                    let _ = stdin_tx.send(
                        json!({
                            "type": "extension_ui_response",
                            "id": id,
                            "cancelled": true
                        })
                        .to_string(),
                    );
                    return;
                }
                let title = msg
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Pi confirmation")
                    .to_owned();
                let detail = msg
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let _ = events_tx.send(RuntimeEvent::ApprovalRequested(ApprovalRequest {
                    request_id: id.to_owned(),
                    title,
                    tool_name: Some("pi_confirm".to_owned()),
                    detail,
                    raw_input: Some(msg.clone()),
                    options: vec![
                        ApprovalOption {
                            id: "allow".to_owned(),
                            label: "Allow".to_owned(),
                            kind: ApprovalOptionKind::AllowOnce,
                        },
                        ApprovalOption {
                            id: "deny".to_owned(),
                            label: "Deny".to_owned(),
                            kind: ApprovalOptionKind::RejectOnce,
                        },
                    ],
                }));
            }
        },
        "select" | "input" | "editor" if !forward_turn_events => {
            let _ = stdin_tx.send(
                json!({
                    "type": "extension_ui_response",
                    "id": id,
                    "cancelled": true
                })
                .to_string(),
            );
        }
        "select" => {
            let title = msg
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Select an option")
                .to_owned();
            let options = msg
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let _ = events_tx.send(RuntimeEvent::UiDialogRequested(UiDialogRequest {
                request_id: id.to_owned(),
                kind: UiDialogKind::Select,
                title,
                message: None,
                options,
                placeholder: None,
                prefill: None,
            }));
        }
        "input" => {
            let title = msg
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Enter value")
                .to_owned();
            let placeholder = msg
                .get("placeholder")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let _ = events_tx.send(RuntimeEvent::UiDialogRequested(UiDialogRequest {
                request_id: id.to_owned(),
                kind: UiDialogKind::Input,
                title,
                message: None,
                options: Vec::new(),
                placeholder,
                prefill: None,
            }));
        }
        "editor" => {
            let title = msg
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Edit text")
                .to_owned();
            let prefill = msg
                .get("prefill")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let _ = events_tx.send(RuntimeEvent::UiDialogRequested(UiDialogRequest {
                request_id: id.to_owned(),
                kind: UiDialogKind::Editor,
                title,
                message: None,
                options: Vec::new(),
                placeholder: None,
                prefill,
            }));
        }
        "notify" | "setStatus" | "setWidget" | "setTitle" | "set_editor_text"
            if !forward_turn_events => {}
        "notify" => {
            let level = msg
                .get("notifyType")
                .and_then(Value::as_str)
                .unwrap_or("info")
                .to_owned();
            let message = msg
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if !message.is_empty() {
                let _ = events_tx.send(RuntimeEvent::Notice { level, message });
            }
        }
        "setStatus" => {
            if let Some(key) = msg.get("statusKey").and_then(Value::as_str) {
                let text = msg
                    .get("statusText")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let _ = events_tx.send(RuntimeEvent::UiStatus {
                    key: key.to_owned(),
                    text,
                });
            }
        }
        "setWidget" => {
            if let Some(key) = msg.get("widgetKey").and_then(Value::as_str) {
                let lines = msg.get("widgetLines").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                });
                let placement = match msg.get("widgetPlacement").and_then(Value::as_str) {
                    Some("belowEditor") => UiWidgetPlacement::BelowEditor,
                    _ => UiWidgetPlacement::AboveEditor,
                };
                let _ = events_tx.send(RuntimeEvent::UiWidget {
                    key: key.to_owned(),
                    lines,
                    placement,
                });
            }
        }
        "setTitle" => {
            if let Some(title) = msg.get("title").and_then(Value::as_str) {
                let _ = events_tx.send(RuntimeEvent::UiTitle {
                    title: title.to_owned(),
                });
            }
        }
        "set_editor_text" => {
            if let Some(text) = msg.get("text").and_then(Value::as_str) {
                let _ = events_tx.send(RuntimeEvent::SetEditorText {
                    text: text.to_owned(),
                });
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    fn legacy_idle_pause_map()
    -> &'static std::sync::Mutex<HashMap<String, oneshot::Receiver<()>>> {
        static MAP: OnceLock<std::sync::Mutex<HashMap<String, oneshot::Receiver<()>>>> =
            OnceLock::new();
        MAP.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
    }

    pub(super) async fn pause_after_legacy_idle_publish(provider: &str) {
        let rx = legacy_idle_pause_map().lock().unwrap().remove(provider);
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }

    type IdlePublishHook = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

    fn idle_completion_publish_hook_map() -> &'static std::sync::Mutex<HashMap<String, IdlePublishHook>>
    {
        static MAP: OnceLock<std::sync::Mutex<HashMap<String, IdlePublishHook>>> = OnceLock::new();
        MAP.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
    }

    pub(super) fn pause_before_idle_completion_publish(provider: &str) {
        let hook = idle_completion_publish_hook_map()
            .lock()
            .unwrap()
            .remove(provider);
        if let Some((entered_tx, release_rx)) = hook {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }
    }

    fn test_session_with_stdin() -> (Arc<PiRpcSession>, mpsc::UnboundedReceiver<String>) {
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        let (run_state_tx, _) = watch::channel(false);
        let (compacting_state_tx, _) = watch::channel(false);
        let (prompt_epoch, _) = watch::channel(0u64);
        let child = tokio::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn dummy child");
        let session = Arc::new(PiRpcSession {
            provider_name: "pi".to_owned(),
            approval_mode: Arc::new(std::sync::RwLock::new(ApprovalMode::Yolo)),
            session_id: RwLock::new(Some("test-session".to_owned())),
            current_model: RwLock::new(None),
            thinking_level: RwLock::new(None),
            context_window: Arc::new(RwLock::new(None)),
            emit_unsolicited_events: true,
            events_tx: Arc::new(std::sync::Mutex::new(Some(events_tx))),
            run_active: Arc::new(AtomicBool::new(false)),
            run_state_tx,
            compacting: Arc::new(AtomicBool::new(false)),
            compacting_state_tx,
            uses_agent_settled: Arc::new(AtomicBool::new(false)),
            prompt_phase: Arc::new(std::sync::Mutex::new(PromptPhase::Idle)),
            pending_dispatches: Arc::new(AtomicUsize::new(0)),
            prompt_epoch,
            next_id: AtomicU64::new(1),
            stdin_tx,
            pending_rpc: Arc::new(Mutex::new(Some(HashMap::new()))),
            child: Arc::new(Mutex::new(child)),
        });
        (session, stdin_rx)
    }

    #[tokio::test]
    async fn cancel_immediately_before_enqueue_never_sends_prompt_or_dirties_phase() {
        let (session, mut stdin_rx) = test_session_with_stdin();

        // Hold `pending_rpc` so an idle dispatch passes all pre-checks and pauses
        // immediately before the atomic epoch-guarded enqueue critical section.
        let hold_rpc = session.pending_rpc.lock().await;
        let reg = session.prompt_epoch();
        let dispatch_fut = Arc::clone(&session)
            .start_registered_prompt("must-not-enqueue".to_owned(), reg);
        assert_eq!(session.pending_dispatches.load(Ordering::Acquire), 1);
        let handle = tokio::spawn(dispatch_fut);
        tokio::task::yield_now().await;

        // Cancel before enqueue while `pending_rpc` is still held, then release.
        session.cancel_pending_prompt();
        drop(hold_rpc);

        let result = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result, PromptDispatch::CancelledBeforeSend);
        assert!(
            stdin_rx.try_recv().is_err(),
            "cancelled prompt must never be written to stdin"
        );
        assert!(matches!(
            *session.prompt_phase.lock().unwrap(),
            PromptPhase::Idle
        ));
        assert!(session.pending_rpc.lock().await.as_ref().unwrap().is_empty());
        assert_eq!(session.pending_dispatches.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn concurrent_dispatch_and_interrupt_never_enqueues_prompt_after_abort() {
        for _ in 0..64 {
            let (session, mut stdin_rx) = test_session_with_stdin();
            let pending_rpc = Arc::clone(&session.pending_rpc);
            let recorded = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let recorded_reader = Arc::clone(&recorded);

            // Responder drains stdin in exact enqueue order and replies immediately.
            let responder = tokio::spawn(async move {
                while let Some(line) = stdin_rx.recv().await {
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    let kind = msg["type"].as_str().unwrap().to_owned();
                    let id = msg["id"].as_str().unwrap().to_owned();
                    recorded_reader.lock().unwrap().push(kind);
                    if let Some(pending) = pending_rpc
                        .lock()
                        .await
                        .as_mut()
                        .and_then(|map| map.remove(&id))
                    {
                        let _ = pending.reply.send(Ok(json!({})));
                    }
                }
            });

            let reg = session.prompt_epoch();
            let s_dispatch = Arc::clone(&session);
            let s_interrupt = Arc::clone(&session);
            let (dispatch_res, interrupt_res) = tokio::join!(
                async move { s_dispatch.dispatch_registered("race", reg).await },
                async move { s_interrupt.interrupt().await }
            );
            interrupt_res.unwrap();
            let dispatch = dispatch_res.unwrap();

            drop(session);
            responder.await.unwrap();

            let cmds = recorded.lock().unwrap();
            let prompt_pos = cmds.iter().position(|c| c == "prompt");
            let abort_pos = cmds.iter().position(|c| c == "abort");
            assert!(abort_pos.is_some(), "interrupt must always enqueue abort");
            match dispatch {
                PromptDispatch::CancelledBeforeSend => {
                    assert!(
                        prompt_pos.is_none(),
                        "CancelledBeforeSend must never enqueue prompt: {cmds:?}"
                    );
                }
                PromptDispatch::Sent => {
                    assert!(
                        prompt_pos.unwrap() < abort_pos.unwrap(),
                        "enqueued prompt must strictly precede abort: {cmds:?}"
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multithreaded_legacy_agent_end_retires_background_before_waking_dispatcher() {
        for emit_unsolicited in [false, true] {
            let provider_name = format!("pi-mt-idle-race-{emit_unsolicited}");
            let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let release_bg = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let prompt_seen = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let finish_req = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let script = r#"
import json, socket, sys, threading

model = {'id': 'opus', 'provider': 'ai-router'}

def emit(x):
    print(json.dumps(x), flush=True)

def run_bg():
    emit({'type': 'agent_start'})
    emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'BG_RUN'}})
    s = socket.create_connection(('127.0.0.1', BG_START_PORT))
    s.close()
    s2 = socket.create_connection(('127.0.0.1', RELEASE_BG_PORT))
    s2.recv(1)
    s2.close()
    emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})

def finish_requested():
    s = socket.create_connection(('127.0.0.1', FINISH_REQ_PORT))
    s.recv(1)
    s.close()
    emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'mt-race', 'thinkingLevel': 'medium'}})
        threading.Thread(target=run_bg, daemon=True).start()
    elif cmd == 'prompt':
        assert 'streamingBehavior' not in m, f"legacy prompt must wait for idle: {m}"
        s = socket.create_connection(('127.0.0.1', PROMPT_SEEN_PORT))
        s.close()
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'REQ_OPEN'}})
        threading.Thread(target=finish_requested, daemon=True).start()
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
            .replace("BG_START_PORT", &bg_started.local_addr().unwrap().port().to_string())
            .replace(
                "RELEASE_BG_PORT",
                &release_bg.local_addr().unwrap().port().to_string(),
            )
            .replace(
                "PROMPT_SEEN_PORT",
                &prompt_seen.local_addr().unwrap().port().to_string(),
            )
            .replace(
                "FINISH_REQ_PORT",
                &finish_req.local_addr().unwrap().port().to_string(),
            );

            let cfg = ProviderConfig {
                enabled: Some(true),
                driver: loomd_core::DriverKind::PiRpc,
                command: vec!["python3".into(), "-u".into(), "-c".into(), script],
                env: Default::default(),
                model: None,
                description: None,
            };
            let mut opts = SessionStartOptions::new(
                provider_name.clone(),
                PathBuf::from("/tmp"),
                ApprovalMode::Yolo,
                None,
                None,
            );
            opts.emit_unsolicited_events = emit_unsolicited;

            let (session, mut events_rx) =
                PiRpcDriver::default().start_session(&cfg, opts).await.unwrap();

            // Wait for legacy background run to become active and pause before ending.
            let (_bg_conn, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), bg_started.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let (release_bg_conn, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), release_bg.accept())
                    .await
                    .unwrap()
                    .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;

            // Pause the reader immediately after `set_run_active(false)` so the waiting
            // dispatcher on another worker thread is guaranteed to wake, install Pending,
            // and enqueue `prompt` before the reader resumes.
            let (unpause_reader_tx, unpause_reader_rx) = oneshot::channel::<()>();
            legacy_idle_pause_map()
                .lock()
                .unwrap()
                .insert(provider_name.clone(), unpause_reader_rx);

            let reg = session.prompt_epoch();
            let dispatch_fut = Arc::clone(&session)
                .start_registered_prompt("user-req".to_owned(), reg);
            let dispatch_task = tokio::spawn(dispatch_fut);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;

            // Release the background run so its `agent_end` publishes idle and pauses the reader.
            drop(release_bg_conn);

            // Confirm the awakened dispatcher installed Pending and wrote `prompt` to Pi
            // while the reader was paused at the post-idle-publish boundary.
            let (_prompt_conn, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), prompt_seen.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let (finish_req_conn, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), finish_req.accept())
                    .await
                    .unwrap()
                    .unwrap();

            // Resume the reader to process the prompt response and REQ_OPEN output.
            let _ = unpause_reader_tx.send(());

            let dispatch = tokio::time::timeout(std::time::Duration::from_secs(5), dispatch_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(dispatch, PromptDispatch::Sent);

            // Confirm REQ_OPEN arrives and NO TurnCompleted is emitted while the requested
            // run is still open.
            let mut saw_req_open = false;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while !saw_req_open {
                let evt = tokio::time::timeout_at(deadline, events_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                match evt {
                    RuntimeEvent::TextDelta { ref text } if text.contains("REQ_OPEN") => {
                        saw_req_open = true;
                    }
                    RuntimeEvent::TurnCompleted { .. } => {
                        panic!("premature TurnCompleted before requested run finished (emit_unsolicited={emit_unsolicited})");
                    }
                    _ => {}
                }
            }

            let premature =
                tokio::time::timeout(std::time::Duration::from_millis(100), events_rx.recv()).await;
            assert!(
                premature.is_err(),
                "requested run must remain open until its own agent_end: {premature:?}"
            );

            // Release the requested run's agent_end and verify completion arrives now.
            drop(finish_req_conn);
            let done = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(RuntimeEvent::TurnCompleted { stop_reason, .. }) =
                        events_rx.recv().await
                    {
                        break stop_reason;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(done, StopReason::EndTurn);

            let _ = session.close().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multithreaded_sync_pending_registration_serializes_with_idle_completion_publish() {
        let provider_name = "pi-mt-reg-publish-race".to_owned();
        let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let release_bg = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let finish_req = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, threading

model = {'id': 'opus', 'provider': 'ai-router'}

def emit(x):
    print(json.dumps(x), flush=True)

def run_bg():
    emit({'type': 'agent_start'})
    emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'BG_RUN'}})
    s = socket.create_connection(('127.0.0.1', BG_START_PORT))
    s.close()
    s2 = socket.create_connection(('127.0.0.1', RELEASE_BG_PORT))
    s2.recv(1)
    s2.close()
    emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})

def finish_requested():
    s = socket.create_connection(('127.0.0.1', FINISH_REQ_PORT))
    s.recv(1)
    s.close()
    emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'mt-reg-race', 'thinkingLevel': 'medium'}})
        threading.Thread(target=run_bg, daemon=True).start()
    elif cmd == 'prompt':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'REQ_OPEN'}})
        threading.Thread(target=finish_requested, daemon=True).start()
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
        .replace(
            "BG_START_PORT",
            &bg_started.local_addr().unwrap().port().to_string(),
        )
        .replace(
            "RELEASE_BG_PORT",
            &release_bg.local_addr().unwrap().port().to_string(),
        )
        .replace(
            "FINISH_REQ_PORT",
            &finish_req.local_addr().unwrap().port().to_string(),
        );

        let cfg = ProviderConfig {
            enabled: Some(true),
            driver: loomd_core::DriverKind::PiRpc,
            command: vec!["python3".into(), "-u".into(), "-c".into(), script],
            env: Default::default(),
            model: None,
            description: None,
        };
        let mut opts = SessionStartOptions::new(
            provider_name.clone(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        opts.emit_unsolicited_events = true;

        let (session, mut events_rx) =
            PiRpcDriver::default().start_session(&cfg, opts).await.unwrap();

        let (_bg_conn, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), bg_started.accept())
                .await
                .unwrap()
                .unwrap();
        let (release_bg_conn, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), release_bg.accept())
                .await
                .unwrap()
                .unwrap();

        // Arm the hook so the reader pauses after observing `pending_dispatches == 0`
        // and immediately BEFORE sending the background `TurnCompleted`.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        idle_completion_publish_hook_map()
            .lock()
            .unwrap()
            .insert(provider_name.clone(), (entered_tx, release_rx));

        // Let the background run finish; wait until the reader is paused at the exact boundary.
        drop(release_bg_conn);
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("reader did not pause before idle completion publish");
        })
        .await
        .unwrap();

        // Spawn the TUI's exact submit sequence on another worker thread while the reader
        // is paused between its zero-counter check and `reader_events.send(TurnCompleted)`.
        let submit_session = Arc::clone(&session);
        let registered = Arc::new(AtomicBool::new(false));
        let registered_flag = Arc::clone(&registered);
        let submit_task = tokio::spawn(async move {
            let reg = submit_session.prompt_epoch();
            let fut = submit_session.start_registered_prompt("user-req".to_owned(), reg);
            registered_flag.store(true, Ordering::Release);
            let mut drained_bg_completion = false;
            while let Ok(evt) = events_rx.try_recv() {
                if matches!(evt, RuntimeEvent::TurnCompleted { .. }) {
                    drained_bg_completion = true;
                }
            }
            (fut, events_rx, drained_bg_completion)
        });

        // Synchronous registration must wait on `prompt_phase` until the reader finishes
        // publishing the already-authorized background completion.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !registered.load(Ordering::Acquire),
            "start_registered_prompt must serialize with an in-flight idle completion publish"
        );

        // Release the reader to finish publishing the background completion and unlock.
        let _ = release_tx.send(());

        let (dispatch_fut, mut events_rx, drained_bg_completion) =
            tokio::time::timeout(std::time::Duration::from_secs(5), submit_task)
                .await
                .unwrap()
                .unwrap();
        assert!(
            drained_bg_completion,
            "the authorized background TurnCompleted must be drained before streaming starts"
        );

        let dispatch_task = tokio::spawn(dispatch_fut);
        let (finish_req_conn, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), finish_req.accept())
                .await
                .unwrap()
                .unwrap();
        let dispatch = tokio::time::timeout(std::time::Duration::from_secs(5), dispatch_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dispatch, PromptDispatch::Sent);

        // Confirm REQ_OPEN arrives and NO stray TurnCompleted arrives while the requested run is open.
        let mut saw_req_open = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !saw_req_open {
            let evt = tokio::time::timeout_at(deadline, events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            match evt {
                RuntimeEvent::TextDelta { ref text } if text.contains("REQ_OPEN") => {
                    saw_req_open = true;
                }
                RuntimeEvent::TurnCompleted { .. } => {
                    panic!("stray background TurnCompleted arrived after submission");
                }
                _ => {}
            }
        }
        let premature =
            tokio::time::timeout(std::time::Duration::from_millis(100), events_rx.recv()).await;
        assert!(
            premature.is_err(),
            "requested run must remain open until its own agent_end: {premature:?}"
        );

        drop(finish_req_conn);
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(RuntimeEvent::TurnCompleted { stop_reason, .. }) =
                    events_rx.recv().await
                {
                    break stop_reason;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(done, StopReason::EndTurn);

        let _ = session.close().await;
    }

    #[tokio::test]
    async fn standalone_compaction_waits_for_compaction_end_without_latching_run_active() {
        let compact_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let release_compact = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, threading

model = {'id': 'gpt-6.2-sol', 'provider': 'ai-router'}
compacting = False

def emit(x):
    print(json.dumps(x), flush=True)

def run_standalone_compaction():
    global compacting
    compacting = True
    emit({'type': 'compaction_start', 'reason': 'manual'})
    s = socket.create_connection(('127.0.0.1', COMPACT_START_PORT))
    s.close()
    s2 = socket.create_connection(('127.0.0.1', RELEASE_COMPACT_PORT))
    s2.recv(1)
    s2.close()
    compacting = False
    emit({'type': 'compaction_end', 'reason': 'manual', 'aborted': False, 'willRetry': False})

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'compact-standalone', 'thinkingLevel': 'medium',
                       'isStreaming': False, 'isCompacting': compacting}})
        threading.Thread(target=run_standalone_compaction, daemon=True).start()
    elif cmd == 'prompt':
        if compacting:
            emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': False,
                  'error': 'Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry.'})
            continue
        assert 'streamingBehavior' not in m, f"idle prompt after compaction must not send streamingBehavior: {m}"
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'disposition': 'started'}})
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'AFTER_COMPACT'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
        .replace(
            "COMPACT_START_PORT",
            &compact_started.local_addr().unwrap().port().to_string(),
        )
        .replace(
            "RELEASE_COMPACT_PORT",
            &release_compact.local_addr().unwrap().port().to_string(),
        );

        let cfg = ProviderConfig {
            enabled: Some(true),
            driver: loomd_core::DriverKind::PiRpc,
            command: vec!["python3".into(), "-u".into(), "-c".into(), script],
            env: Default::default(),
            model: None,
            description: None,
        };
        let opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        let (session, mut events_rx) = PiRpcDriver::default()
            .start_session(&cfg, opts)
            .await
            .unwrap();

        let (_start_conn, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), compact_started.accept())
                .await
                .unwrap()
                .unwrap();
        let (release_conn, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), release_compact.accept())
                .await
                .unwrap()
                .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let dispatch_session = Arc::clone(&session);
        let dispatch_task =
            tokio::spawn(async move { dispatch_session.dispatch_prompt("go").await });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !dispatch_task.is_finished(),
            "prompt must wait until compaction_end"
        );

        // Release compaction_end and confirm prompt dispatches cleanly as idle.
        drop(release_conn);
        let dispatch = tokio::time::timeout(std::time::Duration::from_secs(5), dispatch_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dispatch, PromptDispatch::Sent);

        let mut text = String::new();
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match events_rx.recv().await {
                    Some(RuntimeEvent::TextDelta { text: delta }) => text.push_str(&delta),
                    Some(RuntimeEvent::TurnCompleted { stop_reason, .. }) => break stop_reason,
                    Some(_) => {}
                    None => panic!("event stream closed before TurnCompleted"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(done, StopReason::EndTurn);
        assert_eq!(text, "AFTER_COMPACT");
        let _ = session.close().await;
    }

    #[tokio::test]
    async fn prompt_compaction_race_waits_for_compaction_end_and_retries() {
        let release_compact = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, threading

model = {'id': 'gpt-6.2-sol', 'provider': 'ai-router'}
compacting = False
rejected_once = False

def emit(x):
    print(json.dumps(x), flush=True)

def finish_compaction():
    global compacting
    s = socket.create_connection(('127.0.0.1', RELEASE_COMPACT_PORT))
    s.recv(1)
    s.close()
    compacting = False
    emit({'type': 'compaction_end', 'reason': 'manual', 'aborted': False, 'willRetry': False})

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'compact-race', 'thinkingLevel': 'medium',
                       'isStreaming': False, 'isCompacting': compacting}})
    elif cmd == 'prompt':
        if m['message'] == 'turn-1':
            emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
        elif m['message'] == 'turn-2' and not rejected_once:
            rejected_once = True
            compacting = True
            threading.Thread(target=finish_compaction, daemon=True).start()
            emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': False,
                  'error': 'Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry.'})
        else:
            assert not compacting, "retry must wait until compaction completes"
            assert 'streamingBehavior' not in m, f"idle post-compaction retry must not send streamingBehavior: {m}"
            emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'RETRIED_AFTER_COMPACT'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
        .replace(
            "RELEASE_COMPACT_PORT",
            &release_compact.local_addr().unwrap().port().to_string(),
        );

        let cfg = ProviderConfig {
            enabled: Some(true),
            driver: loomd_core::DriverKind::PiRpc,
            command: vec!["python3".into(), "-u".into(), "-c".into(), script],
            env: Default::default(),
            model: None,
            description: None,
        };
        let opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        let (session, mut events_rx) = PiRpcDriver::default()
            .start_session(&cfg, opts)
            .await
            .unwrap();

        // Turn 1 establishes `uses_agent_settled = true`.
        assert_eq!(
            session.dispatch_prompt("turn-1").await.unwrap(),
            PromptDispatch::Sent
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !matches!(
                events_rx.recv().await,
                Some(RuntimeEvent::TurnCompleted { .. })
            ) {}
        })
        .await
        .unwrap();

        // Turn 2 hits the same-tick compaction rejection before any compaction_start event.
        let dispatch_session = Arc::clone(&session);
        let dispatch_task =
            tokio::spawn(async move { dispatch_session.dispatch_prompt("turn-2").await });
        let (release_conn, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), release_compact.accept())
                .await
                .unwrap()
                .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !dispatch_task.is_finished(),
            "prompt retry must wait until compaction_end"
        );

        drop(release_conn);
        let dispatch = tokio::time::timeout(std::time::Duration::from_secs(5), dispatch_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dispatch, PromptDispatch::Sent);

        let mut text = String::new();
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match events_rx.recv().await {
                    Some(RuntimeEvent::TextDelta { text: delta }) => text.push_str(&delta),
                    Some(RuntimeEvent::TurnCompleted { stop_reason, .. }) => break stop_reason,
                    Some(_) => {}
                    None => panic!("event stream closed before TurnCompleted"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(done, StopReason::EndTurn);
        assert_eq!(text, "RETRIED_AFTER_COMPACT");
        let _ = session.close().await;
    }
}
