use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use loomd_core::{
    ApprovalDecision, ApprovalMode, ApprovalOption, ApprovalOptionKind, ApprovalRequest, CoreError,
    DriverCapabilities, DriverSession, ModelInfo, ProviderConfig, ProviderDriver, Result,
    RuntimeEvent, SessionStartOptions, SlashCommandInfo, StopReason, ThinkingLevel, ToolCallStatus,
    UiDialogKind, UiDialogRequest, UiDialogResponse, UiWidgetPlacement, UsageStats,
};
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::process::Child;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};

use crate::process::{shutdown_child, spawn_line_process};

struct PendingPiRpc {
    is_prompt: bool,
    reply: oneshot::Sender<std::result::Result<Value, String>>,
}

type PiPendingMap = Arc<Mutex<Option<HashMap<String, PendingPiRpc>>>>;

fn is_pi_already_processing_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("already processing") && lower.contains("streamingbehavior")
}

/// Native Pi Coding Agent JSONL RPC driver (`pi --mode rpc`).
#[derive(Debug, Default)]
pub struct PiRpcDriver;

pub struct PiRpcSession {
    provider_name: String,
    approval_mode: Arc<std::sync::RwLock<ApprovalMode>>,
    session_id: RwLock<Option<String>>,
    current_model: RwLock<Option<String>>,
    thinking_level: RwLock<Option<ThinkingLevel>>,
    context_window: Arc<RwLock<Option<u64>>>,
    run_active: Arc<AtomicBool>,
    uses_agent_settled: Arc<AtomicBool>,
    next_id: AtomicU64,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending_rpc: PiPendingMap,
    child: Arc<Mutex<Child>>,
}

impl PiRpcSession {
    async fn rpc_command(&self, mut cmd: Value) -> Result<Value> {
        let is_prompt = cmd.get("type").and_then(Value::as_str) == Some("prompt");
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
            .insert(
                id,
                PendingPiRpc {
                    is_prompt,
                    reply: tx,
                },
            );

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
        let reader_stdin = spawned.stdin_tx.clone();
        let reader_provider = opts.provider_name.clone();
        let approval_mode = Arc::new(std::sync::RwLock::new(opts.approval));
        let reader_approval = Arc::clone(&approval_mode);
        let emit_unsolicited = opts.emit_unsolicited_events;
        let run_active = Arc::new(AtomicBool::new(false));
        let reader_run_active = Arc::clone(&run_active);
        let uses_agent_settled_flag = Arc::new(AtomicBool::new(false));
        let reader_uses_agent_settled = Arc::clone(&uses_agent_settled_flag);

        tokio::spawn(async move {
            let mut lines = spawned.stdout.lines();
            let mut last_usage: Option<UsageStats> = None;
            let mut uses_agent_settled = false;
            let mut active_prompt = false;
            let mut emitted_for_last_agent_end = false;
            let mut pending_stop_reason: Option<StopReason> = None;
            let mut pending_error_message: Option<String> = None;

            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or_default();
                let forward_turn_events = emit_unsolicited || active_prompt;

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
                                if pending.is_prompt {
                                    match data.get("disposition").and_then(Value::as_str) {
                                        Some("handled") => {
                                            uses_agent_settled = true;
                                            reader_uses_agent_settled
                                                .store(true, Ordering::Release);
                                            let _ = reader_events.send(
                                                RuntimeEvent::TurnCompleted {
                                                    stop_reason: StopReason::EndTurn,
                                                    usage: None,
                                                },
                                            );
                                        }
                                        Some(_) => {
                                            uses_agent_settled = true;
                                            reader_uses_agent_settled
                                                .store(true, Ordering::Release);
                                            reader_run_active.store(true, Ordering::Release);
                                            active_prompt = true;
                                            emitted_for_last_agent_end = false;
                                            pending_stop_reason = None;
                                            pending_error_message = None;
                                            last_usage = None;
                                        }
                                        None => {
                                            reader_run_active.store(true, Ordering::Release);
                                            active_prompt = true;
                                            emitted_for_last_agent_end = false;
                                            pending_stop_reason = None;
                                            pending_error_message = None;
                                            last_usage = None;
                                        }
                                    }
                                }
                                let _ = pending.reply.send(Ok(data));
                            } else {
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
                        reader_run_active.store(true, Ordering::Release);
                        emitted_for_last_agent_end = false;
                        pending_stop_reason = None;
                        pending_error_message = None;
                    }
                    "compaction_start" => {
                        reader_run_active.store(true, Ordering::Release);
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
                        handle_pi_extension_ui(
                            *reader_approval.read().unwrap(),
                            forward_turn_events,
                            &msg,
                            &reader_stdin,
                            &reader_events,
                        );
                    }
                    "message_update" => {
                        if forward_turn_events
                            && let Some(evt) = msg.get("assistantMessageEvent")
                        {
                            let evt_type =
                                evt.get("type").and_then(Value::as_str).unwrap_or_default();
                            match evt_type {
                                "text_delta" => {
                                    if let Some(delta) = evt.get("delta").and_then(Value::as_str)
                                        && !delta.is_empty()
                                    {
                                        let _ = reader_events.send(RuntimeEvent::TextDelta {
                                            text: delta.to_owned(),
                                        });
                                    }
                                }
                                "thinking_delta" => {
                                    if let Some(delta) = evt.get("delta").and_then(Value::as_str)
                                        && !delta.is_empty()
                                    {
                                        let _ = reader_events.send(RuntimeEvent::ThinkingDelta {
                                            text: delta.to_owned(),
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "tool_execution_start" => {
                        if forward_turn_events {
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
                            let _ = reader_events.send(RuntimeEvent::ToolCall {
                                id,
                                title: title.clone(),
                                kind: Some(title),
                                status: ToolCallStatus::InProgress,
                                input: msg.get("args").cloned(),
                                output: None,
                            });
                        }
                    }
                    "tool_execution_end" => {
                        if forward_turn_events {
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
                            let is_error =
                                msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                            let output = msg.get("result").and_then(extract_pi_tool_output);
                            let _ = reader_events.send(RuntimeEvent::ToolCall {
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
                            });
                        }
                    }
                    "turn_end" => {
                        if forward_turn_events
                            && let Some(u) = msg.pointer("/message/usage")
                        {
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
                            let _ = reader_events.send(RuntimeEvent::Usage(stats.clone()));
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
                            reader_run_active.store(false, Ordering::Release);
                            emitted_for_last_agent_end = true;
                            let usage = last_usage.take();
                            if forward_turn_events {
                                if let Some(message) = error_message {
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
                            active_prompt = false;
                        }
                    }
                    "agent_settled" => {
                        uses_agent_settled = true;
                        reader_uses_agent_settled.store(true, Ordering::Release);
                        reader_run_active.store(false, Ordering::Release);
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
                        if !emitted_for_last_agent_end && forward_turn_events {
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
                        emitted_for_last_agent_end = false;
                        active_prompt = false;
                    }
                    _ => {
                        tracing::trace!(provider = %reader_provider, %msg_type, "pi event");
                    }
                }
            }

            // Atomically close the table: fail pending requests and reject new ones after EOF.
            reader_rpc.lock().await.take();
        });

        let session = Arc::new(PiRpcSession {
            provider_name: opts.provider_name.clone(),
            approval_mode,
            session_id: RwLock::new(opts.resume_native_id.clone()),
            current_model: RwLock::new(opts.model.clone()),
            thinking_level: RwLock::new(opts.thinking_level),
            context_window,
            run_active,
            uses_agent_settled: uses_agent_settled_flag,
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
            if state.get("isStreaming").and_then(Value::as_bool) == Some(true)
                || state.get("isCompacting").and_then(Value::as_bool) == Some(true)
            {
                session.run_active.store(true, Ordering::Release);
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

    async fn send_prompt(&self, prompt: &str) -> Result<()> {
        let mut cmd = json!({
            "type": "prompt",
            "message": prompt
        });
        if self.run_active.load(Ordering::Acquire) {
            cmd["streamingBehavior"] = Value::String("followUp".to_owned());
        }
        match self.rpc_command(cmd).await {
            Ok(_) => Ok(()),
            Err(CoreError::Protocol { ref message, .. })
                if is_pi_already_processing_error(message) =>
            {
                let _ = self
                    .rpc_command(json!({
                        "type": "prompt",
                        "message": prompt,
                        "streamingBehavior": "followUp"
                    }))
                    .await?;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn interrupt(&self) -> Result<()> {
        if self.uses_agent_settled.load(Ordering::Acquire) {
            let clear_id = format!("pi-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
            let _ = self.stdin_tx.send(
                json!({
                    "id": clear_id,
                    "type": "clear_queue"
                })
                .to_string(),
            );
        }
        let _ = self.rpc_command(json!({ "type": "abort" })).await;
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
