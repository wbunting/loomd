use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use loomd_core::{
    ApprovalDecision, ApprovalMode, ApprovalOption, ApprovalOptionKind, ApprovalRequest, CoreError,
    DriverCapabilities, DriverSession, McpServerSpec, ModelInfo, ProviderConfig, ProviderDriver,
    Result, RuntimeEvent, SessionStartOptions, StopReason, ThinkingLevel, ToolCallStatus,
    UsageStats,
};
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::process::Child;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};

use crate::process::{shutdown_child, spawn_line_process};

type CodexPendingMap =
    Arc<Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>>>;

/// Native `OpenAI` Codex CLI `app-server` stdio JSON-RPC driver.
#[derive(Debug, Default)]
pub struct CodexDriver;

pub struct CodexSession {
    provider_name: String,
    thread_id: RwLock<Option<String>>,
    active_turn_id: Arc<RwLock<Option<String>>>,
    current_model: RwLock<Option<String>>,
    thinking_level: RwLock<Option<ThinkingLevel>>,
    pending_system_context: Mutex<Option<String>>,
    next_id: AtomicU64,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending_rpc: CodexPendingMap,
    pending_approvals: Arc<Mutex<HashMap<String, Value>>>,
    child: Arc<Mutex<Child>>,
}

impl CodexSession {
    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_rpc.lock().await.insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.stdin_tx
            .send(payload.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })?;

        let result = rx.await.map_err(|_| CoreError::ProcessExited {
            provider: self.provider_name.clone(),
            detail: format!("codex exited before responding to {method}"),
        })?;
        result.map_err(|message| CoreError::Protocol {
            provider: self.provider_name.clone(),
            message,
        })
    }
}

#[async_trait]
impl ProviderDriver for CodexDriver {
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
            .ok_or_else(|| CoreError::Config("Codex provider command is empty".to_owned()))?;
        let mut args = provider_cfg.command[1..].to_vec();
        if args.is_empty() {
            args.push("app-server".to_owned());
        }
        // Inject stdio MCP servers via Codex's `-c mcp_servers.<name>=...` config override.
        let mut mcp_prefix_args = Vec::new();
        for srv in &opts.mcp_servers {
            mcp_prefix_args.push("-c".to_owned());
            mcp_prefix_args.push(format_codex_mcp_override(srv));
        }
        if !mcp_prefix_args.is_empty() {
            mcp_prefix_args.extend(args);
            args = mcp_prefix_args;
        }

        let spawned = spawn_line_process(
            &opts.provider_name,
            program,
            &args,
            &opts.cwd,
            &provider_cfg.env,
        )?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let pending_rpc: Arc<
            Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>>,
        > = Arc::new(Mutex::new(HashMap::new()));
        let pending_approvals: Arc<Mutex<HashMap<String, Value>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let active_turn_id = Arc::new(RwLock::new(None));

        let reader_rpc = Arc::clone(&pending_rpc);
        let reader_approvals = Arc::clone(&pending_approvals);
        let reader_turn = Arc::clone(&active_turn_id);
        let reader_stdin = spawned.stdin_tx.clone();
        let reader_events = events_tx.clone();
        let approval_mode = opts.approval;

        tokio::spawn(async move {
            let mut lines = spawned.stdout.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                let has_method = msg.get("method").and_then(Value::as_str).is_some();
                let has_id = msg.get("id").is_some_and(|v| !v.is_null());

                if has_id && !has_method {
                    if let Some(id) = msg.get("id").and_then(Value::as_u64)
                        && let Some(tx) = reader_rpc.lock().await.remove(&id)
                    {
                        if let Some(err) = msg.get("error") {
                            let err_msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex RPC error")
                                .to_owned();
                            let _ = tx.send(Err(err_msg));
                        } else {
                            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                    continue;
                }

                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    if has_id {
                        let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);
                        handle_codex_server_request(
                            approval_mode,
                            rpc_id,
                            method,
                            &params,
                            &reader_stdin,
                            &reader_approvals,
                            &reader_events,
                        )
                        .await;
                    } else {
                        handle_codex_notification(method, &params, &reader_turn, &reader_events)
                            .await;
                    }
                }
            }

            let mut pending = reader_rpc.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err("codex app-server closed stdout".to_owned()));
            }
        });

        let session = Arc::new(CodexSession {
            provider_name: opts.provider_name.clone(),
            thread_id: RwLock::new(None),
            active_turn_id,
            current_model: RwLock::new(opts.model.clone()),
            thinking_level: RwLock::new(opts.thinking_level.or(Some(ThinkingLevel::High))),
            pending_system_context: Mutex::new(opts.system_context.clone()),
            next_id: AtomicU64::new(1),
            stdin_tx: spawned.stdin_tx,
            pending_rpc,
            pending_approvals,
            child: spawned.child,
        });

        // 1. Initialize handshake
        let _ = session
            .rpc_call(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "loomd",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {
                        "experimentalApi": true
                    }
                }),
            )
            .await?;

        let (approval_policy, sandbox) = match opts.approval {
            ApprovalMode::Ask | ApprovalMode::AutoEdit => ("on-request", "workspace-write"),
            ApprovalMode::Yolo => ("never", "danger-full-access"),
            ApprovalMode::Plan => ("untrusted", "read-only"),
        };

        let cwd_str = opts.cwd.to_string_lossy().into_owned();
        let mut start_params = json!({
            "cwd": cwd_str,
            "approvalPolicy": approval_policy,
            "sandbox": sandbox
        });
        if let Some(ref model) = opts.model
            && let Some(obj) = start_params.as_object_mut()
        {
            obj.insert("model".to_owned(), Value::String(model.clone()));
        }

        // 2. Resume or start thread
        let thread_result = if let Some(ref resume_id) = opts.resume_native_id {
            let mut resume_params = start_params.clone();
            if let Some(obj) = resume_params.as_object_mut() {
                obj.insert("threadId".to_owned(), Value::String(resume_id.clone()));
            }
            match session.rpc_call("thread/resume", resume_params).await {
                Ok(val) => val,
                Err(_) => session.rpc_call("thread/start", start_params).await?,
            }
        } else {
            session.rpc_call("thread/start", start_params).await?
        };

        let tid = thread_result
            .pointer("/thread/id")
            .or_else(|| thread_result.get("threadId"))
            .and_then(Value::as_str)
            .ok_or_else(|| CoreError::Protocol {
                provider: opts.provider_name.clone(),
                message: format!("codex thread/start missing thread.id: {thread_result}"),
            })?
            .to_owned();
        *session.thread_id.write().await = Some(tid.clone());

        let _ = events_tx.send(RuntimeEvent::SessionStarted {
            provider: opts.provider_name,
            native_session_id: Some(tid),
            model: session.current_model.read().await.clone(),
        });

        Ok((session, events_rx))
    }
}

#[async_trait]
impl DriverSession for CodexSession {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn native_session_id(&self) -> Option<String> {
        self.thread_id.try_read().ok().and_then(|g| g.clone())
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
        let tid = self
            .thread_id
            .read()
            .await
            .clone()
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: "codex thread not initialized".to_owned(),
            })?;

        let effective_prompt = match self.pending_system_context.lock().await.take() {
            Some(ctx) if !ctx.trim().is_empty() => {
                format!("<loomd_context>\n{ctx}\n</loomd_context>\n\n{prompt}")
            }
            _ => prompt.to_owned(),
        };

        let mut params = json!({
            "threadId": tid,
            "input": [{ "type": "text", "text": effective_prompt }]
        });
        if let Some(model) = self.current_model.read().await.clone()
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("model".to_owned(), Value::String(model));
        }
        if let Some(level) = *self.thinking_level.read().await
            && let Some(effort) = codex_effort_for_thinking(level)
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("effort".to_owned(), Value::String(effort.to_owned()));
        }

        let res = self.rpc_call("turn/start", params).await?;
        if let Some(turn_id) = res.pointer("/turn/id").and_then(Value::as_str) {
            *self.active_turn_id.write().await = Some(turn_id.to_owned());
        }
        Ok(())
    }

    async fn interrupt(&self) -> Result<()> {
        if let (Some(tid), Some(turn_id)) = (
            self.thread_id.read().await.clone(),
            self.active_turn_id.read().await.clone(),
        ) {
            let _ = self
                .rpc_call(
                    "turn/interrupt",
                    json!({ "threadId": tid, "turnId": turn_id }),
                )
                .await;
        }
        Ok(())
    }

    async fn respond_approval(&self, request_id: &str, decision: ApprovalDecision) -> Result<()> {
        let rpc_id = self
            .pending_approvals
            .lock()
            .await
            .remove(request_id)
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: format!("unknown Codex approval request '{request_id}'"),
            })?;

        let decision_str = match decision {
            ApprovalDecision::AllowOnce { .. } => "accept",
            ApprovalDecision::AllowSession { .. } => "acceptForSession",
            ApprovalDecision::Deny { .. } | ApprovalDecision::Cancel => "decline",
        };
        let resp = json!({
            "id": rpc_id,
            "result": { "decision": decision_str }
        });
        self.stdin_tx
            .send(resp.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        *self.current_model.write().await = Some(model.to_owned());
        Ok(())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        if let Ok(res) = self.rpc_call("model/list", json!({})).await {
            let arr = res
                .get("data")
                .or_else(|| res.get("models"))
                .and_then(Value::as_array);
            if let Some(items) = arr {
                let mut out = Vec::new();
                for m in items {
                    if let Some(id) = m
                        .get("id")
                        .or_else(|| m.get("model"))
                        .and_then(Value::as_str)
                    {
                        let name = m
                            .get("displayName")
                            .or_else(|| m.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or(id)
                            .to_owned();
                        out.push(ModelInfo {
                            id: id.to_owned(),
                            name,
                            provider: Some("openai".to_owned()),
                            context_window: m
                                .get("contextWindow")
                                .or_else(|| m.get("modelContextWindow"))
                                .and_then(Value::as_u64),
                            supports_reasoning: Some(true),
                        });
                    }
                }
                if !out.is_empty() {
                    return Ok(out);
                }
            }
        }
        Ok(Vec::new())
    }

    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        self.thinking_level.try_read().ok().and_then(|g| *g)
    }

    async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
        *self.thinking_level.write().await = Some(level);
        Ok(())
    }

    async fn available_thinking_levels(&self) -> Result<Vec<ThinkingLevel>> {
        Ok(vec![
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Xhigh,
        ])
    }

    async fn steer(&self, prompt: &str) -> Result<()> {
        let tid = self
            .thread_id
            .read()
            .await
            .clone()
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: "codex thread not initialized".to_owned(),
            })?;
        let turn_id = self.active_turn_id.read().await.clone();
        let mut params = json!({
            "threadId": tid,
            "input": [{ "type": "text", "text": prompt }]
        });
        if let Some(turn_id) = turn_id
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("expectedTurnId".to_owned(), Value::String(turn_id));
        }
        let _ = self.rpc_call("turn/steer", params).await?;
        Ok(())
    }

    async fn compact(&self, _instructions: Option<&str>) -> Result<Option<String>> {
        let tid = self
            .thread_id
            .read()
            .await
            .clone()
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: "codex thread not initialized".to_owned(),
            })?;
        let _ = self
            .rpc_call("thread/compact/start", json!({ "threadId": tid }))
            .await?;
        Ok(Some("Started Codex thread compaction.".to_owned()))
    }

    async fn close(&self) -> Result<()> {
        shutdown_child(&self.child).await;
        Ok(())
    }
}

fn codex_effort_for_thinking(level: ThinkingLevel) -> Option<&'static str> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal | ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High => Some("high"),
        ThinkingLevel::Xhigh | ThinkingLevel::Max => Some("xhigh"),
    }
}

async fn handle_codex_server_request(
    approval_mode: ApprovalMode,
    rpc_id: Value,
    method: &str,
    params: &Value,
    stdin_tx: &mpsc::UnboundedSender<String>,
    pending_approvals: &Arc<Mutex<HashMap<String, Value>>>,
    events_tx: &mpsc::UnboundedSender<RuntimeEvent>,
) {
    let is_approval = matches!(
        method,
        "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval"
    );
    if !is_approval {
        let resp = json!({
            "id": rpc_id,
            "error": { "code": -32601, "message": format!("unsupported method {method}") }
        });
        let _ = stdin_tx.send(resp.to_string());
        return;
    }

    let auto = match approval_mode {
        ApprovalMode::Yolo => Some("accept"),
        ApprovalMode::Plan => Some("decline"),
        ApprovalMode::AutoEdit if method == "item/fileChange/requestApproval" => Some("accept"),
        ApprovalMode::Ask | ApprovalMode::AutoEdit => None,
    };

    if let Some(decision) = auto {
        let _ = stdin_tx.send(
            json!({
                "id": rpc_id,
                "result": { "decision": decision }
            })
            .to_string(),
        );
        return;
    }

    let req_id = format!("codex-req-{}", uuid::Uuid::new_v4());
    pending_approvals
        .lock()
        .await
        .insert(req_id.clone(), rpc_id);

    let title = match method {
        "item/commandExecution/requestApproval" => "Approve Codex command execution",
        "item/fileChange/requestApproval" => "Approve Codex file edit",
        _ => "Approve Codex permission request",
    };

    let _ = events_tx.send(RuntimeEvent::ApprovalRequested(ApprovalRequest {
        request_id: req_id,
        title: title.to_owned(),
        tool_name: Some(method.to_owned()),
        detail: Some(params.to_string()),
        raw_input: Some(params.clone()),
        options: vec![
            ApprovalOption {
                id: "accept".to_owned(),
                label: "Allow once".to_owned(),
                kind: ApprovalOptionKind::AllowOnce,
            },
            ApprovalOption {
                id: "acceptForSession".to_owned(),
                label: "Allow for session".to_owned(),
                kind: ApprovalOptionKind::AllowAlways,
            },
            ApprovalOption {
                id: "decline".to_owned(),
                label: "Deny".to_owned(),
                kind: ApprovalOptionKind::RejectOnce,
            },
        ],
    }));
}

async fn handle_codex_notification(
    method: &str,
    params: &Value,
    active_turn_id: &Arc<RwLock<Option<String>>>,
    events_tx: &mpsc::UnboundedSender<RuntimeEvent>,
) {
    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                let _ = events_tx.send(RuntimeEvent::TextDelta {
                    text: delta.to_owned(),
                });
            }
        }
        "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                let _ = events_tx.send(RuntimeEvent::ThinkingDelta {
                    text: delta.to_owned(),
                });
            }
        }
        "item/started" | "item/completed" => {
            if let Some(item) = params.get("item") {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if matches!(
                    item_type,
                    "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch"
                ) {
                    let id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("item")
                        .to_owned();
                    let status = if method == "item/started" {
                        ToolCallStatus::InProgress
                    } else if item.get("status").and_then(Value::as_str) == Some("failed") {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    };
                    let title = item
                        .get("command")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("tool").and_then(Value::as_str))
                        .unwrap_or(item_type)
                        .to_owned();
                    let output = item
                        .get("aggregatedOutput")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let _ = events_tx.send(RuntimeEvent::ToolCall {
                        id,
                        title,
                        kind: Some(item_type.to_owned()),
                        status,
                        input: Some(item.clone()),
                        output,
                    });
                }
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(tu) = params.get("tokenUsage") {
                let last = tu.get("last").or_else(|| tu.get("total"));
                let input_tokens = last.and_then(|u| u.get("inputTokens")).and_then(Value::as_u64);
                let output_tokens = last.and_then(|u| u.get("outputTokens")).and_then(Value::as_u64);
                let cache_read_tokens = last
                    .and_then(|u| u.get("cachedInputTokens"))
                    .and_then(Value::as_u64);
                let context_tokens = last
                    .and_then(|u| u.get("totalTokens"))
                    .and_then(Value::as_u64);
                let context_window = tu.get("modelContextWindow").and_then(Value::as_u64);
                let _ = events_tx.send(RuntimeEvent::Usage(UsageStats {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens: None,
                    cost_usd: None,
                    context_tokens,
                    context_window,
                }));
            }
        }
        "turn/completed" => {
            *active_turn_id.write().await = None;
            let status = params
                .pointer("/turn/status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            if let Some(err) = params
                .pointer("/turn/error/message")
                .and_then(Value::as_str)
            {
                let _ = events_tx.send(RuntimeEvent::Error {
                    message: err.to_owned(),
                    fatal: false,
                });
            }
            let stop_reason = match status {
                "interrupted" => StopReason::Cancelled,
                "failed" => StopReason::Error,
                _ => StopReason::EndTurn,
            };
            let _ = events_tx.send(RuntimeEvent::TurnCompleted {
                stop_reason,
                usage: None,
            });
        }
        _ => {}
    }
}

fn format_codex_mcp_override(srv: &McpServerSpec) -> String {
    let safe_name: String = srv
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let args_toml: Vec<String> = srv.args.iter().map(|a| toml_quote(a)).collect();
    let env_toml: Vec<String> = srv
        .env
        .iter()
        .map(|(k, v)| format!("{}={}", toml_quote(k), toml_quote(v)))
        .collect();
    let mut fields = vec![
        format!("command={}", toml_quote(&srv.command)),
        format!("args=[{}]", args_toml.join(",")),
    ];
    if !env_toml.is_empty() {
        fields.push(format!("env={{{}}}", env_toml.join(",")));
    }
    format!("mcp_servers.{safe_name}={{{}}}", fields.join(","))
}

fn toml_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}
