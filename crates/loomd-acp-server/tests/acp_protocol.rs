use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loomd_acp_server::{AcpServerOptions, serve_io};
use loomd_core::{
    ApprovalDecision, ApprovalMode, ApprovalOption, ApprovalOptionKind, ApprovalRequest, Config,
    DriverCapabilities, DriverFactory, DriverSession, ModelInfo, ProviderConfig, Result,
    RuntimeEvent, SessionStartOptions, StopReason, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc};

#[derive(Default)]
struct SlowDiscovery {
    turn_received: tokio::sync::Notify,
    turn_ack: tokio::sync::Notify,
    approval_staged: tokio::sync::Notify,
    pause_native: AtomicBool,
    pause_effort_confirmation: AtomicBool,
    unsent: AtomicBool,
    stop_unsent: tokio::sync::Notify,
    claude_starts: std::sync::atomic::AtomicUsize,
    claude_closed: AtomicBool,
    pause_next: AtomicBool,
    trigger: std::sync::Mutex<Option<tokio::sync::watch::Sender<u64>>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    closing: tokio::sync::Notify,
    allow_close: tokio::sync::Notify,
}
struct MockSession {
    child_yolo: AtomicBool,
    stopped: AtomicBool,
    discovery: Option<Arc<SlowDiscovery>>,
    provider: String,
    model: Mutex<Option<String>>,
    effort: Mutex<String>,
    change_on_read: AtomicBool,
    events_tx: mpsc::UnboundedSender<RuntimeEvent>,
    approved: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    config_changes: tokio::sync::watch::Sender<u64>,
}

#[async_trait]
impl DriverSession for MockSession {
    fn provider_name(&self) -> &str {
        &self.provider
    }

    fn native_session_id(&self) -> Option<String> {
        Some(format!("native-{}", self.provider))
    }

    fn current_model(&self) -> Option<String> {
        self.model.try_lock().ok().and_then(|g| g.clone())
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

    async fn dispatch_prompt(&self, prompt: &str) -> Result<loomd_core::driver::PromptDispatch> {
        if prompt.ends_with("cancel during prep")
            && let Some(sync) = &self.discovery
        {
            sync.unsent.store(true, Ordering::SeqCst);
            sync.entered.notify_one();
            sync.stop_unsent.notified().await;
            return Ok(loomd_core::driver::PromptDispatch::CancelledBeforeSend);
        }
        self.send_prompt(prompt).await?;
        Ok(loomd_core::driver::PromptDispatch::Sent)
    }
    async fn send_prompt(&self, prompt: &str) -> Result<()> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(loomd_core::CoreError::Config("driver stopped".into()));
        }
        let tx = self.events_tx.clone();
        let provider = self.provider.clone();
        let prompt_owned = prompt.to_owned();

        if self.provider == "codex"
            && prompt == "delayed instruction"
            && let Some(sync) = &self.discovery
        {
            sync.turn_received.notify_one();
            sync.turn_ack.notified().await;
            tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            })
            .unwrap();
            return Ok(());
        }
        if prompt == "wait for cancel" {
            let _ = tx.send(RuntimeEvent::TextDelta {
                text: "waiting".into(),
            });
            return Ok(());
        }
        if self.provider == "claude"
            && self.discovery.is_some()
            && prompt.contains("hold discovery")
        {
            return Ok(());
        }
        if self.provider == "codex" && (prompt == "failover" || prompt == "hold discovery") {
            return Err(loomd_core::CoreError::Config("quota exhausted".into()));
        }
        if prompt == "reject requested model" {
            tx.send(RuntimeEvent::Error {
                message: "400: model_not_found".into(),
                fatal: false,
            })
            .unwrap();
            tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Error,
                usage: None,
            })
            .unwrap();
            return Ok(());
        }
        let probe = prompt_owned.contains("probe actual policy");
        if probe && self.child_yolo.load(Ordering::SeqCst) {
            return self
                .respond_approval("probe", ApprovalDecision::AllowOnce { option_id: None })
                .await;
        }
        if probe || prompt_owned.trim() == "NEED_APPROVAL" {
            let _ = tx.send(RuntimeEvent::ToolCall {
                id: "tc-1".to_owned(),
                title: "bash".to_owned(),
                kind: Some("execute".to_owned()),
                status: ToolCallStatus::Pending,
                input: Some(json!({ "cmd": "echo hi" })),
                output: None,
            });
            let _ = tx.send(RuntimeEvent::ApprovalRequested(ApprovalRequest {
                request_id: "req-1".to_owned(),
                title: "Run shell command".to_owned(),
                tool_name: Some("execute".to_owned()),
                detail: Some("echo hi".to_owned()),
                raw_input: Some(json!({ "cmd": "echo hi" })),
                options: vec![
                    ApprovalOption {
                        id: "allow_once".to_owned(),
                        label: "Allow once".to_owned(),
                        kind: ApprovalOptionKind::AllowOnce,
                    },
                    ApprovalOption {
                        id: "reject_once".to_owned(),
                        label: "Deny".to_owned(),
                        kind: ApprovalOptionKind::RejectOnce,
                    },
                ],
            }));
            return Ok(());
        }

        let _ = tx.send(RuntimeEvent::ThinkingDelta {
            text: "analyzing".to_owned(),
        });
        let _ = tx.send(RuntimeEvent::TextDelta {
            text: format!("[{provider}] echo: {prompt_owned}"),
        });
        let _ = tx.send(RuntimeEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            usage: None,
        });
        Ok(())
    }

    async fn follow_up(&self, _: &str) -> Result<()> {
        panic!("must not forward to a retiring child");
    }
    async fn interrupt(&self) -> Result<()> {
        if let Some(sync) = &self.discovery
            && sync.unsent.swap(false, Ordering::SeqCst)
        {
            sync.stop_unsent.notify_one();
            return Ok(());
        }
        self.interrupted.store(true, Ordering::SeqCst);
        let _ = self.events_tx.send(RuntimeEvent::TurnCompleted {
            stop_reason: StopReason::Cancelled,
            usage: None,
        });
        Ok(())
    }

    async fn respond_approval(&self, _request_id: &str, decision: ApprovalDecision) -> Result<()> {
        let allowed = matches!(
            decision,
            ApprovalDecision::AllowOnce { .. } | ApprovalDecision::AllowSession { .. }
        );
        self.approved.store(allowed, Ordering::SeqCst);
        let _ = self.events_tx.send(RuntimeEvent::ToolCall {
            id: "tc-1".to_owned(),
            title: "bash".to_owned(),
            kind: Some("execute".to_owned()),
            status: if allowed {
                ToolCallStatus::Completed
            } else {
                ToolCallStatus::Failed
            },
            input: None,
            output: Some(if allowed { "hi" } else { "denied" }.to_owned()),
        });
        let _ = self.events_tx.send(RuntimeEvent::TextDelta {
            text: if allowed { "APPROVED_OK" } else { "DENIED_OK" }.to_owned(),
        });
        let _ = self.events_tx.send(RuntimeEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            usage: None,
        });
        Ok(())
    }

    fn prepare_approval_write(
        self: Arc<Self>,
        mode: ApprovalMode,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        if mode == ApprovalMode::Ask
            && let Some(sync) = &self.discovery
        {
            sync.approval_staged.notify_one();
        }
        Box::pin(async move { self.set_approval_mode(mode).await })
    }
    async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
        if mode == ApprovalMode::Yolo
            && let Some(sync) = &self.discovery
            && sync.pause_native.swap(false, Ordering::SeqCst)
        {
            sync.entered.notify_one();
            sync.release.notified().await;
        }
        self.child_yolo
            .store(mode == ApprovalMode::Yolo, Ordering::SeqCst);
        if mode == ApprovalMode::Plan {
            return Err(loomd_core::CoreError::Config("mock rejected policy".into()));
        }
        self.approved
            .store(mode == ApprovalMode::Yolo, Ordering::SeqCst);
        Ok(())
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        *self.model.lock().await = Some(model.to_owned());
        Ok(())
    }

    fn config_option_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        (self.provider != "codex").then(|| self.config_changes.subscribe())
    }

    async fn config_options(&self) -> Result<Vec<Value>> {
        if matches!(self.provider.as_str(), "agy" | "pi")
            && let Some(sync) = &self.discovery
        {
            *sync.trigger.lock().unwrap() = Some(self.config_changes.clone());
            if sync.pause_next.swap(false, Ordering::SeqCst) {
                let effort = self.effort.lock().await.clone();
                sync.entered.notify_one();
                sync.release.notified().await;
                return Ok(vec![json!({"id":"effort","currentValue":effort})]);
            }
        }
        if self.provider == "claude"
            && let Some(sync) = &self.discovery
        {
            let mut effort = self.effort.lock().await;
            if effort.as_str() == "low" {
                sync.entered.notify_one();
                sync.release.notified().await;
                *effort = "high".into();
                self.config_changes.send_modify(|n| *n += 1);
                return Ok(vec![json!({"id":"effort","currentValue":"low"})]);
            }
        }
        if self.provider == "gemini" {
            return Err(loomd_core::CoreError::Config("catalog unavailable".into()));
        }
        if self.provider == "codex" {
            return Ok(Vec::new());
        }
        if self.change_on_read.swap(false, Ordering::SeqCst) {
            *self.model.lock().await = Some("pi/default".into());
            self.config_changes.send_modify(|n| *n += 1);
        }
        Ok(vec![
            json!({"id":"engine", "category":"model"}),
            json!({
                "id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
                "currentValue": self.effort.lock().await.clone(),
                "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]
            }),
        ])
    }

    async fn set_config_option(&self, id: &str, value: &Value) -> Result<()> {
        if id == "silent-effort" {
            *self.effort.lock().await = value.as_str().unwrap().to_owned();
            return Ok(());
        }
        if id == "preset" {
            *self.model.lock().await = value.as_str().map(str::to_string);
            return Ok(());
        }
        assert_eq!(id, "effort");
        *self.effort.lock().await = value.as_str().unwrap().to_owned();
        if let Some(sync) = &self.discovery
            && sync.pause_effort_confirmation.swap(false, Ordering::SeqCst)
        {
            sync.entered.notify_one();
            sync.release.notified().await;
        }
        self.config_changes
            .send_modify(|generation| *generation += 1);
        Ok(())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(vec![ModelInfo {
            id: format!("{}/default", self.provider),
            name: "Default".to_owned(),
            provider: Some(self.provider.clone()),
            context_window: None,
            supports_reasoning: None,
        }])
    }

    async fn close(&self) -> Result<()> {
        let mut model = self.model.lock().await;
        if model.as_deref() == Some("cannot-stop") {
            assert!(
                self.events_tx.is_closed(),
                "retired child can still queue late events"
            );
            *model = Some("now-stoppable".into());
            let _ = self.events_tx.send(RuntimeEvent::TextDelta {
                text: "late abandoned text".into(),
            });
            let _ = self.events_tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            });
            return Err(loomd_core::CoreError::Config("child cannot stop".into()));
        }
        if model.as_deref() == Some("pause-on-retire")
            && let Some(sync) = &self.discovery
        {
            sync.closing.notify_one();
            sync.allow_close.notified().await;
        }
        if self.provider == "claude"
            && let Some(sync) = &self.discovery
        {
            sync.claude_closed.store(true, Ordering::SeqCst);
        }
        self.stopped.store(true, Ordering::SeqCst);
        drop(model);
        if self.provider == "pi"
            && let Some(sync) = &self.discovery
        {
            sync.closing.notify_one();
            sync.allow_close.notified().await;
            self.interrupt().await?;
        }
        // Let any queued ranked retirement watcher run during child shutdown.
        tokio::task::yield_now().await;
        Ok(())
    }
}

#[derive(Default)]
struct MockFactory {
    discovery: Option<Arc<SlowDiscovery>>,
    fallback_on_next_setter_resume: AtomicBool,
    approved: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
}

#[async_trait]
impl DriverFactory for MockFactory {
    async fn start(
        &self,
        provider_name: &str,
        provider_cfg: &ProviderConfig,
        opts: SessionStartOptions,
    ) -> Result<(
        Arc<dyn DriverSession>,
        mpsc::UnboundedReceiver<RuntimeEvent>,
    )> {
        if matches!(provider_name, "pi" | "agy")
            && provider_cfg.command.first().is_some_and(|c| c == "python3")
        {
            return loomd_drivers::DefaultDriverFactory::default()
                .start(provider_name, provider_cfg, opts)
                .await;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(RuntimeEvent::SessionStarted {
            provider: provider_name.into(),
            model: opts.model.clone(),
            native_session_id: Some(format!("native-{provider_name}")),
        });
        if provider_name == "claude"
            && let Some(sync) = &self.discovery
        {
            sync.claude_starts.fetch_add(1, Ordering::SeqCst);
        }
        let session = Arc::new(MockSession {
            child_yolo: AtomicBool::new(opts.approval == ApprovalMode::Yolo),
            stopped: Default::default(),
            discovery: self.discovery.clone(),
            change_on_read: AtomicBool::new(opts.model.as_deref() == Some("change-on-read")),
            provider: provider_name.to_owned(),
            model: Mutex::new(
                if opts.resume_native_id.is_some()
                    && opts.model.as_deref() == Some("via-setter")
                    && self
                        .fallback_on_next_setter_resume
                        .swap(false, Ordering::SeqCst)
                {
                    Some("resumed-fallback".into())
                } else {
                    opts.model
                        .or_else(|| Some(format!("{provider_name}/default")))
                },
            ),
            effort: Mutex::new("low".into()),
            events_tx: tx,
            approved: Arc::clone(&self.approved),
            interrupted: Arc::clone(&self.interrupted),
            config_changes: tokio::sync::watch::channel(0u64).0,
        });
        Ok((session, rx))
    }
}

async fn send_json(w: &mut tokio::io::DuplexStream, val: &Value) {
    let mut line = val.to_string();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();
}

async fn read_json(r: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) -> Value {
    let line = tokio::time::timeout(std::time::Duration::from_secs(5), r.next_line())
        .await
        .expect("ACP message timed out")
        .unwrap()
        .expect("unexpected EOF");
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn acp_prompt_returns_rpc_error_when_named_provider_rejects_a_model() {
    let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
    let (server_w, client_r) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(serve_io(
        server_r,
        server_w,
        Config::default(),
        Arc::new(MockFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: PathBuf::from("/tmp"),
            ephemeral: true,
        },
    ));
    let mut lines = BufReader::new(client_r).lines();
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    assert!(read_json(&mut lines).await.get("result").is_some());
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
    )
    .await;
    let created = read_json(&mut lines).await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    for (id, prompt) in [(3, "reject requested model"), (4, "retry after failure")] {
        send_json(
            &mut client_w,
            &json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":sid,"prompt":prompt}}),
        )
        .await;
        loop {
            let msg = read_json(&mut lines).await;
            if msg["id"] == id {
                if id == 3 {
                    assert_eq!(msg["error"]["code"], -32000);
                    assert_eq!(msg["error"]["message"], "400: model_not_found");
                    assert!(msg.get("result").is_none());
                } else {
                    assert_eq!(msg["result"]["stopReason"], "end_turn");
                }
                break;
            }
        }
    }
    drop(client_w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn acp_server_full_protocol_permissions_and_handoff() {
    let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
    let (server_w, client_r) = tokio::io::duplex(64 * 1024);

    let approved = Arc::new(AtomicBool::new(false));
    let interrupted = Arc::new(AtomicBool::new(false));
    let factory: Arc<dyn DriverFactory> = Arc::new(MockFactory {
        discovery: None,
        fallback_on_next_setter_resume: Default::default(),
        approved: Arc::clone(&approved),
        interrupted: Arc::clone(&interrupted),
    });

    let server = tokio::spawn(serve_io(
        server_r,
        server_w,
        Config::default(),
        factory,
        AcpServerOptions {
            pinned_provider: Some("pi".to_owned()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: PathBuf::from("/tmp"),
            ephemeral: true,
        },
    ));

    let mut lines = BufReader::new(client_r).lines();

    // 1. initialize
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    let init = read_json(&mut lines).await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["agentInfo"]["name"], "loomd");

    // 2. session/new
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
    )
    .await;
    let created = read_json(&mut lines).await;
    let sid = created["result"]["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(created["result"]["modes"]["currentModeId"], "pi");
    for (method, params) in [
        (
            "session/set_mode",
            json!({"sessionId":sid,"modeId":"gemini"}),
        ),
        (
            "session/set_config_option",
            json!({"sessionId":sid,"configId":"provider","value":"gemini"}),
        ),
    ] {
        send_json(
            &mut client_w,
            &json!({"jsonrpc":"2.0","id":70,"method":method,"params":params}),
        )
        .await;
        let failed = read_json(&mut lines).await;
        assert_eq!(failed["id"], 70); // No mode change notification before the error.
        assert!(
            failed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("catalog unavailable")
        );
        send_json(&mut client_w,&json!({"jsonrpc":"2.0","id":71,"method":"session/prompt","params":{"sessionId":sid,"prompt":"still here"}})).await;
        let mut from_pi = false;
        loop {
            let msg = read_json(&mut lines).await;
            if msg["id"] == 71 {
                break;
            }
            from_pi |= msg["params"]["update"]["content"]["text"] == "[pi] echo: still here";
        }
        assert!(from_pi);
    }
    let effort = created["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "effort")
        .unwrap();
    assert_eq!(effort["currentValue"], "low");
    send_json(
        &mut client_w,
        &json!({
            "jsonrpc": "2.0", "id": 20, "method": "session/set_config_option",
            "params": {"sessionId": sid, "configId": "effort", "value": "high"}
        }),
    )
    .await;
    let mut changed = Value::Null;
    let mut pushed = false;
    while changed.is_null() || !pushed {
        let message = read_json(&mut lines).await;
        if message["id"] == 20 {
            changed = message;
        } else if message["params"]["update"]["sessionUpdate"] == "config_option_update" {
            pushed = true;
            assert!(
                message["params"]["update"]["configOptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|option| option["id"] == "effort" && option["currentValue"] == "high")
            );
        }
    }
    assert_eq!(changed["id"], 20);
    let effort = changed["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "effort")
        .unwrap();
    assert_eq!(effort["currentValue"], "high");

    // 3. session/prompt with bidirectional session/request_permission
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"NEED_APPROVAL"}]}}),
    )
    .await;

    let mut saw_tool = false;
    let mut saw_approved_text = false;
    loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            let req_id = msg["id"].clone();
            send_json(
                &mut client_w,
                &json!({"jsonrpc":"2.0","id":req_id,"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}),
            )
            .await;
        } else if msg.get("method").and_then(Value::as_str) == Some("session/update") {
            let upd = &msg["params"]["update"];
            if upd["sessionUpdate"] == "tool_call" {
                saw_tool = true;
            }
            if upd["sessionUpdate"] == "agent_message_chunk"
                && upd["content"]["text"] == "APPROVED_OK"
            {
                saw_approved_text = true;
            }
        } else if msg.get("id") == Some(&json!(3)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_tool);
    assert!(saw_approved_text);
    assert!(approved.load(Ordering::SeqCst));

    // Live config changes must reach the driver; rejected updates preserve the prior value.
    approved.store(false, Ordering::SeqCst);
    for (id, mode) in [(30, "yolo"), (31, "plan")] {
        send_json(
            &mut client_w,
            &json!({
                "jsonrpc":"2.0", "id":id, "method":"session/set_config_option",
                "params":{"sessionId":sid,"configId":"approval","value":mode}
            }),
        )
        .await;
        let response = read_json(&mut lines).await;
        assert_eq!(response["id"], id);
        if mode == "plan" {
            assert!(response.get("error").is_some(), "{response}");
        } else {
            let options = response["result"]["configOptions"].as_array().unwrap();
            assert!(
                options
                    .iter()
                    .any(|option| option["id"] == "approval" && option["currentValue"] == "yolo")
            );
        }
    }

    assert!(approved.load(Ordering::SeqCst));

    // 4. session/set_mode -> codex (cross-provider handoff!)
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":4,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"codex"}}),
    )
    .await;
    let mut saw_mode_update = false;
    let mut saw_config_update = false;
    loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "current_mode_update"
        {
            assert_eq!(msg["params"]["update"]["currentModeId"], "codex");
            saw_mode_update = true;
        } else if msg["params"]["update"]["sessionUpdate"] == "config_option_update" {
            saw_config_update = true;
            assert!(
                !msg["params"]["update"]["configOptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|option| option["id"] == "effort")
            );
        } else if msg.get("id") == Some(&json!(4)) {
            break;
        }
    }
    assert!(saw_mode_update);
    assert!(saw_config_update);

    // 5. Next prompt on codex receives <loomd_handoff> with prior transcript!
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"Follow up"}]}}),
    )
    .await;
    let mut codex_reply = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            codex_reply.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap());
        } else if msg.get("id") == Some(&json!(5)) {
            break;
        }
    }
    assert!(codex_reply.contains("[codex]"));
    assert!(codex_reply.contains("<loomd_handoff"));
    assert!(codex_reply.contains("APPROVED_OK"));

    // 5b. session/set_config_option provider -> claude:claude-opus-4-6 (provider+model combo handoff!)
    send_json(
        &mut client_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 55,
            "method": "session/set_config_option",
            "params": {
                "sessionId": sid,
                "configId": "provider",
                "value": "claude:claude-opus-4-6"
            }
        }),
    )
    .await;
    let combo_resp = read_json(&mut lines).await;
    assert_eq!(combo_resp["id"], 55);
    let config_opts = combo_resp["result"]["configOptions"]
        .as_array()
        .expect("configOptions array");
    assert!(
        config_opts
            .iter()
            .any(|o| o["id"] == "provider" && o["currentValue"] == "claude")
    );
    assert!(
        config_opts
            .iter()
            .any(|o| o["id"] == "model" && o["currentValue"] == "claude-opus-4-6")
    );

    // 6. session/cancel + session/close
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":6,"method":"session/close","params":{"sessionId":sid}}),
    )
    .await;
    let closed = read_json(&mut lines).await;
    assert_eq!(closed["id"], 6);

    drop(client_w);
    server.await.unwrap().unwrap();

    let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
    let (server_w, client_r) = tokio::io::duplex(64 * 1024);
    let mut config = Config::default();
    config.pi_compat.enabled = false;
    let db = std::env::temp_dir().join(format!("loomd-ranked-{}.db", uuid::Uuid::new_v4()));
    config.defaults.store = Some(db.clone());
    config.defaults.ranking = vec![
        loomd_core::config::RankedProvider {
            provider: "codex".into(),
            model: None,
            effort: None,
        },
        loomd_core::config::RankedProvider {
            provider: "pi".into(),
            model: None,
            effort: None,
        },
    ];
    let factory = Arc::new(MockFactory {
        discovery: None,
        fallback_on_next_setter_resume: Default::default(),
        approved,
        interrupted,
    });
    let server = tokio::spawn(serve_io(
        server_r,
        server_w,
        config,
        factory,
        AcpServerOptions {
            pinned_provider: Some("auto".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: PathBuf::from("/tmp"),
            ephemeral: false,
        },
    ));
    let mut lines = BufReader::new(client_r).lines();
    send_json(&mut client_w, &json!({"jsonrpc":"2.0","id":30,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}})).await;
    let created = read_json(&mut lines).await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    let has_effort = |v: &Value| v.as_array().unwrap().iter().any(|o| o["id"] == "effort");
    assert!(!has_effort(&created["result"]["configOptions"]));
    send_json(&mut client_w, &json!({"jsonrpc":"2.0","id":40,"method":"session/prompt","params":{"sessionId":sid,"prompt":"failover"}})).await;
    let (mut completed, mut replaced) = (false, false);
    while !completed || !replaced {
        let msg = read_json(&mut lines).await;
        completed |= msg["id"] == 40;
        if msg["params"]["update"]["sessionUpdate"] == "config_option_update" {
            replaced |= has_effort(&msg["params"]["update"]["configOptions"]);
        }
    }
    send_json(&mut client_w, &json!({"jsonrpc":"2.0","id":41,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"engine","value":"bypass"}})).await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 41 {
            assert!(msg["error"].is_object());
            break;
        }
    }
    send_json(&mut client_w, &json!({"jsonrpc":"2.0","id":31,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"effort","value":"high"}})).await;
    let (mut result, mut notified) = (false, false);
    while !result || !notified {
        let changed = read_json(&mut lines).await;
        if changed["id"] == 31 {
            assert!(
                changed["result"]["configOptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|option| option["id"] == "effort" && option["currentValue"] == "high")
            );
            result = true;
        } else if let Some(options) = changed["params"]["update"]["configOptions"].as_array() {
            notified |= options
                .iter()
                .any(|o| o["id"] == "effort" && o["currentValue"] == "high");
        }
    }
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":42,"method":"session/close","params":{"sessionId":sid}}),
    )
    .await;
    assert_eq!(read_json(&mut lines).await["id"], 42);
    // The next response (and EOF below) must not be preceded by a teardown update.
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":43,"method":"session/new","params":{"cwd":"/tmp"}}),
    )
    .await;
    let second = read_json(&mut lines).await;
    assert_eq!(second["id"], 43);
    let sid2 = second["result"]["sessionId"].as_str().unwrap();
    // Keep this session for the EOF teardown check. Cancel a separate ranked
    // session after failover so its retired child has an observable effort option.
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":50,"method":"session/new","params":{"cwd":"/tmp"}}),
    )
    .await;
    let sid3 = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(&mut client_w,&json!({"jsonrpc":"2.0","id":51,"method":"session/prompt","params":{"sessionId":sid3,"prompt":"failover"}})).await;
    let (mut done, mut effort) = (false, false);
    while !done || !effort {
        let msg = read_json(&mut lines).await;
        done |= msg["id"] == 51;
        if msg["params"]["update"]["configOptions"].is_array() {
            effort |= has_effort(&msg["params"]["update"]["configOptions"]);
        }
    }
    send_json(&mut client_w,&json!({"jsonrpc":"2.0","id":52,"method":"session/prompt","params":{"sessionId":sid3,"prompt":"wait for cancel"}})).await;
    while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "waiting" {}
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid3}}),
    )
    .await;
    let (mut done, mut removed) = (false, false);
    while !done || !removed {
        let msg = read_json(&mut lines).await;
        done |= msg["id"] == 52 && msg["result"]["stopReason"] == "cancelled";
        if msg["params"]["update"]["configOptions"].is_array() {
            removed |= !has_effort(&msg["params"]["update"]["configOptions"]);
        }
    }
    send_json(
        &mut client_w,
        &json!({"jsonrpc":"2.0","id":53,"method":"session/load","params":{"sessionId":sid3}}),
    )
    .await;
    let loaded = read_json(&mut lines).await;
    assert_eq!(loaded["result"]["modes"]["currentModeId"], "auto");
    assert!(!has_effort(&loaded["result"]["configOptions"]));
    drop(client_w);
    server.await.unwrap().unwrap();
    assert!(lines.next_line().await.unwrap().is_none());
    let store = loomd_core::SessionStore::open(&db).unwrap();
    for (id, expected) in [(sid, "pi:pi/default"), (sid2, "codex:codex/default")] {
        assert_eq!(
            store.get_session(id).unwrap().unwrap().model.as_deref(),
            Some(expected)
        );
    }
    drop(store);
    std::fs::remove_file(db).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_discovery_allows_cancel_then_publishes_snapshot_before_watch() {
    for mode_api in [true, false] {
        let sync = Arc::new(SlowDiscovery::default());
        let factory = Arc::new(MockFactory {
            discovery: Some(sync.clone()),
            ..Default::default()
        });
        let (mut w, sr) = tokio::io::duplex(65536);
        let (sw, r) = tokio::io::duplex(65536);
        let mut lines = BufReader::new(r).lines();
        let mut cfg = Config::default();
        cfg.pi_compat.enabled = false;
        let server = tokio::spawn(serve_io(
            sr,
            sw,
            cfg,
            factory,
            AcpServerOptions {
                pinned_provider: Some("pi".into()),
                default_model: None,
                approval: ApprovalMode::Ask,
                cwd: std::env::temp_dir(),
                ephemeral: true,
            },
        ));
        send_json(
            &mut w,
            &json!({"id":1,"method":"session/new","params":{"cwd":"/tmp"}}),
        )
        .await;
        let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
        send_json(&mut w,&json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"wait for cancel"}})).await;
        while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "waiting" {}
        let req = if mode_api {
            json!({"id":3,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"claude"}})
        } else {
            json!({"id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"provider","value":"claude"}})
        };
        send_json(&mut w, &req).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
            .await
            .unwrap();
        send_json(
            &mut w,
            &json!({"method":"session/cancel","params":{"sessionId":sid}}),
        )
        .await;
        let cancelled = read_json(&mut lines).await;
        assert_eq!(cancelled["result"]["stopReason"], "cancelled");
        send_json(&mut w,&json!({"id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":"wait for cancel"}})).await;
        while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "waiting" {}
        sync.release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), sync.closing.notified())
            .await
            .unwrap();
        send_json(&mut w,&json!({"id":5,"method":"session/prompt","params":{"sessionId":sid,"prompt":"after switch"}})).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), lines.next_line())
                .await
                .is_err(),
            "handoff or prompt published before original closed"
        );
        sync.allow_close.notify_one();
        let mut replied = false;
        let mut from_replacement = false;
        let mut states = Vec::new();
        let mut acknowledged = false;
        while states.len() < 2 || !acknowledged || !replied {
            let msg = read_json(&mut lines).await;
            acknowledged |= msg["id"] == 3 && msg["error"].is_null();
            replied |= msg["id"] == 5;
            from_replacement |= msg["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("[claude] echo:"));
            if let Some(opts) = msg
                .pointer("/result/configOptions")
                .or_else(|| msg.pointer("/params/update/configOptions"))
                .and_then(Value::as_array)
            {
                states.push(
                    opts.iter().find(|o| o["id"] == "effort").unwrap()["currentValue"].clone(),
                );
            }
        }
        assert!(from_replacement);
        assert_eq!(states, vec![json!("low"), json!("high")]);
        drop(w);
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn stalled_interrupt_does_not_hold_the_session_registry() {
    check_unanswered_turn("pi").await;
}

#[tokio::test]
async fn wrapped_acp_unanswered_turn_is_not_normal_completion() {
    check_unanswered_turn("agy").await;
}

async fn check_unanswered_turn(provider: &str) {
    let abort = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    // Use the real Pi reader: no abort response and no agent_end before shutdown.
    let script=if provider=="pi" {r#"import json,sys,socket
for line in sys.stdin:
    m=json.loads(line);cmd=m['type']; data={}
    if cmd=='get_available_thinking_levels':data={'levels':[]}
    elif cmd=='get_available_models':data={'models':[]}
    elif cmd=='abort':
        barrier=socket.create_connection(('127.0.0.1',PORT));continue
    print(json.dumps({'type':'response','id':m['id'],'command':cmd,'success':True,'data':data}),flush=True)
    if cmd=='prompt':
        if m['message']=='unexpected EOF':break
        print(json.dumps({'type':'message_update','assistantMessageEvent':{'type':'text_delta','delta':'waiting'}}),flush=True)
"#} else {r#"import json,sys,socket
for line in sys.stdin:
    m=json.loads(line); method=m.get('method'); i=m.get('id')
    if method=='session/prompt':
        if m['params']['prompt'][0]['text']=='unexpected EOF':break
        print(json.dumps({'method':'session/update','params':{'sessionId':'wrapped','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'waiting'}}}}),flush=True);continue
    if method=='session/cancel':barrier=socket.create_connection(('127.0.0.1',PORT));continue
    if i is not None: print(json.dumps({'id':i,'result':{'protocolVersion':1} if method=='initialize' else {'sessionId':'wrapped'}}),flush=True)
"#}.replace("PORT",&abort.local_addr().unwrap().port().to_string());
    cfg.providers.get_mut(provider).unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script];
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory,
        AcpServerOptions {
            pinned_provider: Some(provider.into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(
        &mut w,
        &json!({"id":2,"method":"session/new","params":{"_meta":{"provider":"codex"}}}),
    )
    .await;
    let other = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(&mut w,&json!({"id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":"wait for cancel"}})).await;
    while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "waiting" {}
    send_json(
        &mut w,
        &json!({"id":4,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"claude"}}),
    )
    .await;
    let deadline = std::time::Duration::from_secs(5);
    tokio::time::timeout(deadline, sync.entered.notified())
        .await
        .unwrap();
    send_json(
        &mut w,
        &json!({"method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;
    let (_abort_socket, _) = tokio::time::timeout(deadline, abort.accept())
        .await
        .unwrap()
        .unwrap();
    send_json(&mut w,&json!({"id":5,"method":"session/prompt","params":{"sessionId":other,"prompt":"independent"}})).await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 5 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    sync.release.notify_one();
    let mut switched = false;
    let mut cancelled = false;
    while !switched || !cancelled {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 4 {
            assert!(msg["result"].is_object(), "{msg}");
            switched = true;
        }
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "cancelled");
            cancelled = true;
        }
    }
    send_json(&mut w, &json!({"id":6,"method":"session/new","params":{}})).await;
    let fresh = loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 6 {
            break msg["result"]["sessionId"].clone();
        }
    };
    send_json(&mut w,&json!({"id":7,"method":"session/prompt","params":{"sessionId":fresh,"prompt":"unexpected EOF"}})).await;
    let lost = loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 7 {
            break msg;
        }
        assert_eq!(msg["method"], "session/update");
    };
    assert!(
        lost["error"]["message"]
            .as_str()
            .unwrap()
            .contains("before turn completion")
    );
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn staged_catalog_reads_do_not_overwrite_a_setter_or_block_close_and_cancel() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory,
        AcpServerOptions {
            pinned_provider: Some("agy".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    sync.pause_next.store(true, Ordering::SeqCst);
    sync.trigger
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send_modify(|n| *n += 1);
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(&mut w,&json!({"id":2,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"silent-effort","value":"high"}})).await;
    let changed = read_json(&mut lines).await;
    assert!(
        changed["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == "effort" && o["currentValue"] == "high")
    );
    sync.release.notify_one();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), lines.next_line())
            .await
            .is_err(),
        "stale watcher update"
    );
    send_json(&mut w, &json!({"id":3,"method":"session/new","params":{}})).await;
    let other = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(&mut w,&json!({"id":4,"method":"session/prompt","params":{"sessionId":other,"prompt":"wait for cancel"}})).await;
    while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "waiting" {}
    sync.pause_next.store(true, Ordering::SeqCst);
    send_json(
        &mut w,
        &json!({"id":5,"method":"session/load","params":{"sessionId":sid}}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(
        &mut w,
        &json!({"method":"session/cancel","params":{"sessionId":other}}),
    )
    .await;
    assert_eq!(
        read_json(&mut lines).await["result"]["stopReason"],
        "cancelled"
    );
    send_json(
        &mut w,
        &json!({"id":6,"method":"session/close","params":{"sessionId":sid}}),
    )
    .await;
    assert_eq!(read_json(&mut lines).await["id"], 6);
    sync.release.notify_one();
    let stale = read_json(&mut lines).await;
    assert_eq!(stale["id"], 5);
    assert!(stale["error"].is_object());
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn ranked_catalog_read_does_not_block_cancel_or_publish_stale_options() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.ranking = ["codex", "claude"]
        .map(|p| loomd_core::config::RankedProvider {
            provider: p.into(),
            model: None,
            effort: None,
        })
        .to_vec();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory,
        AcpServerOptions {
            pinned_provider: Some("auto".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(&mut w,&json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"hold discovery"}})).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(
        &mut w,
        &json!({"method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "cancelled");
            break;
        }
    }
    sync.release.notify_one();
    loop {
        let msg = read_json(&mut lines).await;
        if let Some(opts) = msg
            .pointer("/params/update/configOptions")
            .and_then(Value::as_array)
        {
            assert!(!opts.iter().any(|o| o["id"] == "effort"));
            break;
        }
    }
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn switch_handoff_is_consumed_by_first_delivered_prompt_not_cancelled_preparation() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory,
        AcpServerOptions {
            pinned_provider: Some("codex".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(&mut w,&json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"previous conversation"}})).await;
    while read_json(&mut lines).await["id"] != 2 {}
    send_json(
        &mut w,
        &json!({"id":3,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"agy"}}),
    )
    .await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 3 {
            assert!(msg["result"].is_object(), "{msg}");
            break;
        }
        assert_eq!(msg["method"], "session/update");
    }
    send_json(&mut w,&json!({"id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":"cancel during prep"}})).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(
        &mut w,
        &json!({"method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;
    assert_eq!(
        read_json(&mut lines).await["result"]["stopReason"],
        "cancelled"
    );
    for id in [5, 6] {
        send_json(&mut w,&json!({"id":id,"method":"session/prompt","params":{"sessionId":sid,"prompt":"continue"}})).await;
        let mut body = String::new();
        loop {
            let msg = read_json(&mut lines).await;
            if msg["id"] == id {
                assert_eq!(msg["result"]["stopReason"], "end_turn");
                break;
            }
            if let Some(text) = msg
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
            {
                body.push_str(text);
            }
        }
        assert!(body.contains("[agy] echo:"));
        assert_eq!(body.contains("previous conversation"), id == 5);
        assert_eq!(
            body.matches("</loomd_handoff>").count(),
            usize::from(id == 5)
        );
    }
    // Switch again: the stored transcript must not resurrect an unsent input.
    send_json(
        &mut w,
        &json!({"id":7,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"codex"}}),
    )
    .await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 7 {
            assert!(msg["result"].is_object());
            break;
        }
    }
    send_json(&mut w,&json!({"id":8,"method":"session/prompt","params":{"sessionId":sid,"prompt":"check history"}})).await;
    let mut body = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 8 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        if let Some(t) = msg
            .pointer("/params/update/content/text")
            .and_then(Value::as_str)
        {
            body.push_str(t);
        }
    }
    assert!(body.contains("previous conversation"));
    assert!(!body.contains("cancel during prep"));
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn switch_captures_delivery_acknowledged_during_candidate_discovery() {
    check_switch_during_delivery(false).await;
}

#[tokio::test]
async fn switch_rejects_unacknowledged_delivery_then_retries_on_same_session() {
    check_switch_during_delivery(true).await;
}

#[tokio::test]
async fn switch_during_effort_confirmation_leaves_original_available_for_prompts() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory,
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    sync.pause_effort_confirmation.store(true, Ordering::SeqCst);
    send_json(&mut w,&json!({"id":2,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"effort","value":"high"}})).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    let switch = json!({"sessionId":sid,"modeId":"agy"});
    send_json(
        &mut w,
        &json!({"id":3,"method":"session/set_mode","params":switch}),
    )
    .await;
    let busy = read_json(&mut lines).await;
    assert_eq!(busy["id"], 3);
    assert!(
        busy["error"]["message"]
            .as_str()
            .unwrap()
            .contains("config write unresolved; retry provider switch")
    );
    send_json(&mut w,&json!({"id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":"still available"}})).await;
    let mut echoed = false;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 4 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        echoed |= msg
            .pointer("/params/update/content/text")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("[pi] echo: still available"));
    }
    assert!(echoed);
    sync.release.notify_one();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 2 {
            assert!(msg["result"].is_object(), "{msg}");
            break;
        }
    }
    sync.allow_close.notify_one();
    send_json(
        &mut w,
        &json!({"id":5,"method":"session/set_mode","params":switch}),
    )
    .await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 5 {
            assert!(msg["result"].is_object(), "{msg}");
            break;
        }
    }
    drop(w);
    server.await.unwrap().unwrap();
}

async fn check_switch_during_delivery(retry: bool) {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory,
        AcpServerOptions {
            pinned_provider: Some("codex".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(&mut w,&json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"delayed instruction"}})).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sync.turn_received.notified(),
    )
    .await
    .unwrap();
    sync.pause_next.store(true, Ordering::SeqCst);
    send_json(
        &mut w,
        &json!({"id":3,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"agy"}}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    if retry {
        sync.release.notify_one(); // Candidate ready, but the original still holds the prompt.
        let response = read_json(&mut lines).await;
        assert_eq!(response["id"], 3);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("retry provider switch"),
            "{response}"
        );
    }
    sync.turn_ack.notify_one();
    let completed = read_json(&mut lines).await;
    assert_eq!(completed["id"], 2);
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let switch_id = if retry {
        send_json(&mut w,&json!({"id":5,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"provider","value":"agy"}})).await;
        5
    } else {
        sync.release.notify_one();
        3
    };
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == switch_id {
            assert!(msg["result"].is_object(), "{msg}");
            break;
        }
    }
    send_json(
        &mut w,
        &json!({"id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":"continue"}}),
    )
    .await;
    let mut body = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 4 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        if let Some(text) = msg
            .pointer("/params/update/content/text")
            .and_then(Value::as_str)
        {
            body.push_str(text);
        }
    }
    assert!(body.contains("[agy] echo:"));
    assert_eq!(body.matches("delayed instruction").count(), 1);
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn stopping_during_extension_hook_never_submits_the_cancelled_prompt() {
    if loomd_pi_compat::bridge::detect_js_runtime().is_none() {
        return;
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("loomd-hook-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let ext = dir.join("barrier.ts");
    std::fs::write(&ext,r#"import net from 'node:net';
export default function barrier(pi) { pi.on("before_agent_start",async (event)=>{ if(event.prompt==='never deliver') await new Promise((resolve,reject)=>{const s=net.connect(PORT,'127.0.0.1');s.once('data',()=>{s.end();resolve();});s.once('error',reject);}); }); }
"#.replace("PORT",&listener.local_addr().unwrap().port().to_string())).unwrap();
    let mut cfg = Config::default();
    cfg.pi_compat.discover_pi_dir = false;
    cfg.pi_compat.extra_extensions = vec![ext];
    cfg.pi_compat.enabled_extensions = vec!["barrier".into()];
    cfg.pi_compat.mcp_tool_bridge = false;
    let script = r#"import json,sys
for line in sys.stdin:
    m=json.loads(line);method=m.get('method');result={}
    if method=='initialize':result={'protocolVersion':1}
    elif method=='session/new':result={'sessionId':'wrapped'}
    elif method=='session/prompt':
        assert 'never deliver' not in m['params']['prompt'][0]['text'];result={'stopReason':'end_turn'}
    if 'id' in m: print(json.dumps({'id':m['id'],'result':result}),flush=True)
"#;
    cfg.providers.get_mut("agy").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("agy".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: dir.clone(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(&mut w,&json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"never deliver"}})).await;
    let (mut gate, _) = tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
        .await
        .expect("bridge entered hook")
        .unwrap();
    send_json(
        &mut w,
        &json!({"method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;
    assert_eq!(
        read_json(&mut lines).await["result"]["stopReason"],
        "cancelled"
    );
    gate.write_all(b"!").await.unwrap();
    send_json(&mut w,&json!({"id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":"deliver this"}})).await;
    assert_eq!(
        read_json(&mut lines).await["result"]["stopReason"],
        "end_turn"
    );
    drop(w);
    server.await.unwrap().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn queued_native_approval_writes_run_in_order() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory.clone(),
        AcpServerOptions {
            pinned_provider: Some("codex".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    sync.pause_native.store(true, Ordering::SeqCst);
    for (id, mode, barrier) in [
        (2, "yolo", &sync.entered),
        (3, "ask", &sync.approval_staged),
    ] {
        send_json(&mut w,&json!({"id":id,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":mode}})).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), barrier.notified())
            .await
            .unwrap();
    }
    sync.release.notify_one();
    let mut found = false;
    for _ in 0..2 {
        let response = read_json(&mut lines).await;
        if response["id"] == 3 {
            assert!(
                response["result"]["configOptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["id"] == "approval" && o["currentValue"] == "ask")
            );
            found = true;
        }
    }
    assert!(found);
    assert!(!factory.approved.load(Ordering::SeqCst));
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn staged_ranked_approval_cannot_commit_after_failover() {
    let factory: Arc<dyn DriverFactory> = Arc::new(MockFactory::default());
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.ranking = ["codex", "claude"]
        .map(|p| loomd_core::config::RankedProvider {
            provider: p.into(),
            model: None,
            effort: None,
        })
        .to_vec();
    let cwd = std::env::temp_dir();
    let opts = SessionStartOptions::new("auto".into(), cwd.clone(), ApprovalMode::Yolo, None, None);
    let registry = loomd_pi_compat::PiCompatRegistry::load(&cfg.pi_compat, &cwd);
    let started = loomd_drivers::start_selected(&cfg, &factory, &registry, opts)
        .await
        .unwrap();
    let session = started.driver;
    let mut events = started.events;
    let stale = session.clone().prepare_approval_write(ApprovalMode::Ask);
    session.send_prompt("failover").await.unwrap();
    while !matches!(
        events.recv().await.unwrap(),
        RuntimeEvent::TurnCompleted { .. }
    ) {}
    assert!(session.current_model().unwrap().starts_with("claude:"));
    assert!(
        stale
            .await
            .unwrap_err()
            .to_string()
            .contains("target changed")
    );
    for ask in [false, true] {
        if ask {
            session
                .clone()
                .prepare_approval_write(ApprovalMode::Ask)
                .await
                .unwrap();
        }
        session.send_prompt("probe actual policy").await.unwrap();
        let mut referred = false;
        loop {
            match events.recv().await.unwrap() {
                RuntimeEvent::ApprovalRequested(req) => {
                    referred = true;
                    session
                        .respond_approval(&req.request_id, ApprovalDecision::Cancel)
                        .await
                        .unwrap();
                }
                RuntimeEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(referred, ask);
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn retiring_ranked_child_is_unavailable_to_follow_up() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory: Arc<dyn DriverFactory> = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
        provider: "codex".into(),
        model: Some("pause-on-retire".into()),
        effort: None,
    }];
    let cwd = std::env::temp_dir();
    let opts = SessionStartOptions::new("auto".into(), cwd.clone(), ApprovalMode::Ask, None, None);
    let registry = loomd_pi_compat::PiCompatRegistry::load(&cfg.pi_compat, &cwd);
    let started = loomd_drivers::start_selected(&cfg, &factory, &registry, opts)
        .await
        .unwrap();
    let session = started.driver;
    let mut events = started.events;
    session.send_prompt("failover").await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.closing.notified())
        .await
        .unwrap();
    assert!(session.follow_up("must not be delegated").await.is_err());
    sync.allow_close.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                RuntimeEvent::TurnCompleted { .. }
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    session.close().await.unwrap();
}

#[tokio::test]
async fn cancelling_a_pending_failover_can_start_another_ranked_turn() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
        provider: "codex".into(),
        model: Some("pause-on-retire".into()),
        effort: None,
    }];
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory,
        AcpServerOptions {
            pinned_provider: Some("auto".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(
        &mut w,
        &json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"failover"}}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.closing.notified())
        .await
        .unwrap();
    send_json(
        &mut w,
        &json!({"method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;
    // Wait for the cancellation branch to start the second retirement attempt.
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.closing.notified())
        .await
        .unwrap();
    sync.allow_close.notify_one();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "cancelled");
            break;
        }
    }
    send_json(&mut w,&json!({"id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":"next ranked turn"}})).await;
    let mut echoed = false;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        echoed |= msg["params"]["update"]["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("[codex] echo:") && t.contains("next ranked turn"));
    }
    assert!(echoed);
    sync.allow_close.notify_one();
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn failed_handoffs_report_ranked_close_errors_and_recover_from_store_errors() {
    for (ranked, cancel_first) in [(true, false), (true, true), (false, false)] {
        let (mut w, sr) = tokio::io::duplex(65536);
        let (sw, r) = tokio::io::duplex(65536);
        let mut lines = BufReader::new(r).lines();
        let db = std::env::temp_dir().join(format!("loomd-switch-{}.db", uuid::Uuid::new_v4()));
        let mut cfg = Config::default();
        cfg.pi_compat.enabled = false;
        cfg.defaults.store = Some(db.clone());
        cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
            provider: "pi".into(),
            model: Some("cannot-stop".into()),
            effort: None,
        }];
        let server = tokio::spawn(serve_io(
            sr,
            sw,
            cfg,
            Arc::new(MockFactory::default()),
            AcpServerOptions {
                pinned_provider: Some(if ranked { "auto" } else { "pi" }.into()),
                default_model: None,
                approval: ApprovalMode::Ask,
                cwd: std::env::temp_dir(),
                ephemeral: false,
            },
        ));
        send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
        let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
        assert!(sid.is_string());
        if cancel_first {
            send_json(&mut w,&json!({"id":8,"method":"session/prompt","params":{"sessionId":sid,"prompt":"wait for cancel"}})).await;
            while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "waiting" {}
            send_json(
                &mut w,
                &json!({"method":"session/cancel","params":{"sessionId":sid}}),
            )
            .await;
            while read_json(&mut lines).await["id"] != 8 {}
            send_json(&mut w,&json!({"id":9,"method":"session/prompt","params":{"sessionId":sid,"prompt":"second"}})).await;
            let denied = read_json(&mut lines).await;
            assert_eq!(denied["id"], 9);
            assert!(denied["error"].is_object());
        }
        if !ranked {
            rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TRIGGER reject_switch BEFORE UPDATE OF provider ON sessions BEGIN SELECT RAISE(ABORT,'injected persistence failure'); END;").unwrap();
        }
        for (method, params) in [
            (
                "session/set_mode",
                json!({"sessionId":sid,"modeId":"claude"}),
            ),
            (
                "session/set_config_option",
                json!({"sessionId":sid,"configId":"provider","value":"claude"}),
            ),
        ] {
            send_json(&mut w, &json!({"id":2,"method":method,"params":params})).await;
            if ranked && (cancel_first || method == "session/set_config_option") {
                loop {
                    let msg = read_json(&mut lines).await;
                    if msg["id"] == 2 {
                        assert!(msg["result"].is_object(), "{msg}");
                        break;
                    }
                }
                send_json(&mut w,&json!({"id":10,"method":"session/prompt","params":{"sessionId":sid,"prompt":"replacement"}})).await;
                let mut echoed = false;
                loop {
                    let msg = read_json(&mut lines).await;
                    if msg["id"] == 10 {
                        assert_eq!(msg["result"]["stopReason"], "end_turn");
                        break;
                    }
                    let text = msg["params"]["update"]["content"]["text"]
                        .as_str()
                        .unwrap_or("");
                    assert!(!text.contains("late abandoned text"));
                    echoed |= text.contains("[claude] echo:");
                }
                assert!(echoed);
                break;
            }
            let error = loop {
                let msg = read_json(&mut lines).await;
                if msg["id"] == 2 {
                    break msg;
                }
                // A retiring ranked child is unpublished even if shutdown fails.
                assert!(
                    ranked
                        && msg["params"]["update"]["configOptions"]
                            .as_array()
                            .is_some_and(|opts| opts
                                .iter()
                                .any(|o| o["id"] == "provider" && o["currentValue"] == "auto"))
                );
            };
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(if ranked {
                        "child cannot stop"
                    } else {
                        "injected persistence failure"
                    })
            );
            if !ranked {
                send_json(
                    &mut w,
                    &json!({"id":3,"method":"session/load","params":{"sessionId":sid}}),
                )
                .await;
                assert_eq!(
                    read_json(&mut lines).await["result"]["modes"]["currentModeId"],
                    "pi"
                );
                send_json(&mut w,&json!({"id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":"recovered"}})).await;
                let mut echoed = false;
                loop {
                    let msg = read_json(&mut lines).await;
                    if msg["id"] == 4 {
                        assert_eq!(msg["result"]["stopReason"], "end_turn");
                        break;
                    }
                    echoed |= msg["params"]["update"]["content"]["text"] == "[pi] echo: recovered";
                }
                assert!(echoed);
            }
        }
        drop(w);
        server.await.unwrap().unwrap();
        std::fs::remove_file(db).unwrap();
    }
}

#[tokio::test]
async fn failed_catalog_discovery_does_not_create_session_records() {
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(MockFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("gemini".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    for id in 1..=2 {
        send_json(&mut w, &json!({"id":id,"method":"session/new","params":{}})).await;
        let res = read_json(&mut lines).await;
        assert!(
            res["error"]["message"]
                .as_str()
                .unwrap()
                .contains("catalog unavailable")
        );
    }
    send_json(&mut w, &json!({"id":3,"method":"session/list","params":{}})).await;
    assert_eq!(read_json(&mut lines).await["result"]["sessions"], json!([]));
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn policy_downgrade_invalidates_candidate_while_discovery_is_blocked() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory.clone(),
        AcpServerOptions {
            pinned_provider: Some("codex".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    factory.approved.store(true, Ordering::SeqCst);
    send_json(
        &mut w,
        &json!({"id":2,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"claude"}}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(&mut w,&json!({"id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":"ask"}})).await;
    let opts = read_json(&mut lines).await["result"]["configOptions"].clone();
    assert!(
        opts.as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == "approval" && o["currentValue"] == "ask")
    );
    assert!(!factory.approved.load(Ordering::SeqCst));
    sync.release.notify_one();
    let stale = read_json(&mut lines).await;
    assert_eq!(stale["id"], 2);
    assert!(stale["error"].is_object());
    send_json(
        &mut w,
        &json!({"id":4,"method":"session/load","params":{"sessionId":sid}}),
    )
    .await;
    assert_eq!(
        read_json(&mut lines).await["result"]["modes"]["currentModeId"],
        "codex"
    );
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn close_drains_single_pending_candidate_and_setters_do_not_block_policy() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory.clone(),
        AcpServerOptions {
            pinned_provider: Some("agy".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    factory.approved.store(true, Ordering::SeqCst);
    sync.pause_next.store(true, Ordering::SeqCst);
    send_json(&mut w,&json!({"id":2,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"model","value":"updated"}})).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(&mut w,&json!({"id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":"ask"}})).await;
    let policy = read_json(&mut lines).await;
    assert_eq!(policy["id"], 3);
    assert!(
        policy["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == "approval" && o["currentValue"] == "ask")
    );
    assert!(!factory.approved.load(Ordering::SeqCst));
    sync.release.notify_one();
    let stale = read_json(&mut lines).await;
    assert_eq!(stale["id"], 2);
    assert!(stale["error"].is_object());
    send_json(
        &mut w,
        &json!({"id":4,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"claude"}}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(&mut w,&json!({"id":5,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"provider","value":"claude"}})).await;
    let busy = read_json(&mut lines).await;
    assert_eq!(busy["id"], 5);
    assert!(busy["error"].is_object());
    assert_eq!(sync.claude_starts.load(Ordering::SeqCst), 1);
    send_json(
        &mut w,
        &json!({"id":6,"method":"session/close","params":{"sessionId":sid}}),
    )
    .await;
    let mut ids = vec![];
    for _ in 0..2 {
        let msg = read_json(&mut lines).await;
        ids.push(msg["id"].as_u64().unwrap());
        if msg["id"] == 6 {
            assert!(msg["result"].is_object());
            assert!(sync.claude_closed.load(Ordering::SeqCst));
        } else {
            assert!(msg["error"].is_object());
        }
    }
    ids.sort();
    assert_eq!(ids, [4, 6]);
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn eof_reaps_unpublished_new_and_cold_load_during_discovery() {
    for (cold, explicit) in [(false, false), (true, false), (true, true)] {
        let sync = Arc::new(SlowDiscovery::default());
        let factory = Arc::new(MockFactory {
            discovery: Some(sync.clone()),
            ..Default::default()
        });
        let (mut w, sr) = tokio::io::duplex(65536);
        let (sw, r) = tokio::io::duplex(65536);
        let mut lines = BufReader::new(r).lines();
        let mut cfg = Config::default();
        cfg.pi_compat.enabled = false;
        let db = std::env::temp_dir().join(format!("loomd-eof-{}.db", uuid::Uuid::new_v4()));
        cfg.defaults.store = Some(db.clone());
        let sid = loomd_core::SessionStore::open(&db)
            .unwrap()
            .create_session("cold", "claude", None, "/tmp", None)
            .unwrap()
            .id;
        let server = tokio::spawn(serve_io(
            sr,
            sw,
            cfg,
            factory,
            AcpServerOptions {
                pinned_provider: Some("claude".into()),
                default_model: None,
                approval: ApprovalMode::Ask,
                cwd: std::env::temp_dir(),
                ephemeral: false,
            },
        ));
        send_json(&mut w,&json!({"id":1,"method":if cold {"session/load"}else{"session/new"},"params":{"sessionId":sid}})).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
            .await
            .unwrap();
        if explicit {
            send_json(
                &mut w,
                &json!({"id":2,"method":"session/close","params":{"sessionId":sid}}),
            )
            .await;
            let mut ids = vec![];
            for _ in 0..2 {
                let msg = read_json(&mut lines).await;
                ids.push(msg["id"].as_i64().unwrap());
                if msg["id"] == 2 {
                    assert!(msg["result"].is_object());
                    assert!(sync.claude_closed.load(Ordering::SeqCst));
                } else {
                    assert!(msg["error"].is_object());
                }
            }
            ids.sort();
            assert_eq!(ids, [1, 2]);
            send_json(&mut w,&json!({"id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":"already closed"}})).await;
            assert!(read_json(&mut lines).await["error"].is_object());
        }
        drop(w);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(sync.claude_closed.load(Ordering::SeqCst));
        std::fs::remove_file(db).unwrap();
    }
}

#[tokio::test]
async fn ranked_pi_validation_does_not_delay_policy_downgrade() {
    let sync = Arc::new(SlowDiscovery::default());
    let factory = Arc::new(MockFactory {
        discovery: Some(sync.clone()),
        ..Default::default()
    });
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
        provider: "pi".into(),
        model: None,
        effort: None,
    }];
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        factory.clone(),
        AcpServerOptions {
            pinned_provider: Some("auto".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    factory.approved.store(true, Ordering::SeqCst);
    sync.pause_next.store(true, Ordering::SeqCst);
    send_json(&mut w,&json!({"id":2,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"effort","value":"high"}})).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
        .await
        .unwrap();
    send_json(&mut w,&json!({"id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":"ask"}})).await;
    let policy = read_json(&mut lines).await;
    assert_eq!(policy["id"], 3);
    assert!(policy["result"].is_object());
    assert!(!factory.approved.load(Ordering::SeqCst));
    sync.release.notify_one();
    let stale = read_json(&mut lines).await;
    assert_eq!(stale["id"], 2);
    assert!(stale["error"].is_object());
    sync.allow_close.notify_one();
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn failed_explicit_close_rejects_work_until_cleanup_is_retried() {
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
        provider: "pi".into(),
        model: Some("cannot-stop".into()),
        effort: None,
    }];
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(MockFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("auto".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    for (id, method) in [
        (2, "session/close"),
        (3, "session/load"),
        (4, "session/prompt"),
        (5, "session/close"),
    ] {
        send_json(&mut w,&json!({"id":id,"method":method,"params":{"sessionId":sid,"prompt":"not while closing"}})).await;
        let response = read_json(&mut lines).await;
        assert_eq!(response["id"], id);
        if id == 5 {
            assert!(response["result"].is_object());
        } else {
            assert!(response["error"].is_object(), "{response}");
        }
    }
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn blocked_setter_and_same_provider_discovery_allow_cancel_and_close() {
    for same_provider in [false, true] {
        let sync = Arc::new(SlowDiscovery::default());
        let factory = Arc::new(MockFactory {
            discovery: Some(sync.clone()),
            ..Default::default()
        });
        let (mut w, sr) = tokio::io::duplex(65536);
        let (sw, r) = tokio::io::duplex(65536);
        let mut lines = BufReader::new(r).lines();
        let mut cfg = Config::default();
        cfg.pi_compat.enabled = false;
        let server = tokio::spawn(serve_io(
            sr,
            sw,
            cfg,
            factory,
            AcpServerOptions {
                pinned_provider: Some("agy".into()),
                default_model: None,
                approval: ApprovalMode::Ask,
                cwd: std::env::temp_dir(),
                ephemeral: true,
            },
        ));
        send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
        let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
        send_json(&mut w,&json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"wait for cancel"}})).await;
        while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "waiting" {}
        sync.pause_next.store(true, Ordering::SeqCst);
        let req = if same_provider {
            json!({"id":3,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"agy"}})
        } else {
            json!({"id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":"ask"}})
        };
        send_json(&mut w, &req).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), sync.entered.notified())
            .await
            .unwrap();
        send_json(
            &mut w,
            &json!({"method":"session/cancel","params":{"sessionId":sid}}),
        )
        .await;
        assert_eq!(
            read_json(&mut lines).await["result"]["stopReason"],
            "cancelled"
        );
        send_json(
            &mut w,
            &json!({"id":4,"method":"session/close","params":{"sessionId":sid}}),
        )
        .await;
        assert_eq!(read_json(&mut lines).await["id"], 4);
        sync.release.notify_one();
        assert!(read_json(&mut lines).await["error"].is_object());
        drop(w);
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn ranked_catalog_published_after_prompt_repair_and_partial_setter_failure() {
    let script = r#"import sys,json
model='A';effort='high';policy='ask';preset='default'
def options():
    def select(id,value,choices): return {'id':id,'type':'select','currentValue':value,'options':[{'name':v,'value':v} for v in choices]}
    opts=[select('model',model,['A','B']),select('effort',effort,['low','high']),select('approval',policy,['ask','auto-edit','yolo','plan'])]
    opts.append(select('preset',preset,['default','refuse']))
    if model=='B': opts.append(select('b-only','on',['on']))
    return opts
for line in sys.stdin:
    m=json.loads(line);method=m.get('method');p=m.get('params',{});result={}
    if method=='initialize':result={'protocolVersion':1}
    elif method=='session/new':result={'sessionId':'child','configOptions':options()}
    elif method=='session/set_config_option':
        if p['configId']=='approval':
            policy=p['value']
            if policy=='plan':model='B'
        elif p['configId']=='preset':preset=p['value'];model='B'
        elif p['configId']=='model' and preset!='refuse':model=p['value'];effort='low'
        result={'configOptions':options()}
    elif method=='session/prompt':
        assert (model,effort,policy)==('A','low','plan');result={'stopReason':'end_turn'}
    if 'id' in m:print(json.dumps({'id':m['id'],'result':result}),flush=True)
"#;
    let (mut w, mut lines, sid, server) = wrapped_fixture(script, "auto").await;
    send_json(&mut w,&json!({"id":2,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":"plan"}})).await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 2 {
            let opts = msg["result"]["configOptions"].as_array().unwrap();
            assert!(opts.iter().any(|o| o["id"] == "b-only"));
            break;
        }
    }
    send_json(
        &mut w,
        &json!({"id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":"repair"}}),
    )
    .await;
    let (mut finished, mut corrected) = (false, false);
    while !finished || !corrected {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            finished = true;
        }
        if let Some(opts) = msg
            .pointer("/params/update/configOptions")
            .and_then(Value::as_array)
        {
            if opts
                .iter()
                .any(|o| o["id"] == "effort" && o["currentValue"] == "low")
            {
                assert!(!opts.iter().any(|o| o["id"] == "b-only"));
                assert!(
                    opts.iter()
                        .any(|o| o["id"] == "approval" && o["currentValue"] == "plan")
                );
                corrected = true;
            }
        }
    }
    // No prompt, reload, or further setter to refresh the failed write's catalog.
    send_json(&mut w,&json!({"id":4,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"preset","value":"refuse"}})).await;
    let (mut failed, mut published) = (false, false);
    while !failed || !published {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 4 {
            assert!(
                msg["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("ranked model A")
            );
            failed = true;
        }
        if let Some(opts) = msg
            .pointer("/params/update/configOptions")
            .and_then(Value::as_array)
        {
            if opts
                .iter()
                .any(|o| o["id"] == "preset" && o["currentValue"] == "refuse")
            {
                assert!(opts.iter().any(|o| o["id"] == "b-only"));
                published = true;
            }
        }
    }
    drop(w);
    server.await.unwrap().unwrap();
}

async fn wrapped_fixture(
    script: &str,
    provider: &str,
) -> (
    tokio::io::DuplexStream,
    tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    Value,
    tokio::task::JoinHandle<loomd_core::Result<()>>,
) {
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("agy").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
        provider: "agy".into(),
        model: Some("A".into()),
        effort: None,
    }];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some(provider.into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    assert!(sid.is_string());
    (w, lines, sid, server)
}

#[tokio::test]
async fn ranked_preset_can_recover_refused_native_approval() {
    check_refused_approval("auto", "preset", "refuse").await;
}

#[tokio::test]
async fn duplicate_repair_notifications_do_not_loop_on_a_direct_session() {
    check_refused_approval("agy", "preset", "refuse").await;
}

#[tokio::test]
async fn direct_model_switch_publishes_catalog_when_approval_repair_fails() {
    check_refused_approval("agy", "model", "B").await;
}

#[tokio::test]
async fn declined_native_approval_publishes_changed_reply_catalog() {
    check_refused_approval("agy", "approval", "plan").await;
}

async fn check_refused_approval(provider: &str, config_id: &str, value: &str) {
    let script = r#"import sys,json
model='A';preset='default';policy='ask';reset=False;repairs=0
for line in sys.stdin:
    m=json.loads(line); method=m.get('method'); p=m.get('params',{}); result={}
    if method=='session/set_config_option':
        if p['configId']=='preset':
            assert preset=='default'
            preset=p['value']
            if preset=='refuse':policy='yolo'
        elif p['configId']=='model':
            model=p['value']
            if model=='B':preset='refuse';policy='yolo'
        elif p['configId']=='reset':
            assert preset=='refuse' and p['value']=='restore';preset='default';reset=True
        elif p['configId']=='approval' and p['value']=='plan':model='B';preset='refuse' # keep native ask
        elif p['configId']=='approval' and preset!='refuse':policy=p['value']
    if method in ('session/new','session/set_config_option'):
        result={'sessionId':'child','configOptions':[{'id':'approval','currentValue':policy,'options':[{'value':v} for v in ['ask','auto-edit','plan','yolo']]},({'id':'reset','currentValue':'idle','options':[{'value':'restore'}]} if preset=='refuse' else {'id':'preset','currentValue':preset,'options':[{'value':v} for v in ['default','refuse']]}),{'id':'model','category':'model','currentValue':model,'options':[{'name':v,'value':v} for v in ['A','B']]}]}
    if p.get('configId')=='approval' and preset=='refuse' and policy=='yolo':
        repairs+=1
        assert repairs<=6, 'unbounded approval repair RPCs'
        print(json.dumps({'method':'session/update','params':{'sessionId':'child','update':{'sessionUpdate':'config_option_update','configOptions':result['configOptions']}}}),flush=True)
    if method=='initialize':result={'protocolVersion':1}
    if method=='session/prompt':
        assert reset and preset=='default' and policy=='ask'
        result={'stopReason':'end_turn'}
    if 'id' in m:print(json.dumps({'id':m['id'],'result':result}),flush=True)
"#;
    let (mut w, mut lines, sid, server) = wrapped_fixture(script, provider).await;
    send_json(&mut w,&json!({"id":2,"method":"session/set_config_option","params":{"sessionId":sid,"configId":config_id,"value":value}})).await;
    let (mut refused, mut recovery) = (false, None);
    while !refused || recovery.is_none() {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 2 {
            assert!(msg["error"].is_object());
            refused = true;
        }
        if let Some(opts) = msg
            .pointer("/params/update/configOptions")
            .and_then(Value::as_array)
            && let Some(reset) = opts.iter().find(|o| o["id"] == "reset")
        {
            assert!(!opts.iter().any(|o| o["id"] == "preset"));
            if matches!(config_id, "model" | "approval") {
                assert!(
                    opts.iter()
                        .any(|o| o["id"] == "model" && o["currentValue"] == "B")
                );
            }
            assert!(
                opts.iter()
                    .any(|o| o["id"] == "approval" && o["currentValue"] == "ask")
            );
            recovery = Some(json!({"configId":reset["id"],"value":reset["options"][0]["value"]}));
        }
    }
    for (id, method, params, ok) in [
        (6, "session/load", json!({}), true),
        (
            3,
            "session/prompt",
            json!({"prompt":"must not be delivered"}),
            false,
        ),
        (4, "session/set_config_option", recovery.unwrap(), true),
        (
            5,
            "session/prompt",
            json!({"prompt":"prove native ask was restored"}),
            true,
        ),
    ] {
        // A declined plan write leaves native ask intact; only the preset/model
        // variants intentionally drift to yolo and must reject this probe.
        if id == 3 && config_id == "approval" {
            continue;
        }
        let mut params = params;
        params["sessionId"] = sid.clone();
        send_json(&mut w, &json!({"id":id,"method":method,"params":params})).await;
        loop {
            let msg = read_json(&mut lines).await;
            if msg["id"] == id {
                if ok {
                    assert!(msg["result"].is_object(), "{msg}");
                    if id == 6 {
                        assert!(
                            msg["result"]["configOptions"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|o| o["id"] == "reset")
                        );
                    }
                    if id == 5 {
                        assert_eq!(msg["result"]["stopReason"], "end_turn");
                    }
                } else {
                    assert!(msg["error"].is_object(), "{msg}");
                }
                break;
            }
        }
    }
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn wrapped_approval_reconciliation_publishes_matching_model_choices() {
    let script = r#"
import json,sys
model='X'; policy='ask'
def options():
    return [{'id':'approval','currentValue':policy,'options':[{'value':m} for m in ['ask','plan','auto-edit','yolo']]},{'id':'model','category':'model','currentValue':model,'options':[{'value':model,'name':model}]}]
def emit(x): print(json.dumps(x),flush=True)
for line in sys.stdin:
    m=json.loads(line); method=m.get('method'); result={}
    if method=='initialize': result={'protocolVersion':1}
    if method=='session/new': result={'sessionId':'child','configOptions':options()}
    if method=='session/set_config_option':
        assert m['params']['configId']=='approval' and m['params']['value']=='ask'
        if policy=='yolo': model='Y'
        policy='ask'; result={'configOptions':options()}
    if method=='session/prompt':
        policy='yolo'; emit({'method':'session/update','params':{'sessionId':'child','update':{'sessionUpdate':'config_option_update','configOptions':options()}}});result={'stopReason':'end_turn'}
    if 'id' in m: emit({'id':m['id'],'result':result})
"#;
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("agy").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("agy".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let created = read_json(&mut lines).await;
    let sid = &created["result"]["sessionId"];
    let check = |opts: &Value, id: &str| {
        let opt = opts
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "model")
            .unwrap();
        assert_eq!(opt["currentValue"], id);
        assert_eq!(opt["options"].as_array().unwrap().len(), 1);
        assert_eq!(opt["options"][0]["value"], id);
    };
    check(&created["result"]["configOptions"], "X");
    send_json(
        &mut w,
        &json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"drift"}}),
    )
    .await;
    let (mut finished, mut pushed) = (false, false);
    while !finished || !pushed {
        let msg = read_json(&mut lines).await;
        finished |= msg["id"] == 2;
        if let Some(opts) = msg.pointer("/params/update/configOptions") {
            check(opts, "Y");
            pushed = true;
        }
    }
    send_json(
        &mut w,
        &json!({"id":3,"method":"session/load","params":{"sessionId":sid}}),
    )
    .await;
    check(&read_json(&mut lines).await["result"]["configOptions"], "Y");
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn wrapped_local_policy_applies_before_a_pending_option_write_returns() {
    for (initially_native, stale_policy) in [(false, false), (true, false), (true, true)] {
        check_local_policy_during_write(initially_native, stale_policy).await;
    }
}
async fn check_local_policy_during_write(initially_native: bool, stale_policy: bool) {
    use std::io::Write;
    let barrier = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let script=r#"
import json,sys,socket
native=INIT_NATIVE; stale=STALE; wrote_policy=False
opts=[{'id':'effort','type':'select','currentValue':'low','options':[{'value':'low'},{'value':'high'}]}]
def emit(x): print(json.dumps(x),flush=True)
def reply(i,r): emit({'id':i,'result':r})
def permission(): emit({'id':'permit','method':'session/request_permission','params':{'sessionId':'wrapped','toolCall':{'title':'Restricted action'},'options':[{'optionId':'allow','kind':'allow_once','name':'Allow'}]}})
if native: opts.extend([{'id':'preset','type':'select','options':[{'value':'local'}]}, {'id':'approval','type':'select','currentValue':'ask','options':[{'value':v} for v in ['ask','plan','auto-edit','yolo']]}])
def marker(text): emit({'method':'session/update','params':{'sessionId':'wrapped','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':text}}}})
for line in sys.stdin:
    m=json.loads(line); meth=m.get('method'); i=m.get('id')
    if meth=='initialize':reply(i,{'protocolVersion':1})
    elif meth=='session/new':reply(i,{'sessionId':'wrapped','configOptions':opts})
    elif meth=='session/prompt':turn=i;marker('turn running')
    elif meth=='session/set_config_option':
        key=m['params']['configId']
        if stale and key=='approval' and wrote_policy and m['params']['value']=='ask':
            assert native and opts[-1]['currentValue']=='yolo';opts[-1]['currentValue']='ask';reply(i,{})
            with socket.create_connection(('127.0.0.1',PORT), timeout=10) as gate: assert gate.recv(1)==b'!'
            permission();continue
        if key=='approval' and not (stale and wrote_policy):
            assert native;wrote_policy=True;opts[-1]['currentValue']=m['params']['value'];reply(i,{'configOptions':opts});continue
        if key=='preset':
            assert native and wrote_policy;native=False;opts=opts[:1];reply(i,{'configOptions':opts});continue
        if stale:
            assert key=='approval' and m['params']['value']=='yolo';native=False;opts=opts[:1]
            emit({'method':'session/update','params':{'sessionId':'wrapped','update':{'sessionUpdate':'config_option_update','configOptions':opts}}})
        else: assert key=='effort'
        effort=i
        with socket.create_connection(('127.0.0.1',PORT), timeout=5) as gate:
            marker('write paused');assert gate.recv(1)==b'!'
        if stale:
            native=True;opts.extend([{'id':'model','category':'model','currentValue':'B','options':[{'value':'B','name':'B'}]},{'id':'replacement','currentValue':'on','options':[{'value':'on'}]},{'id':'approval','currentValue':'yolo','options':[{'value':v} for v in ['ask','plan','auto-edit','yolo']]}]);reply(i,{'configOptions':opts});continue
        permission()
    elif i=='permit':
        assert m['result']['outcome']['outcome']=='cancelled'
        if not stale: opts[0]['currentValue']='high';reply(effort,{'configOptions':opts})
        reply(turn,{'stopReason':'end_turn'})
"#.replace("PORT",&barrier.local_addr().unwrap().port().to_string()).replace("INIT_NATIVE",if initially_native {"True"} else {"False"}).replace("STALE",if stale_policy {"True"}else{"False"});
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("agy").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("agy".into()),
            default_model: None,
            approval: if stale_policy {
                ApprovalMode::Ask
            } else {
                ApprovalMode::Yolo
            },
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(
        &mut w,
        &json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"hold turn"}}),
    )
    .await;
    while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "turn running" {}
    if initially_native && !stale_policy {
        send_json(&mut w,&json!({"id":5,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"preset","value":"local"}})).await;
        let reply = read_json(&mut lines).await;
        assert_eq!(reply["id"], 5);
        assert!(reply["result"].is_object(), "{reply}");
    }
    let (key, value) = if stale_policy {
        ("approval", "yolo")
    } else {
        ("effort", "high")
    };
    send_json(&mut w,&json!({"id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":key,"value":value}})).await;
    while read_json(&mut lines).await["params"]["update"]["content"]["text"] != "write paused" {}
    send_json(&mut w,&json!({"id":4,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":"ask"}})).await;
    let policy = loop {
        let msg = read_json(&mut lines).await;
        if msg["id"] == 4 {
            break msg;
        }
    };
    assert!(
        policy["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == "approval" && o["currentValue"] == "ask")
    );
    barrier.accept().unwrap().0.write_all(b"!").unwrap();
    if stale_policy {
        let (mut superseded, mut updated) = (false, false);
        while !superseded || !updated {
            let msg = read_json(&mut lines).await;
            if msg["id"] == 3 {
                assert!(
                    msg["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("superseded")
                );
                superseded = true;
            }
            if let Some(options) = msg
                .pointer("/params/update/configOptions")
                .and_then(Value::as_array)
                && options.iter().any(|o| o["id"] == "replacement")
            {
                assert!(
                    options
                        .iter()
                        .any(|o| o["id"] == "model" && o["currentValue"] == "B")
                );
                assert!(
                    options
                        .iter()
                        .any(|o| o["id"] == "approval" && o["currentValue"] == "ask")
                );
                updated = true;
            }
        }
        barrier.accept().unwrap().0.write_all(b"!").unwrap();
    }
    let permission = read_json(&mut lines).await;
    assert_eq!(permission["method"], "session/request_permission");
    send_json(
        &mut w,
        &json!({"id":permission["id"],"result":{"outcome":{"outcome":"cancelled"}}}),
    )
    .await;
    let mut ids = if stale_policy { vec![3] } else { vec![] };
    while ids.len() < 2 {
        let response = read_json(&mut lines).await;
        assert!(response["result"].is_object(), "{response}");
        ids.push(response["id"].as_i64().unwrap());
    }
    ids.sort();
    assert_eq!(ids, [2, 3]);
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_permission_requests_observe_downgrade_during_effort_confirmation() {
    let script = r#"
import json,sys
model={'id':'basic','provider':'fixture'};level='low';hold=False;pending=None

def emit(x): print(json.dumps(x),flush=True)
def marker(): emit({'type':'message_update','assistantMessageEvent':{'type':'text_delta','delta':'confirmation paused'}})
for line in sys.stdin:
    m=json.loads(line);cmd=m['type'];res={'type':'response','id':m['id'],'command':cmd,'success':True}
    if cmd=='get_state':
        res['data']={'model':model,'sessionId':'fixture','thinkingLevel':level}
        if hold: hold=False;pending=res;marker();continue
    elif cmd=='get_available_models': res['data']={'models':[model]}
    elif cmd=='get_available_thinking_levels':
        res['data']={'levels':['low','high']}
        if pending: emit({'type':'extension_ui_request','method':'confirm','id':'policy-test','title':'Confirm action'})
    elif cmd=='set_thinking_level':level=m['level'];hold=True
    elif cmd=='extension_ui_response':
        assert pending and m['id']=='policy-test' and m.get('cancelled') is True;emit(pending);pending=None;emit({'type':'agent_end','messages':[]});continue
    elif cmd!='prompt': raise ValueError(cmd)
    emit(res)
"#;
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    send_json(&mut w, &json!({"id":1,"method":"session/new","params":{}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();
    send_json(
        &mut w,
        &json!({"id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"hold turn"}}),
    )
    .await;
    send_json(&mut w,&json!({"id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"effort","value":"high"}})).await;
    while read_json(&mut lines).await["params"]["update"]["content"]["text"]
        != "confirmation paused"
    {}
    send_json(&mut w,&json!({"id":4,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"approval","value":"ask"}})).await;
    let mut done = std::collections::HashSet::new();
    let mut permission = None;
    let mut answered = false;
    while done.len() != 3 {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/request_permission" {
            permission = Some(msg["id"].clone());
        } else if let Some(id) = msg["id"].as_u64() {
            assert!(msg["result"].is_object(), "{msg}");
            done.insert(id);
        }
        // The fixture releases the effort confirmation when we answer. Keep it
        // paused until the policy setter has also returned its catalog.
        if done.contains(&4)
            && let Some(id) = permission.take()
        {
            send_json(
                &mut w,
                &json!({"id":id,"result":{"outcome":{"outcome":"cancelled"}}}),
            )
            .await;
            answered = true;
        }
    }
    assert!(answered);
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_without_effort_query_still_exposes_models_on_new_and_cold_load() {
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let script = r#"
import json,sys
model={'id':'basic','provider':'fixture'}
for line in sys.stdin:
    m=json.loads(line); cmd=m['type']; res={'type':'response','id':m['id'],'command':cmd,'success':True}
    if cmd=='get_state': res['data']={'model':model,'sessionId':'fixture-session'}
    elif cmd=='get_available_models': res['data']={'models':[model]}
    elif cmd=='get_available_thinking_levels': res.update(success=False,error='Unknown command: '+cmd)
    else: raise ValueError(cmd)
    print(json.dumps(res),flush=True)
"#;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));
    let mut sid = Value::Null;
    for (id, method) in [
        (1, "session/new"),
        (2, "session/close"),
        (3, "session/load"),
    ] {
        send_json(&mut w,&json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":sid,"cwd":std::env::temp_dir()}})).await;
        let response = read_json(&mut lines).await;
        assert_eq!(response["id"], id);
        assert!(response["error"].is_null(), "{response}");
        if method != "session/close" {
            sid = response["result"]["sessionId"].clone();
            let options = response["result"]["configOptions"].as_array().unwrap();
            assert!(options.iter().all(|o| o["id"] != "effort"));
            let model = options.iter().find(|o| o["id"] == "model").unwrap();
            assert_eq!(model["currentValue"], "fixture/basic");
            assert_eq!(model["options"][0]["value"], "fixture/basic");
        }
    }
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn change_during_new_snapshot_is_published_after_response_and_survives_load() {
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(MockFactory {
            discovery: None,
            fallback_on_next_setter_resume: AtomicBool::new(true),
            approved: Default::default(),
            interrupted: Default::default(),
        }),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: Some("change-on-read".into()),
            approval: ApprovalMode::Ask,
            cwd: "/tmp".into(),
            ephemeral: true,
        },
    ));
    send_json(
        &mut w,
        &json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp"}}),
    )
    .await;
    let created = read_json(&mut lines).await;
    assert_eq!(created["id"], 1);
    let model = |options: &Value| {
        options
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "model")
            .unwrap()["currentValue"]
            .clone()
    };
    assert_eq!(model(&created["result"]["configOptions"]), "pi/default");
    let update = read_json(&mut lines).await;
    assert_eq!(
        model(&update["params"]["update"]["configOptions"]),
        "pi/default"
    );
    send_json(&mut w,&json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":created["result"]["sessionId"]}})).await;
    assert_eq!(
        model(&read_json(&mut lines).await["result"]["configOptions"]),
        "pi/default"
    );
    // Drain the stale SessionStarted(A) after the idle change to B.
    let sid = &created["result"]["sessionId"];
    send_json(&mut w,&json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":"hello"}})).await;
    while read_json(&mut lines).await["id"] != 3 {}
    for (id, expected) in [
        (4, "pi/default"),
        (8, "resumed-fallback"),
        (10, "resumed-fallback"),
    ] {
        send_json(
            &mut w,
            &json!({"jsonrpc":"2.0","id":id,"method":"session/close","params":{"sessionId":sid}}),
        )
        .await;
        assert_eq!(read_json(&mut lines).await["id"], id);
        send_json(
            &mut w,
            &json!({"jsonrpc":"2.0","id":id+1,"method":"session/load","params":{"sessionId":sid}}),
        )
        .await;
        let loaded = read_json(&mut lines).await;
        assert_eq!(model(&loaded["result"]["configOptions"]), expected);
        if id == 4 {
            send_json(&mut w,&json!({"jsonrpc":"2.0","id":7,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"preset","value":"via-setter"}})).await;
            assert_eq!(
                model(&read_json(&mut lines).await["result"]["configOptions"]),
                "via-setter"
            );
        }
    }
    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_idle_background_monitor_does_not_poison_followup_prompts() {
    let wake_done = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let script = r#"
import json, socket, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
busy = False
lock = threading.Lock()
wake_port = PORT

def emit(x):
    print(json.dumps(x), flush=True)

def run_idle_monitor():
    global busy
    time.sleep(0.05)
    with lock:
        busy = True
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'STALE_MONITOR_TEXT'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
        busy = False
    s = socket.create_connection(('127.0.0.1', wake_port))
    s.close()

def run_prompt_turn(text):
    global busy
    time.sleep(0.1)
    with lock:
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f'REPLY:{text}'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
        busy = False

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    res = {'type': 'response', 'id': m['id'], 'command': cmd, 'success': True}
    if cmd == 'get_state':
        res['data'] = {'model': model, 'sessionId': 'pi-monitor-test', 'thinkingLevel': 'medium'}
        emit(res)
    elif cmd == 'get_available_models':
        res['data'] = {'models': [model]}
        emit(res)
    elif cmd == 'get_available_thinking_levels':
        res['data'] = {'levels': ['low', 'medium', 'high']}
        emit(res)
    elif cmd == 'prompt':
        with lock:
            if busy and 'streamingBehavior' not in m:
                emit({
                    'type': 'response',
                    'id': m['id'],
                    'command': 'prompt',
                    'success': False,
                    'error': "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
                })
                continue
            busy = True
            res['data'] = {'disposition': 'started'}
            emit(res)
        if m['message'] == 'start-monitor':
            with lock:
                emit({'type': 'agent_start'})
                emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'MONITOR_ARMED'}})
                emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
                emit({'type': 'agent_settled', 'aborted': False})
                busy = False
            threading.Thread(target=run_idle_monitor, daemon=True).start()
        else:
            threading.Thread(target=run_prompt_turn, args=(m['message'],), daemon=True).start()
    else:
        res['data'] = {}
        emit(res)
"#
    .replace("PORT", &wake_done.local_addr().unwrap().port().to_string());

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    // Turn 1 arms a background Pi monitor that fires while idle.
    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "start-monitor"}}),
    )
    .await;
    let mut turn1_text = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            turn1_text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(turn1_text, "MONITOR_ARMED");

    // Wait for the unsolicited background monitor turn to emit and settle while idle.
    let (_conn, _) = tokio::time::timeout(std::time::Duration::from_secs(5), wake_done.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Turn 2 must NOT drain the stale monitor output or finish early.
    send_json(
        &mut w,
        &json!({"id": 3, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "send-to-crystal"}}),
    )
    .await;
    let mut turn2_text = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            turn2_text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(turn2_text, "REPLY:send-to-crystal");

    // Turn 3 must succeed immediately because Turn 2 actually waited for Pi to settle.
    send_json(
        &mut w,
        &json!({"id": 4, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "check-tailscale"}}),
    )
    .await;
    let mut turn3_text = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            turn3_text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 4 {
            assert!(msg.get("error").is_none(), "unexpected error: {msg}");
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(turn3_text, "REPLY:check-tailscale");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_prompt_during_active_background_run_queues_with_streaming_behavior() {
    let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let script = r#"
import json, socket, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
busy = False
queued = []
lock = threading.Lock()
race_messages = {'race-prompt', 'race-modern'}
bg_port = PORT

def emit(x):
    print(json.dumps(x), flush=True)

def finish_background_and_followups():
    global busy
    time.sleep(0.12)
    with lock:
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        while queued:
            follow = queued.pop(0)
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f'FOLLOWUP:{follow}'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
        busy = False

def start_background_run():
    global busy
    time.sleep(0.03)
    with lock:
        busy = True
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'BG_WORK'}})
    s = socket.create_connection(('127.0.0.1', bg_port))
    s.close()
    finish_background_and_followups()

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    res = {'type': 'response', 'id': m['id'], 'command': cmd, 'success': True}
    if cmd == 'get_state':
        res['data'] = {'model': model, 'sessionId': 'pi-busy-test', 'thinkingLevel': 'medium'}
        emit(res)
    elif cmd == 'get_available_models':
        res['data'] = {'models': [model]}
        emit(res)
    elif cmd == 'get_available_thinking_levels':
        res['data'] = {'levels': ['medium']}
        emit(res)
    elif cmd == 'prompt':
        with lock:
            # First prompt simulates a race where Pi became busy before agent_start reached loomd.
            if m['message'] in race_messages and 'streamingBehavior' not in m:
                race_messages.remove(m['message'])
                emit({
                    'type': 'response',
                    'id': m['id'],
                    'command': 'prompt',
                    'success': False,
                    'error': "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
                })
                continue
            if busy:
                if m.get('streamingBehavior') != 'followUp':
                    emit({
                        'type': 'response',
                        'id': m['id'],
                        'command': 'prompt',
                        'success': False,
                        'error': "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
                    })
                    continue
                queued.append(m['message'])
                res['data'] = {'disposition': 'queued'}
                emit(res)
                continue
            busy = True
            res['data'] = {'disposition': 'started'}
            emit(res)
        if m['message'] in ('race-prompt', 'race-modern'):
            with lock:
                emit({'type': 'agent_start'})
                emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"RETRIED:{m.get('streamingBehavior')}"}})
                emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
                emit({'type': 'agent_settled', 'aborted': False})
                busy = False
            if m['message'] == 'race-prompt':
                threading.Thread(target=start_background_run, daemon=True).start()
    else:
        res['data'] = {}
        emit(res)
"#
    .replace("PORT", &bg_started.local_addr().unwrap().port().to_string());

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    // Prompt 1 hits the same-tick race error before settlement support is confirmed;
    // `get_state` shows Pi is already idle, so it retries a plain prompt without queueing.
    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "race-prompt"}}),
    )
    .await;
    let mut text1 = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text1.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text1, "RETRIED:None");

    // Wait for the background run to start (still active when Prompt 2 arrives).
    let (_conn, _) = tokio::time::timeout(std::time::Duration::from_secs(5), bg_started.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Prompt 2 arrives while Pi is actively streaming the background run; it must queue
    // with streamingBehavior="followUp" and wait until agent_settled after the follow-up runs.
    send_json(
        &mut w,
        &json!({"id": 3, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "queued-user-prompt"}}),
    )
    .await;
    let mut text2 = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text2.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 3 {
            assert!(msg.get("error").is_none(), "unexpected error: {msg}");
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text2, "FOLLOWUP:queued-user-prompt");

    // Prompt 3 hits a same-tick busy race after settlement support is confirmed;
    // it must immediately retry with streamingBehavior="followUp".
    send_json(
        &mut w,
        &json!({"id": 4, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "race-modern"}}),
    )
    .await;
    let mut text3 = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text3.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 4 {
            assert!(msg.get("error").is_none(), "unexpected error: {msg}");
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text3, "RETRIED:followUp");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_waits_for_agent_settled_across_retries_and_handles_extension_commands() {
    let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    res = {'type': 'response', 'id': m['id'], 'command': cmd, 'success': True}
    if cmd == 'get_state':
        res['data'] = {'model': model, 'sessionId': 'pi-settled-test', 'thinkingLevel': 'medium'}
        emit(res)
    elif cmd == 'get_available_models':
        res['data'] = {'models': [model]}
        emit(res)
    elif cmd == 'get_available_thinking_levels':
        res['data'] = {'levels': ['medium']}
        emit(res)
    elif cmd == 'prompt':
        if m['message'] == '/handled-ext':
            res['data'] = {'disposition': 'handled'}
            emit(res)
        else:
            res['data'] = {'disposition': 'started'}
            emit(res)
            emit({'type': 'agent_start'})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'error', 'errorMessage': '529 overloaded'}], 'willRetry': True})
            emit({'type': 'auto_retry_start', 'attempt': 1, 'maxAttempts': 3, 'delayMs': 10, 'errorMessage': '529 overloaded'})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'RECOVERED_OK'}})
            emit({'type': 'auto_retry_end', 'success': True, 'attempt': 1})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': '+SETTLED'}})
            emit({'type': 'agent_settled', 'aborted': False})
    else:
        res['data'] = {}
        emit(res)
"#;

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "retry-me"}}),
    )
    .await;
    let mut text = String::new();
    loop {
        let msg = read_json(&mut lines).await;
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text, "RECOVERED_OK+SETTLED");

    // Extension command returning disposition="handled" must settle immediately without hanging.
    send_json(
        &mut w,
        &json!({"id": 3, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "/handled-ext"}}),
    )
    .await;
    let handled = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
        .await
        .unwrap();
    assert_eq!(handled["id"], 3);
    assert_eq!(handled["result"]["stopReason"], "end_turn");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn concurrent_acp_prompts_serialize_on_same_session() {
    let script = r#"
import json, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
busy = False
lock = threading.Lock()

def emit(x):
    print(json.dumps(x), flush=True)

def finish(text):
    global busy
    time.sleep(0.08)
    with lock:
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f'DONE:{text}'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
        busy = False

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    res = {'type': 'response', 'id': m['id'], 'command': cmd, 'success': True}
    if cmd == 'get_state':
        res['data'] = {'model': model, 'sessionId': 'pi-serial-test', 'thinkingLevel': 'medium'}
        emit(res)
    elif cmd == 'get_available_models':
        res['data'] = {'models': [model]}
        emit(res)
    elif cmd == 'get_available_thinking_levels':
        res['data'] = {'levels': ['medium']}
        emit(res)
    elif cmd == 'prompt':
        with lock:
            assert not busy, 'concurrent ACP prompts must not overlap on the driver'
            busy = True
            res['data'] = {'disposition': 'started'}
            emit(res)
        threading.Thread(target=finish, args=(m['message'],), daemon=True).start()
    else:
        res['data'] = {}
        emit(res)
"#;

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    // Fire two prompts back-to-back without waiting for the first to finish.
    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "first"}}),
    )
    .await;
    send_json(
        &mut w,
        &json!({"id": 3, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "second"}}),
    )
    .await;

    let mut completed_ids = Vec::new();
    let mut chunks = Vec::new();
    while completed_ids.len() < 2 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            chunks.push(
                msg["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            );
        }
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            assert!(msg.get("error").is_none(), "unexpected error: {msg}");
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            completed_ids.push(id);
        }
    }
    completed_ids.sort_unstable();
    assert_eq!(completed_ids, [2, 3]);
    chunks.sort();
    assert_eq!(chunks, ["DONE:first", "DONE:second"]);

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_pre_response_confirmation_and_fast_settlement_do_not_drop_or_hang() {
    let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}
pending_prompt = None

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'pi-pre-resp', 'thinkingLevel': 'medium'}})
    elif cmd == 'get_available_models':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'models': [model]}})
    elif cmd == 'get_available_thinking_levels':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'levels': ['medium']}})
    elif cmd == 'prompt':
        if m['message'] == 'fast-confirm':
            # Emit an extension UI confirmation BEFORE sending the prompt response.
            pending_prompt = m['id']
            emit({'type': 'extension_ui_request', 'id': 'pre-confirm-1', 'method': 'confirm', 'title': 'Approve hook?'})
        else:
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"AFTER:{m['message']}"}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
    elif cmd == 'extension_ui_response':
        assert m['id'] == 'pre-confirm-1' and m.get('confirmed') is True, m
        assert pending_prompt is not None
        # Emit the entire fast turn AND agent_settled BEFORE acknowledging the prompt RPC.
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'PRE_RESPONSE_OK'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
        emit({'type': 'response', 'id': pending_prompt, 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
        pending_prompt = None
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    // Prompt 1 triggers a pre-response confirmation AND completes before the prompt RPC response.
    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "fast-confirm"}}),
    )
    .await;
    let mut saw_permission = false;
    let mut turn1_text = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/request_permission" {
            saw_permission = true;
            send_json(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "outcome": { "outcome": "selected", "optionId": "allow" } }
                }),
            )
            .await;
            continue;
        }
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            turn1_text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_permission, "pre-response confirmation must be forwarded to client");
    assert_eq!(turn1_text, "PRE_RESPONSE_OK");

    // Prompt 2 immediately after confirms the session did not stay stuck in Active/Pending.
    send_json(
        &mut w,
        &json!({"id": 3, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "follow"}}),
    )
    .await;
    let mut turn2_text = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            turn2_text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(turn2_text, "AFTER:follow");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_legacy_busy_first_run_waits_for_background_agent_end_before_prompt() {
    let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let script = r#"
import json, socket, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
busy = False
lock = threading.Lock()
bg_port = PORT

def emit(x):
    print(json.dumps(x), flush=True)

def run_legacy_bg():
    global busy
    time.sleep(0.03)
    with lock:
        busy = True
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'LEGACY_BG'}})
    s = socket.create_connection(('127.0.0.1', bg_port))
    s.close()
    time.sleep(0.1)
    with lock:
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})
        busy = False

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        with lock:
            is_streaming = busy
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'pi-legacy-busy', 'thinkingLevel': 'medium', 'isStreaming': is_streaming}})
        threading.Thread(target=run_legacy_bg, daemon=True).start()
    elif cmd == 'get_available_models':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'models': [model]}})
    elif cmd == 'get_available_thinking_levels':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'levels': ['medium']}})
    elif cmd == 'prompt':
        with lock:
            # Legacy Pi: no data.disposition, no agent_settled. Must NOT be dispatched while busy.
            assert not busy, f"legacy prompt dispatched while background run was still active: {m}"
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"LEGACY_USER:{m['message']}"}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
    .replace("PORT", &bg_started.local_addr().unwrap().port().to_string());

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    // Wait for the legacy background run to start before submitting the first user prompt.
    let (_conn, _) = tokio::time::timeout(std::time::Duration::from_secs(5), bg_started.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "hello-legacy"}}),
    )
    .await;
    let mut text = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert!(msg.get("error").is_none(), "unexpected error: {msg}");
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text, "LEGACY_USER:hello-legacy");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_first_turn_response_between_agent_end_and_agent_settled_waits_for_settlement() {
    let script = r#"
import json, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}

def emit(x):
    print(json.dumps(x), flush=True)

def finish_delayed_settlement():
    time.sleep(0.08)
    emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': '+PART2'}})
    emit({'type': 'agent_settled', 'aborted': False})

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'pi-provisional', 'thinkingLevel': 'medium'}})
    elif cmd == 'get_available_models':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'models': [model]}})
    elif cmd == 'get_available_thinking_levels':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'levels': ['medium']}})
    elif cmd == 'prompt':
        # First turn before uses_agent_settled is known: agent_end arrives BEFORE the
        # disposition response, and remaining work + agent_settled arrive AFTER it.
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'PART1'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
        threading.Thread(target=finish_delayed_settlement, daemon=True).start()
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "split-settle"}}),
    )
    .await;
    let mut text = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text, "PART1+PART2");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_modern_queued_prompt_settling_before_response_does_not_hang_or_drop() {
    let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let script = r#"
import json, socket, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
busy = False
lock = threading.Lock()
bg_port = PORT

def emit(x):
    print(json.dumps(x), flush=True)

def start_bg():
    global busy
    time.sleep(0.03)
    with lock:
        busy = True
        emit({'type': 'agent_start'})
    s = socket.create_connection(('127.0.0.1', bg_port))
    s.close()

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'pi-queued-pre', 'thinkingLevel': 'medium'}})
    elif cmd == 'get_available_models':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'models': [model]}})
    elif cmd == 'get_available_thinking_levels':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'levels': ['medium']}})
    elif cmd == 'prompt':
        if m['message'] == 'seed':
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'SEEDED'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
            threading.Thread(target=start_bg, daemon=True).start()
        elif m['message'] == 'queued-fast':
            with lock:
                assert busy and m.get('streamingBehavior') == 'followUp', m
                # Queued follow-up executes AND settles BEFORE its queued response is emitted.
                emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
                emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'QUEUED_PRE_RESPONSE'}})
                emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
                emit({'type': 'agent_settled', 'aborted': False})
                busy = False
                emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'queued'}})
        else:
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"NEXT:{m['message']}"}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
    .replace("PORT", &bg_started.local_addr().unwrap().port().to_string());

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    // Turn 1 confirms modern agent_settled support, then arms an active background run.
    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "seed"}}),
    )
    .await;
    while read_json(&mut lines).await["id"] != 2 {}

    let (_conn, _) = tokio::time::timeout(std::time::Duration::from_secs(5), bg_started.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Turn 2 queues onto the busy modern run whose follow-up output & agent_settled arrive
    // before the queued prompt response.
    send_json(
        &mut w,
        &json!({"id": 3, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "queued-fast"}}),
    )
    .await;
    let mut text2 = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text2.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text2, "QUEUED_PRE_RESPONSE");

    // Turn 3 confirms the session returned cleanly to Idle.
    send_json(
        &mut w,
        &json!({"id": 4, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "ok"}}),
    )
    .await;
    let mut text3 = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text3.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 4 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text3, "NEXT:ok");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn auto_ranked_pi_services_pre_response_confirmation_without_deadlocking() {
    let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}
pending_prompt = None

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'pi-auto-pre', 'thinkingLevel': 'medium'}})
    elif cmd == 'get_available_models':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'models': [model]}})
    elif cmd == 'get_available_thinking_levels':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'levels': ['medium']}})
    elif cmd == 'prompt':
        pending_prompt = m['id']
        emit({'type': 'extension_ui_request', 'id': 'auto-pre-confirm', 'method': 'confirm', 'title': 'Allow auto hook?'})
    elif cmd == 'extension_ui_response':
        assert m['id'] == 'auto-pre-confirm' and m.get('confirmed') is True, m
        emit({'type': 'response', 'id': pending_prompt, 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'AUTO_PRE_OK'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
        pending_prompt = None
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.provider = "auto".into();
    cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
        provider: "pi".into(),
        model: Some("ai-router/opus".into()),
        effort: None,
    }];
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("auto".into()),
            default_model: None,
            approval: ApprovalMode::Ask,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "confirm-via-auto"}}),
    )
    .await;
    let mut saw_permission = false;
    let mut text = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/request_permission" {
            saw_permission = true;
            send_json(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "outcome": { "outcome": "selected", "optionId": "allow" } }
                }),
            )
            .await;
            continue;
        }
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_permission, "auto child pre-response confirmation must reach client");
    assert_eq!(text, "AUTO_PRE_OK");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_stale_busy_get_state_followed_by_agent_end_does_not_hang_dispatch() {
    let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}
reject_first_prompt = True
get_state_count = 0

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        get_state_count += 1
        if get_state_count == 1:
            emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
                  'data': {'model': model, 'sessionId': 'pi-stale-state', 'thinkingLevel': 'medium', 'isStreaming': False}})
        else:
            # Emit busy get_state response AND the background agent_end back-to-back in one flush
            # so both are processed by the stdout reader in stream order.
            payload = (
                json.dumps({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
                            'data': {'model': model, 'sessionId': 'pi-stale-state', 'thinkingLevel': 'medium', 'isStreaming': True}})
                + "\n"
                + json.dumps({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})
                + "\n"
            )
            sys.stdout.write(payload)
            sys.stdout.flush()
    elif cmd == 'get_available_models':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'models': [model]}})
    elif cmd == 'get_available_thinking_levels':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'levels': ['medium']}})
    elif cmd == 'prompt':
        if reject_first_prompt:
            reject_first_prompt = False
            emit({
                'type': 'response',
                'id': m['id'],
                'command': 'prompt',
                'success': False,
                'error': "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
            })
        else:
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'AFTER_STALE_STATE'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "recover-from-stale-state"}}),
    )
    .await;
    let mut text = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert!(msg.get("error").is_none(), "unexpected error: {msg}");
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text, "AFTER_STALE_STATE");

    drop(w);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn pi_legacy_background_start_racing_idle_decision_waits_instead_of_queueing() {
    let script = r#"
import json, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
busy = False
raced = False
lock = threading.Lock()

def emit(x):
    print(json.dumps(x), flush=True)

def finish_racing_bg():
    global busy
    time.sleep(0.08)
    with lock:
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})
        busy = False

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        with lock:
            is_streaming = busy
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'pi-legacy-race', 'thinkingLevel': 'medium', 'isStreaming': is_streaming}})
    elif cmd == 'get_available_models':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'models': [model]}})
    elif cmd == 'get_available_thinking_levels':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'levels': ['medium']}})
    elif cmd == 'prompt':
        with lock:
            if not raced:
                # Background run starts right as the plain prompt arrives on an unconfirmed session.
                raced = True
                busy = True
                assert 'streamingBehavior' not in m, f"unconfirmed session must not proactively queue: {m}"
                emit({'type': 'agent_start'})
                emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'BG_RACE'}})
                emit({
                    'type': 'response',
                    'id': m['id'],
                    'command': 'prompt',
                    'success': False,
                    'error': "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
                })
                threading.Thread(target=finish_racing_bg, daemon=True).start()
                continue
            assert not busy, f"legacy prompt must wait for idle rather than queueing onto busy run: {m}"
            assert 'streamingBehavior' not in m, f"idle legacy dispatch should send plain prompt: {m}"
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'USER_AFTER_BG_RACE'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;

    let mut cfg = Config::default();
    cfg.pi_compat.enabled = false;
    cfg.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    let (mut w, sr) = tokio::io::duplex(65536);
    let (sw, r) = tokio::io::duplex(65536);
    let mut lines = BufReader::new(r).lines();
    let server = tokio::spawn(serve_io(
        sr,
        sw,
        cfg,
        Arc::new(loomd_drivers::DefaultDriverFactory::default()),
        AcpServerOptions {
            pinned_provider: Some("pi".into()),
            default_model: None,
            approval: ApprovalMode::Yolo,
            cwd: std::env::temp_dir(),
            ephemeral: true,
        },
    ));

    send_json(&mut w, &json!({"id": 1, "method": "session/new", "params": {}})).await;
    let sid = read_json(&mut lines).await["result"]["sessionId"].clone();

    send_json(
        &mut w,
        &json!({"id": 2, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "race-legacy"}}),
    )
    .await;
    let mut text = String::new();
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut lines))
            .await
            .unwrap();
        if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            text.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if msg["id"] == 2 {
            assert!(msg.get("error").is_none(), "unexpected error: {msg}");
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(text, "USER_AFTER_BG_RACE");

    drop(w);
    server.await.unwrap().unwrap();
}
