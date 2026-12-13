use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use loomd_core::{
    ApprovalDecision, ApprovalMode, ApprovalOption, ApprovalOptionKind, ApprovalRequest, CoreError,
    DriverCapabilities, DriverSession, McpServerSpec, ModelInfo, ProviderConfig, ProviderDriver,
    Result, RuntimeEvent, SessionStartOptions, StopReason, ThinkingLevel, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::process::Child;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};

use crate::process::{shutdown_child, spawn_line_process};

/// Standards-compliant Agent Client Protocol (ACP) JSON-RPC 2.0 client driver.
///
/// Works out of the box with `agy acp`, `gemini --acp`, `opencode acp`, `agent acp` (Cursor),
/// `loomd acp`, and any future ACP-compliant coding agent CLI.
#[derive(Debug, Default)]
pub struct AcpDriver;

struct PendingRpc {
    reply: oneshot::Sender<std::result::Result<Value, String>>,
    requested_model: Option<String>,
    requested_approval: Option<ApprovalMode>,
    /// Mapped native permission-mode write: `(Some(config_id), value)` for `session/set_config_option`,
    /// or `(None, mode_id)` for `session/set_mode`.
    requested_mode: Option<(Option<String>, String)>,
}
type RpcPendingMap = Arc<Mutex<Option<HashMap<u64, PendingRpc>>>>;

struct PendingApproval {
    rpc_id: Value,
    options: Vec<ApprovalOption>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeApprovalTarget {
    /// Wrapped agent advertises exact loomd-compatible `configId = "approval"` with all 4 modes.
    ExactConfig { value: &'static str },
    /// Wrapped agent advertises a permission/plan `configOptions` select (e.g. `agy` / `opencode` `id = "mode"`).
    ModeConfig { config_id: String, value: String },
    /// Wrapped agent advertises permission/plan `modes.availableModes` (updated via `session/set_mode`).
    SessionMode { mode_id: String },
}

impl NativeApprovalTarget {
    fn value(&self) -> &str {
        match self {
            Self::ExactConfig { value } => value,
            Self::ModeConfig { value, .. } => value,
            Self::SessionMode { mode_id } => mode_id,
        }
    }
}

/// Config options are replacement snapshots. Legacy models are independent and
/// survive an options-only update. Publish raw and typed views under one lock.
#[derive(Default)]
struct Catalog {
    // Once a native exact-approval policy write succeeds, keep checking explicit reports of drift.
    controlled_approval: bool,
    options: Vec<Value>,
    modes: Value,
    // Best-effort mapped mode values rejected by the child, keyed by `"config:<id>:<val>"` or `"mode:<val>"`.
    rejected_mapped_modes: HashSet<String>,
    legacy_models: Value,
    // A catalog-less agent can still acknowledge a model switch.
    confirmed_model: Option<String>,
    current_model: Option<String>,
    models: Vec<ModelInfo>,
    model_id: Option<String>,
    thinking: Option<ThinkingLevel>,
    thinking_id: Option<String>,
    levels: Vec<ThinkingLevel>,
}

impl Catalog {
    fn supports_exact_native_approval(&self) -> bool {
        fn has_choice(entries: &[Value], mode: &str) -> bool {
            entries
                .iter()
                .any(|entry| match entry["options"].as_array() {
                    Some(group) => has_choice(group, mode),
                    None => entry["value"].as_str() == Some(mode),
                })
        }
        self.options.iter().any(|option| {
            option["id"] == "approval"
                && option["options"].as_array().is_some_and(|values| {
                    ["ask", "auto-edit", "yolo", "plan"]
                        .iter()
                        .all(|mode| has_choice(values, mode))
                })
        })
    }

    fn exact_approval_active(&self) -> bool {
        self.supports_exact_native_approval()
            || (self.controlled_approval && self.options.iter().any(|o| o["id"] == "approval"))
    }

    fn mode_config_option(&self) -> Option<(&Value, String, Vec<String>)> {
        if self.exact_approval_active() {
            return None;
        }
        for option in &self.options {
            let Some(id) = option["id"].as_str() else {
                continue;
            };
            if matches!(id, "provider" | "approval") {
                continue;
            }
            let is_mode = id == "mode" || option["category"].as_str() == Some("mode");
            if !is_mode {
                continue;
            }
            let Some(entries) = option["options"].as_array() else {
                continue;
            };
            let choices = collect_acp_option_values(entries);
            if has_permission_mode_choices(&choices) {
                return Some((option, id.to_owned(), choices));
            }
        }
        None
    }

    fn session_mode_choices(&self) -> Option<(Option<&str>, Vec<String>)> {
        if self.exact_approval_active() || self.options.iter().any(|o| o["id"] == "provider") {
            return None;
        }
        let entries = self.modes.get("availableModes")?.as_array()?;
        let ids: Vec<String> = entries
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if !has_permission_mode_choices(&ids) {
            return None;
        }
        let current = self.modes.get("currentModeId").and_then(Value::as_str);
        Some((current, ids))
    }

    fn owned_mode_config_id(&self) -> Option<String> {
        self.mode_config_option().map(|(_, id, _)| id)
    }

    fn exposed_options(&self) -> Vec<Value> {
        let owned_mode_id = self.owned_mode_config_id();
        match owned_mode_id {
            Some(ref hidden) => self
                .options
                .iter()
                .filter(|opt| opt["id"].as_str() != Some(hidden.as_str()))
                .cloned()
                .collect(),
            None => self.options.clone(),
        }
    }

    fn native_approval_target(&self, mode: ApprovalMode) -> Option<NativeApprovalTarget> {
        if self.supports_exact_native_approval() {
            return Some(NativeApprovalTarget::ExactConfig {
                value: mode.as_str(),
            });
        }
        if self.exact_approval_active() {
            return None;
        }
        if let Some((_, config_id, choices)) = self.mode_config_option()
            && let Some(value) = select_permission_mode_value(&choices, mode)
            && !self
                .rejected_mapped_modes
                .contains(&format!("config:{config_id}:{value}"))
        {
            return Some(NativeApprovalTarget::ModeConfig { config_id, value });
        }
        if let Some((_, ids)) = self.session_mode_choices()
            && let Some(mode_id) = select_permission_mode_value(&ids, mode)
            && !self
                .rejected_mapped_modes
                .contains(&format!("mode:{mode_id}"))
        {
            return Some(NativeApprovalTarget::SessionMode { mode_id });
        }
        None
    }

    fn current_target_value(&self, target: &NativeApprovalTarget) -> Option<&str> {
        match target {
            NativeApprovalTarget::ExactConfig { .. } => self
                .options
                .iter()
                .find(|o| o["id"] == "approval")
                .and_then(|o| o["currentValue"].as_str()),
            NativeApprovalTarget::ModeConfig { config_id, .. } => self
                .options
                .iter()
                .find(|o| o["id"].as_str() == Some(config_id.as_str()))
                .and_then(|o| o["currentValue"].as_str()),
            NativeApprovalTarget::SessionMode { .. } => {
                self.modes.get("currentModeId").and_then(Value::as_str)
            }
        }
    }

    // A removed selector cannot enforce a native policy. Keep the history bit
    // so an incompatible selector reappearing later is still checked for drift.
    fn approval_is_local(&self) -> bool {
        !self.exact_approval_active()
            && self.mode_config_option().is_none()
            && self.session_mode_choices().is_none()
    }

    fn approval_is_local_for(&self, mode: ApprovalMode) -> bool {
        if self.exact_approval_active() {
            return false;
        }
        match self.native_approval_target(mode) {
            None => true,
            Some(target) => self.current_target_value(&target) == Some(target.value()),
        }
    }

    fn approval_conflicts(&self, mode: ApprovalMode) -> bool {
        if self.exact_approval_active() {
            return self.options.iter().any(|o| {
                o["id"] == "approval"
                    && o["currentValue"]
                        .as_str()
                        .is_some_and(|v| v != mode.as_str())
            });
        }
        if let Some(target) = self.native_approval_target(mode) {
            return self
                .current_target_value(&target)
                .is_some_and(|v| v != target.value());
        }
        false
    }

    /// Return whether an observer's catalog changed, not merely whether the
    /// provider sent a snapshot. Some children echo it on every policy write.
    fn apply(&mut self, payload: &Value) -> bool {
        let prev_mode_choices = self.mode_config_option().map(|(_, id, c)| (id, c));
        let prev_session_modes = self.modes.get("availableModes").cloned();
        let changed = payload["configOptions"]
            .as_array()
            .is_some_and(|opts| opts != &self.options)
            || payload
                .get("models")
                .is_some_and(|models| models != &self.legacy_models);
        // An empty setter reply can update these independently of the raw options.
        let previous_model = self.current_model.take();
        let previous_thinking = self.thinking;
        if let Some(options) = payload["configOptions"].as_array() {
            self.options.clone_from(options);
            (self.thinking, self.thinking_id, self.levels) = extract_acp_thinking(payload);
        }
        if let Some(models) = payload.get("models") {
            self.legacy_models = models.clone();
        }
        if let Some(modes) = payload.get("modes")
            && modes.is_object()
        {
            self.modes = modes.clone();
        }
        if payload.get("sessionUpdate").and_then(Value::as_str) == Some("current_mode_update")
            && let Some(mode_id) = payload.get("currentModeId").and_then(Value::as_str)
        {
            if !self.modes.is_object() {
                self.modes = json!({});
            }
            self.modes["currentModeId"] = json!(mode_id);
        }
        if self.mode_config_option().map(|(_, id, c)| (id, c)) != prev_mode_choices
            || self.modes.get("availableModes") != prev_session_modes.as_ref()
        {
            self.rejected_mapped_modes.clear();
        }
        let had_selector = self.model_id.is_some();
        (self.current_model, self.model_id, self.models) = extract_acp_models(
            &json!({"configOptions": self.options, "models": self.legacy_models}),
        );
        if had_selector || self.model_id.is_some() || payload.get("models").is_some() {
            self.confirmed_model = None;
        }
        if self.current_model.is_none() {
            self.current_model.clone_from(&self.confirmed_model);
        }
        changed || previous_model != self.current_model || previous_thinking != self.thinking
    }
    fn confirm_model(&mut self, model: &str) {
        self.confirmed_model = Some(model.into());
        if self.legacy_models.is_object() {
            self.legacy_models["currentModelId"] = json!(model);
        }
        self.current_model = Some(model.into());
    }
}

use loomd_core::driver::PromptDispatch;

pub struct AcpSession {
    pinned_model: Option<String>,
    weak: std::sync::Weak<Self>,
    provider_name: String,
    approval_mode: Arc<std::sync::RwLock<ApprovalMode>>,
    local_approval_revision: AtomicU64,
    config_gate: Arc<Mutex<()>>,
    // Serialize cancel with the final, non-awaiting enqueue to the child.
    prompt_epoch: tokio::sync::watch::Sender<u64>,
    session_id: RwLock<Option<String>>,
    catalog: Arc<std::sync::RwLock<Catalog>>,
    config_changes: tokio::sync::watch::Sender<u64>,
    pending_system_context: Mutex<Option<String>>,
    next_id: AtomicU64,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending_rpc: RpcPendingMap,
    pending_approvals: Arc<Mutex<HashMap<String, PendingApproval>>>,
    events_tx: mpsc::UnboundedSender<RuntimeEvent>,
    child: Arc<Mutex<Child>>,
}

impl AcpSession {
    // Caller owns config_gate. A preset (or policy reconciliation) can replace
    // the entire catalog; a successful RPC alone does not confirm the model.
    fn notify_config_change(&self) {
        self.config_changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    // A successful wrapped RPC has already applied its reply to the catalog.
    // If the postcondition fails, the caller gets an error rather than that catalog.
    async fn finish_wrapped_write(&self, expected_effort: Option<ThinkingLevel>) -> Result<()> {
        let result = self.reconcile_option_write().await.and_then(|()| {
            if let Some(level) = expected_effort
                && self.current_thinking_level() != Some(level)
            {
                return Err(CoreError::Protocol {
                    provider: self.provider_name.clone(),
                    message: format!(
                        "ACP did not confirm requested thinking level {}",
                        level.as_str()
                    ),
                });
            }
            Ok(())
        });
        if result.is_err() {
            self.notify_config_change();
        }
        result
    }
    async fn reconcile_option_write(&self) -> Result<()> {
        self.reconcile_approval().await?;
        self.restore_model_pin().await
    }
    async fn restore_model_pin(&self) -> Result<()> {
        if let Some(pin) = &self.pinned_model
            && self.current_model().as_ref() != Some(pin)
        {
            self.write_model(pin).await?;
            if self.current_model().as_ref() != Some(pin) {
                return Err(CoreError::Protocol {
                    provider: self.provider_name.clone(),
                    message: format!("wrapped provider did not confirm ranked model {pin}"),
                });
            }
        }
        Ok(())
    }
    async fn write_model(&self, model: &str) -> Result<()> {
        let sid = self
            .session_id
            .read()
            .await
            .clone()
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: "ACP session not initialized".to_owned(),
            })?;

        let cfg_id = self
            .catalog
            .read()
            .unwrap()
            .model_id
            .clone()
            .unwrap_or_else(|| "model".into());

        let res = self
            .rpc(
                "session/set_config_option",
                json!({
                    "sessionId": sid,
                    "configId": cfg_id,
                    "value": model
                }),
                Some(model),
                None,
                None,
            )
            .await;

        if res.is_err() {
            // Fallback to older ACP `session/set_model` if `set_config_option` is unsupported.
            self.rpc(
                "session/set_model",
                json!({
                    "sessionId": sid,
                    "modelId": model
                }),
                Some(model),
                None,
                None,
            )
            .await?;
        }
        // The model RPC succeeded even if restoring the owned approval policy
        // fails. In that case no setter result will carry the applied catalog.
        self.reconcile_approval()
            .await
            .inspect_err(|_| self.notify_config_change())
    }
    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        self.rpc(method, params, None, None, None).await
    }
    async fn rpc(
        &self,
        method: &str,
        params: Value,
        model: Option<&str>,
        approval: Option<ApprovalMode>,
        requested_mode: Option<(Option<String>, String)>,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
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
                PendingRpc {
                    reply: tx,
                    requested_model: model.map(str::to_owned),
                    requested_approval: approval,
                    requested_mode,
                },
            );

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.stdin_tx
            .send(payload.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })?;

        let response = rx.await.map_err(|_| CoreError::ProcessExited {
            provider: self.provider_name.clone(),
            detail: format!("process closed before responding to {method}"),
        })?;

        response.map_err(|message| CoreError::Protocol {
            provider: self.provider_name.clone(),
            message,
        })
    }

    async fn enforce_approval(&self, mode: ApprovalMode, force: bool) -> Result<()> {
        let (target, current, conflict) = {
            let c = self.catalog.read().unwrap();
            let target = c.native_approval_target(mode);
            let current = target
                .as_ref()
                .and_then(|t| c.current_target_value(t).map(str::to_owned));
            (target, current, c.approval_conflicts(mode))
        };
        let sid = self.session_id.read().await.clone();
        match target {
            Some(NativeApprovalTarget::ExactConfig { value }) => {
                if force || conflict {
                    self.rpc(
                        "session/set_config_option",
                        json!({"sessionId": sid, "configId": "approval", "value": value}),
                        None,
                        Some(mode),
                        None,
                    )
                    .await?;
                }
                if self.catalog.read().unwrap().approval_conflicts(mode) {
                    return Err(CoreError::Protocol {
                        provider: self.provider_name.clone(),
                        message: format!(
                            "wrapped agent did not confirm approval policy {}",
                            mode.as_str()
                        ),
                    });
                }
            }
            Some(NativeApprovalTarget::ModeConfig { config_id, value }) => {
                if current.as_deref() != Some(value.as_str()) {
                    let res = self
                        .rpc(
                            "session/set_config_option",
                            json!({"sessionId": sid, "configId": config_id, "value": value}),
                            None,
                            None,
                            Some((Some(config_id.clone()), value.clone())),
                        )
                        .await;
                    if let Err(CoreError::Protocol { message, .. }) = res {
                        tracing::warn!(
                            provider = %self.provider_name,
                            config_id = %config_id,
                            value = %value,
                            %message,
                            "wrapped ACP agent rejected mapped permission mode; falling back to client-boundary policy"
                        );
                        self.catalog
                            .write()
                            .unwrap()
                            .rejected_mapped_modes
                            .insert(format!("config:{config_id}:{value}"));
                    } else {
                        res?;
                    }
                }
            }
            Some(NativeApprovalTarget::SessionMode { mode_id }) => {
                if current.as_deref() != Some(mode_id.as_str()) {
                    let res = self
                        .rpc(
                            "session/set_mode",
                            json!({"sessionId": sid, "modeId": mode_id}),
                            None,
                            None,
                            Some((None, mode_id.clone())),
                        )
                        .await;
                    if let Err(CoreError::Protocol { message, .. }) = res {
                        tracing::warn!(
                            provider = %self.provider_name,
                            mode_id = %mode_id,
                            %message,
                            "wrapped ACP agent rejected mapped session mode; falling back to client-boundary policy"
                        );
                        self.catalog
                            .write()
                            .unwrap()
                            .rejected_mapped_modes
                            .insert(format!("mode:{mode_id}"));
                    } else {
                        res?;
                    }
                }
            }
            None => {
                if self.catalog.read().unwrap().approval_conflicts(mode) {
                    return Err(CoreError::Protocol {
                        provider: self.provider_name.clone(),
                        message: format!(
                            "wrapped agent did not confirm approval policy {}",
                            mode.as_str()
                        ),
                    });
                }
            }
        }
        Ok(())
    }
    async fn apply_approval_write(&self, mode: ApprovalMode, revision: u64) -> Result<()> {
        let _gate = self.config_gate.lock().await;
        let superseded = || CoreError::Protocol {
            provider: self.provider_name.clone(),
            message: "approval write superseded".into(),
        };
        if self.local_approval_revision.load(Ordering::Relaxed) != revision {
            return Err(superseded());
        }
        let result = self.enforce_approval(mode, true).await;
        {
            let mut policy = self.approval_mode.write().unwrap();
            if self.local_approval_revision.load(Ordering::Relaxed) == revision {
                result?;
                *policy = mode;
                return Ok(());
            }
        }
        // A late reply may also restore a native selector. Repair drift
        // against the current policy, never the obsolete requested one.
        let repair = self.reconcile_approval().await;
        // No setter result will carry the late reply's catalog. Publish the
        // final snapshot even if restoring the newer policy itself failed.
        self.notify_config_change();
        repair?;
        Err(superseded())
    }
    async fn reconcile_approval(&self) -> Result<()> {
        let mode = *self.approval_mode.read().unwrap();
        self.enforce_approval(mode, false).await
    }

    fn rpc_notify(&self, method: &str, params: &Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.stdin_tx
            .send(payload.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })
    }
}

#[async_trait]
impl ProviderDriver for AcpDriver {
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
            .ok_or_else(|| CoreError::Config("ACP provider command is empty".to_owned()))?;
        let args = &provider_cfg.command[1..];

        let spawned = spawn_line_process(
            &opts.provider_name,
            program,
            args,
            &opts.cwd,
            &provider_cfg.env,
        )?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let pending_rpc: RpcPendingMap = Arc::new(Mutex::new(Some(HashMap::new())));
        let pending_approvals: Arc<Mutex<HashMap<String, PendingApproval>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let catalog = Arc::new(std::sync::RwLock::new(Catalog::default()));
        let (config_changes, _) = tokio::sync::watch::channel(0u64);

        let reader_rpc = Arc::clone(&pending_rpc);
        let reader_approvals = Arc::clone(&pending_approvals);
        let reader_catalog = catalog.clone();
        let reader_config_changes = config_changes.clone();
        let reader_events = events_tx.clone();
        let reader_stdin = spawned.stdin_tx.clone();
        let reader_provider = opts.provider_name.clone();
        let approval_mode = Arc::new(std::sync::RwLock::new(opts.approval));
        let reader_approval = Arc::clone(&approval_mode);

        tokio::spawn(async move {
            let mut lines = spawned.stdout.lines();
            let mut tool_kinds: HashMap<String, String> = HashMap::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    tracing::debug!(provider = %reader_provider, line = %trimmed, "non-JSON ACP line");
                    continue;
                };

                let snapshot_changed = if let Some(snapshot) =
                    msg.get("result").or_else(|| msg.pointer("/params/update"))
                    && (snapshot["configOptions"].is_array()
                        || snapshot.get("models").is_some()
                        || snapshot.get("modes").is_some()
                        || snapshot.get("sessionUpdate").and_then(Value::as_str)
                            == Some("current_mode_update"))
                {
                    reader_catalog.write().unwrap().apply(snapshot)
                } else {
                    false
                };
                if snapshot_changed
                    && msg.get("method").and_then(Value::as_str) == Some("session/update")
                {
                    reader_config_changes
                        .send_modify(|generation| *generation = generation.wrapping_add(1));
                }

                let has_method = msg.get("method").and_then(Value::as_str).is_some();
                let has_id = msg.get("id").is_some_and(|v| !v.is_null());

                if has_id && !has_method {
                    // JSON-RPC response to one of our requests
                    if let Some(id) = msg.get("id").and_then(Value::as_u64)
                        && let Some(pending) = reader_rpc
                            .lock()
                            .await
                            .as_mut()
                            .and_then(|pending| pending.remove(&id))
                    {
                        if let Some(err) = msg.get("error") {
                            let err_msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("ACP error")
                                .to_owned();
                            let detail = err
                                .get("data")
                                .filter(|v| !v.is_null())
                                .map_or(err_msg.clone(), |d| format!("{err_msg}: {d}"));
                            let _ = pending.reply.send(Err(detail));
                        } else {
                            let result = msg.get("result").cloned().unwrap_or(Value::Null);
                            // Confirm on the single reader, before applying any later notification.
                            if let Some(model) = pending.requested_model
                                && extract_acp_models(&result).0.is_none()
                            {
                                reader_catalog.write().unwrap().confirm_model(&model);
                            }
                            // An empty success acknowledges the write. Never overwrite an explicit
                            // returned policy, or a notification later on the wire.
                            if let Some(mode) = pending.requested_approval {
                                let mut catalog = reader_catalog.write().unwrap();
                                catalog.controlled_approval = true;
                                if !result["configOptions"].is_array()
                                    && let Some(o) =
                                        catalog.options.iter_mut().find(|o| o["id"] == "approval")
                                {
                                    o["currentValue"] = json!(mode.as_str());
                                }
                                // A declined policy yields an outer error, not a catalog.
                                // Publish other changes in that reply, but never wake a
                                // live discovery read for an unchanged repair echo.
                                if snapshot_changed && catalog.approval_conflicts(mode) {
                                    reader_config_changes.send_modify(|n| *n = n.wrapping_add(1));
                                }
                            }
                            if let Some((cfg_id, val)) = pending.requested_mode {
                                let mut catalog = reader_catalog.write().unwrap();
                                if let Some(cfg_id) = cfg_id {
                                    if !result["configOptions"].is_array()
                                        && let Some(o) = catalog
                                            .options
                                            .iter_mut()
                                            .find(|o| o["id"].as_str() == Some(cfg_id.as_str()))
                                    {
                                        o["currentValue"] = json!(val);
                                    }
                                } else {
                                    if !catalog.modes.is_object() {
                                        catalog.modes = json!({});
                                    }
                                    catalog.modes["currentModeId"] = json!(val);
                                }
                            }
                            let _ = pending.reply.send(Ok(result));
                        }
                    }
                    continue;
                }

                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    if has_id {
                        let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);
                        let mode = *reader_approval.read().unwrap();
                        handle_acp_server_request(
                            &reader_provider,
                            mode,
                            rpc_id,
                            method,
                            &params,
                            &tool_kinds,
                            &reader_stdin,
                            &reader_approvals,
                            &reader_events,
                        )
                        .await;
                    } else {
                        handle_acp_notification(
                            &reader_provider,
                            method,
                            &params,
                            &mut tool_kinds,
                            &reader_events,
                        )
                        .await;
                    }
                }
            }

            // AcpSession keeps an events sender, so EOF alone cannot close the event receiver.
            let _ = reader_events.send(RuntimeEvent::Error {
                message: "ACP process closed stdout".into(),
                fatal: true,
            });
            // Fail any remaining in-flight RPCs on EOF.
            // Atomically close the table: fail pending requests and reject new ones after EOF.
            reader_rpc.lock().await.take();
        });

        let session = Arc::new_cyclic(|weak| AcpSession {
            weak: weak.clone(),
            pinned_model: opts.model.clone().filter(|_| opts.pin_model),
            provider_name: opts.provider_name.clone(),
            approval_mode,
            local_approval_revision: AtomicU64::new(0),
            config_gate: Default::default(),
            prompt_epoch: tokio::sync::watch::channel(0).0,
            session_id: RwLock::new(None),
            catalog,
            config_changes,
            pending_system_context: Mutex::new(opts.system_context.clone()),
            next_id: AtomicU64::new(1),
            stdin_tx: spawned.stdin_tx,
            pending_rpc,
            pending_approvals,
            events_tx: events_tx.clone(),
            child: spawned.child,
        });

        // 1. ACP `initialize` handshake
        let init_result = session
            .rpc_call(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "loomd",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
            .await?;

        let supports_load = init_result
            .pointer("/agentCapabilities/loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let cwd_str = opts.cwd.to_string_lossy().into_owned();
        let mcp_servers_json = format_acp_mcp_servers(&opts.mcp_servers);

        // 2. Resume via `session/load` if requested & supported, else `session/new`
        let session_result = if let Some(ref resume_id) = opts.resume_native_id
            && supports_load
        {
            match session
                .rpc_call(
                    "session/load",
                    json!({
                        "sessionId": resume_id,
                        "cwd": cwd_str,
                        "mcpServers": mcp_servers_json
                    }),
                )
                .await
            {
                Ok(mut val) => {
                    if val.get("sessionId").is_none()
                        && let Some(obj) = val.as_object_mut()
                    {
                        obj.insert("sessionId".to_owned(), Value::String(resume_id.clone()));
                    }
                    val
                }
                Err(_) => {
                    session
                        .rpc_call(
                            "session/new",
                            json!({
                                "cwd": cwd_str,
                                "mcpServers": mcp_servers_json
                            }),
                        )
                        .await?
                }
            }
        } else {
            session
                .rpc_call(
                    "session/new",
                    json!({
                        "cwd": cwd_str,
                        "mcpServers": mcp_servers_json
                    }),
                )
                .await?
        };

        let sid = session_result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| CoreError::Protocol {
                provider: opts.provider_name.clone(),
                message: format!("ACP session/new response missing sessionId: {session_result}"),
            })?
            .to_owned();
        *session.session_id.write().await = Some(sid.clone());

        session.set_approval_mode(opts.approval).await?;

        if opts.effort.is_none()
            && let Some(level) = opts.thinking_level
        {
            let _ = session.set_thinking_level(level).await;
        }
        if let Some(model) = opts.model.as_deref()
            && session.current_model().as_deref() != Some(model)
            && let Err(err) = session.set_model(model).await
        {
            if opts.require_model {
                return Err(err);
            }
            tracing::debug!(provider = %opts.provider_name, %err, "ACP initial model switch skipped");
        }

        if let Some(level) = opts.effort.as_deref() {
            let updated = session
                .rpc_call(
                    "session/set_config_option",
                    json!({"sessionId":sid,"configId":"thought_level","value":level}),
                )
                .await?;
            if !updated
                .get("configOptions")
                .and_then(Value::as_array)
                .is_some_and(|options| {
                    options
                        .iter()
                        .any(|o| o["id"] == "thought_level" && o["currentValue"] == level)
                })
            {
                return Err(CoreError::Protocol {
                    provider: opts.provider_name,
                    message: format!("ACP did not confirm requested thought_level {level}"),
                });
            }
        }

        session.reconcile_option_write().await?;
        if let Some(level) = opts.effort.as_deref() {
            let catalog = session.catalog.read().unwrap();
            if !catalog
                .options
                .iter()
                .any(|o| o["id"] == "thought_level" && o["currentValue"] == level)
                || session
                    .pinned_model
                    .as_ref()
                    .is_some_and(|pin| catalog.current_model.as_ref() != Some(pin))
            {
                return Err(CoreError::Protocol {
                    provider: opts.provider_name,
                    message: format!(
                        "ACP final model/effort snapshot does not confirm requested thought_level {level}"
                    ),
                });
            }
        }
        let _ = events_tx.send(RuntimeEvent::SessionStarted {
            provider: opts.provider_name,
            native_session_id: Some(sid),
            model: session.current_model(),
        });

        Ok((session, events_rx))
    }
}

#[async_trait]
impl DriverSession for AcpSession {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn native_session_id(&self) -> Option<String> {
        self.session_id.try_read().ok().and_then(|g| g.clone())
    }

    fn current_model(&self) -> Option<String> {
        self.catalog.read().unwrap().current_model.clone()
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
        if self.dispatch_prompt(prompt).await? == PromptDispatch::CancelledBeforeSend {
            let _ = self.events_tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                usage: None,
            });
        }
        Ok(())
    }
    async fn dispatch_prompt(&self, prompt: &str) -> Result<PromptDispatch> {
        self.dispatch_registered(prompt, self.prompt_epoch()).await
    }
    fn prompt_epoch(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.prompt_epoch.subscribe())
    }
    fn cancel_pending_prompt(&self) {
        self.prompt_epoch
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
    async fn dispatch_registered(
        &self,
        prompt: &str,
        registration: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> Result<PromptDispatch> {
        let mut cancelled = registration.unwrap_or_else(|| self.prompt_epoch.subscribe());
        if cancelled.has_changed().unwrap_or(true) {
            return Ok(PromptDispatch::CancelledBeforeSend);
        }
        let epoch = *cancelled.borrow();
        let gate = tokio::select! {biased; _=cancelled.changed()=>return Ok(PromptDispatch::CancelledBeforeSend),g=self.config_gate.clone().lock_owned()=>g};
        // Native approval writes and unsolicited catalog updates can also move
        // the model. Repair against the committed policy before final enqueue.
        let conflict = {
            let catalog = self.catalog.read().unwrap();
            catalog.approval_conflicts(*self.approval_mode.read().unwrap())
                || self
                    .pinned_model
                    .as_ref()
                    .is_some_and(|pin| catalog.current_model.as_ref() != Some(pin))
        };
        let _gate = if conflict {
            // Once a restoration RPC is on the wire it must keep the config gate
            // until its reply, even if the waiting turn has already been stopped.
            let session = self.weak.upgrade().expect("live ACP session");
            let restore = tokio::spawn(async move {
                let result = session.reconcile_option_write().await;
                // This internal write has no outer setter response. Publish even
                // on partial failure or Stop: the child may already have changed.
                session.notify_config_change();
                result.map(|()| gate)
            });
            tokio::select! {biased;_=cancelled.changed()=>return Ok(PromptDispatch::CancelledBeforeSend),res=restore=>res.map_err(|e|CoreError::Config(e.to_string()))??}
        } else {
            gate
        };
        let sid = self
            .session_id
            .read()
            .await
            .clone()
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: "ACP session not initialized".into(),
            })?;
        let mut context = self.pending_system_context.lock().await;
        let mut table = self.pending_rpc.lock().await;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            // If cancel wins, leave both context and RPC table untouched. Otherwise
            // interrupt must enqueue its notification after this prompt.
            let generation = self.prompt_epoch.borrow();
            if *generation != epoch {
                return Ok(PromptDispatch::CancelledBeforeSend);
            }
            let catalog = self.catalog.read().unwrap();
            if self
                .pinned_model
                .as_ref()
                .is_some_and(|pin| catalog.current_model.as_ref() != Some(pin))
            {
                return Err(CoreError::Protocol {
                    provider: self.provider_name.clone(),
                    message: "wrapped provider changed its ranked model before dispatch".into(),
                });
            }
            if catalog.approval_conflicts(*self.approval_mode.read().unwrap()) {
                return Err(CoreError::Protocol {
                    provider: self.provider_name.clone(),
                    message: "wrapped approval changed while submitting prompt".into(),
                });
            }
            let pending = table.as_mut().ok_or_else(|| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdout closed".into(),
            })?;
            let body = match context.as_ref() {
                Some(ctx) if !ctx.trim().is_empty() => {
                    format!("<loomd_context>\n{ctx}\n</loomd_context>\n\n{prompt}")
                }
                _ => prompt.to_owned(),
            };
            let payload = json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":body}]}});
            self.stdin_tx
                .send(payload.to_string())
                .map_err(|_| CoreError::ProcessExited {
                    provider: self.provider_name.clone(),
                    detail: "stdin channel closed".into(),
                })?;
            pending.insert(
                id,
                PendingRpc {
                    reply: tx,
                    requested_model: None,
                    requested_approval: None,
                    requested_mode: None,
                },
            );
            context.take();
        }

        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            match rx.await {
                Ok(Ok(result)) => {
                    let stop = match result.get("stopReason").and_then(Value::as_str) {
                        Some("cancelled") => StopReason::Cancelled,
                        Some("max_tokens") => StopReason::MaxTokens,
                        Some("refusal") => StopReason::Refusal,
                        Some("error") => StopReason::Error,
                        Some("end_turn") | None => StopReason::EndTurn,
                        Some(other) => StopReason::Other(other.to_owned()),
                    };
                    let _ = events_tx.send(RuntimeEvent::TurnCompleted {
                        stop_reason: stop,
                        usage: None,
                    });
                }
                Ok(Err(message)) => {
                    let _ = events_tx.send(RuntimeEvent::Error {
                        message,
                        fatal: false,
                    });
                    let _ = events_tx.send(RuntimeEvent::TurnCompleted {
                        stop_reason: StopReason::Error,
                        usage: None,
                    });
                }
                Err(_) => {
                    let _ = events_tx.send(RuntimeEvent::Error {
                        message: "ACP process exited during turn".to_owned(),
                        fatal: true,
                    });
                    let _ = events_tx.send(RuntimeEvent::TurnCompleted {
                        stop_reason: StopReason::TransportLost,
                        usage: None,
                    });
                }
            }
        });

        Ok(PromptDispatch::Sent)
    }

    async fn interrupt(&self) -> Result<()> {
        let sid = self.session_id.read().await.clone();
        let mut result = Ok(());
        self.prompt_epoch.send_modify(|epoch| {
            *epoch = epoch.wrapping_add(1);
            if let Some(sid) = sid {
                result = self.rpc_notify("session/cancel", &json!({"sessionId":sid}));
            }
        });
        result
    }

    async fn respond_approval(&self, request_id: &str, decision: ApprovalDecision) -> Result<()> {
        let pending = self
            .pending_approvals
            .lock()
            .await
            .remove(request_id)
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: format!("unknown ACP approval request '{request_id}'"),
            })?;

        let outcome = decision_to_acp_outcome(&pending.options, &decision);
        let resp = json!({
            "jsonrpc": "2.0",
            "id": pending.rpc_id,
            "result": { "outcome": outcome }
        });
        self.stdin_tx
            .send(resp.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })
    }

    fn set_local_approval(&self, mode: ApprovalMode) -> bool {
        let catalog = self.catalog.read().unwrap();
        if !catalog.approval_is_local_for(mode) {
            return false;
        }
        let mut policy = self.approval_mode.write().unwrap();
        self.local_approval_revision.fetch_add(1, Ordering::Relaxed);
        *policy = mode;
        true
    }
    fn prepare_approval_write(
        self: Arc<Self>,
        mode: ApprovalMode,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>> {
        let revision = self.local_approval_revision.load(Ordering::Relaxed);
        Box::pin(async move { self.apply_approval_write(mode, revision).await })
    }
    async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
        self.apply_approval_write(mode, self.local_approval_revision.load(Ordering::Relaxed))
            .await
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        let _gate = self.config_gate.lock().await;
        self.write_model(model).await
    }

    fn config_option_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.config_changes.subscribe())
    }

    async fn live_config_options(&self) -> Result<Vec<Value>> {
        match self.config_options().await {
            Err(err @ CoreError::Protocol { .. }) => {
                // The child may advertise its only recovery control in the same
                // snapshot that refuses native approval. The server owns the
                // displayed approval selector; dispatch still checks native policy.
                tracing::warn!(%err,"publishing advertised controls despite native policy refusal");
                self.config_options_for_write().await
            }
            result => result,
        }
    }

    async fn config_options_for_write(&self) -> Result<Vec<Value>> {
        Ok(self.catalog.read().unwrap().exposed_options())
    }

    async fn config_options(&self) -> Result<Vec<Value>> {
        // With no native permission policy to reconcile, this is a snapshot
        // read. A permission response need not wait for unrelated child I/O.
        {
            let catalog = self.catalog.read().unwrap();
            if catalog.approval_is_local() {
                return Ok(catalog.exposed_options());
            }
        }
        let _gate = self.config_gate.lock().await;
        self.reconcile_approval().await?;
        Ok(self.catalog.read().unwrap().exposed_options())
    }

    async fn set_config_option(&self, id: &str, value: &Value) -> Result<()> {
        let _gate = self.config_gate.lock().await;
        let sid = self
            .session_id
            .read()
            .await
            .clone()
            .ok_or_else(|| CoreError::Protocol {
                provider: self.provider_name.clone(),
                message: "ACP session not initialized".into(),
            })?;
        self.rpc_call(
            "session/set_config_option",
            json!({
                "sessionId": sid, "configId": id, "value": value
            }),
        )
        .await?;
        self.finish_wrapped_write(None).await
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(self.catalog.read().unwrap().models.clone())
    }

    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        self.catalog.read().unwrap().thinking
    }

    async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
        let _gate = self.config_gate.lock().await;
        let cfg_id = self
            .catalog
            .read()
            .unwrap()
            .thinking_id
            .clone()
            .ok_or_else(|| CoreError::Config("agent does not advertise effort".into()))?;
        let sid = self.session_id.read().await.clone();
        let result = self
            .rpc_call(
                "session/set_config_option",
                json!({"sessionId":sid,"configId":cfg_id,"value":level.as_str()}),
            )
            .await?;
        if result.get("configOptions").is_none() {
            self.catalog.write().unwrap().thinking = Some(level);
        }
        self.finish_wrapped_write(Some(level)).await
    }

    async fn available_thinking_levels(&self) -> Result<Vec<ThinkingLevel>> {
        Ok(self.catalog.read().unwrap().levels.clone())
    }

    async fn close(&self) -> Result<()> {
        shutdown_child(&self.child).await?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_acp_server_request(
    provider: &str,
    approval_mode: ApprovalMode,
    rpc_id: Value,
    method: &str,
    params: &Value,
    tool_kinds: &HashMap<String, String>,
    stdin_tx: &mpsc::UnboundedSender<String>,
    pending_approvals: &Arc<Mutex<HashMap<String, PendingApproval>>>,
    events_tx: &mpsc::UnboundedSender<RuntimeEvent>,
) {
    if method == "session/request_permission" {
        let tool_call_id = params.pointer("/toolCall/toolCallId").and_then(Value::as_str);
        let tool_kind = params
            .pointer("/toolCall/kind")
            .and_then(Value::as_str)
            .filter(|k| !k.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| tool_call_id.and_then(|id| tool_kinds.get(id).cloned()));
        let title = params
            .pointer("/toolCall/title")
            .and_then(Value::as_str)
            .or(tool_kind.as_deref())
            .unwrap_or("Tool permission")
            .to_owned();
        let raw_input = params.pointer("/toolCall/rawInput").cloned();

        let options = parse_acp_options(params.get("options"));

        // Auto-resolve when approval policy dictates (matching T3 Code's client-boundary rules:
        // read-only tools auto-allow across all modes; edits auto-allow in auto-edit; all auto-allow in yolo).
        let auto_decision = match approval_mode {
            ApprovalMode::Yolo => Some(ApprovalDecision::AllowOnce { option_id: None }),
            ApprovalMode::Plan => {
                if is_read_only_kind(tool_kind.as_deref()) {
                    Some(ApprovalDecision::AllowOnce { option_id: None })
                } else {
                    Some(ApprovalDecision::Deny {
                        option_id: None,
                        reason: Some("denied by plan mode".to_owned()),
                    })
                }
            }
            ApprovalMode::AutoEdit if is_edit_or_read_kind(tool_kind.as_deref()) => {
                Some(ApprovalDecision::AllowOnce { option_id: None })
            }
            ApprovalMode::Ask if is_read_only_kind(tool_kind.as_deref()) => {
                Some(ApprovalDecision::AllowOnce { option_id: None })
            }
            ApprovalMode::Ask | ApprovalMode::AutoEdit => None,
        };

        if let Some(decision) = auto_decision {
            let outcome = decision_to_acp_outcome(&options, &decision);
            let resp = json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": { "outcome": outcome }
            });
            let _ = stdin_tx.send(resp.to_string());
            return;
        }

        let request_id = format!("acp-req-{}", uuid::Uuid::new_v4());
        pending_approvals.lock().await.insert(
            request_id.clone(),
            PendingApproval {
                rpc_id,
                options: options.clone(),
            },
        );
        let _ = events_tx.send(RuntimeEvent::ApprovalRequested(ApprovalRequest {
            request_id,
            title,
            tool_name: tool_kind,
            detail: raw_input.as_ref().map(Value::to_string),
            raw_input,
            options,
        }));
    } else {
        // Unsupported client capability RPC (e.g. fs/read_text_file when clientCapabilities={}):
        let resp = json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "error": {
                "code": -32601,
                "message": format!("loomd client does not implement '{method}'")
            }
        });
        let _ = stdin_tx.send(resp.to_string());
        tracing::debug!(provider = %provider, %method, "replied -32601 to unsupported ACP server request");
    }
}

async fn handle_acp_notification(
    provider: &str,
    method: &str,
    params: &Value,
    tool_kinds: &mut HashMap<String, String>,
    events_tx: &mpsc::UnboundedSender<RuntimeEvent>,
) {
    if method != "session/update" {
        return;
    }
    let Some(update) = params.get("update") else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match kind {
        // Already applied to the latest snapshot and delivered via the watch channel.
        "config_option_update" | "current_mode_update" => {}
        "agent_message_chunk" => {
            if let Some(text) = update.pointer("/content/text").and_then(Value::as_str)
                && !text.is_empty()
            {
                let _ = events_tx.send(RuntimeEvent::TextDelta {
                    text: text.to_owned(),
                });
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = update.pointer("/content/text").and_then(Value::as_str)
                && !text.is_empty()
            {
                let _ = events_tx.send(RuntimeEvent::ThinkingDelta {
                    text: text.to_owned(),
                });
            }
        }
        "tool_call" | "tool_call_update" => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| update.get("kind").and_then(Value::as_str))
                .unwrap_or("tool_call")
                .to_owned();
            let tool_kind = update
                .get("kind")
                .and_then(Value::as_str)
                .filter(|k| !k.trim().is_empty())
                .map(str::to_owned);
            if let Some(ref tk) = tool_kind {
                if tool_kinds.len() >= 1024 {
                    tool_kinds.clear();
                }
                tool_kinds.insert(id.clone(), tk.clone());
            }
            let status = match update.get("status").and_then(Value::as_str) {
                Some("in_progress") => ToolCallStatus::InProgress,
                Some("completed") => ToolCallStatus::Completed,
                Some("failed") => ToolCallStatus::Failed,
                _ => ToolCallStatus::Pending,
            };
            let input = update.get("rawInput").cloned();
            let output = update
                .get("rawOutput")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .or_else(|| extract_tool_content_text(update.get("content")));
            let _ = events_tx.send(RuntimeEvent::ToolCall {
                id,
                title,
                kind: tool_kind,
                status,
                input,
                output,
            });
        }
        other => {
            let _ = events_tx.send(RuntimeEvent::ProviderExtension {
                provider: provider.to_owned(),
                event_type: other.to_owned(),
                payload: update.clone(),
            });
        }
    }
}

fn extract_tool_content_text(content: Option<&Value>) -> Option<String> {
    let arr = content?.as_array()?;
    let mut parts = Vec::new();
    for item in arr {
        if let Some(text) = item.pointer("/content/text").and_then(Value::as_str) {
            parts.push(text.to_owned());
        } else if let Some(text) = item.get("text").and_then(Value::as_str) {
            parts.push(text.to_owned());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn parse_acp_options(val: Option<&Value>) -> Vec<ApprovalOption> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return vec![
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
        ];
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("optionId").and_then(Value::as_str)?.to_owned();
            let label = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            let kind = match item.get("kind").and_then(Value::as_str) {
                Some("allow_always") => ApprovalOptionKind::AllowAlways,
                Some("reject_once") => ApprovalOptionKind::RejectOnce,
                Some("reject_always") => ApprovalOptionKind::RejectAlways,
                _ => ApprovalOptionKind::AllowOnce,
            };
            Some(ApprovalOption { id, label, kind })
        })
        .collect()
}

fn decision_to_acp_outcome(options: &[ApprovalOption], decision: &ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::Cancel => json!({ "outcome": "cancelled" }),
        ApprovalDecision::AllowOnce { option_id } => {
            let id = option_id.clone().or_else(|| {
                options
                    .iter()
                    .find(|o| o.kind == ApprovalOptionKind::AllowOnce)
                    .or_else(|| {
                        options
                            .iter()
                            .find(|o| o.kind == ApprovalOptionKind::AllowAlways)
                    })
                    .map(|o| o.id.clone())
            });
            match id {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => json!({ "outcome": "cancelled" }),
            }
        }
        ApprovalDecision::AllowSession { option_id } => {
            let id = option_id.clone().or_else(|| {
                options
                    .iter()
                    .find(|o| o.kind == ApprovalOptionKind::AllowAlways)
                    .or_else(|| {
                        options
                            .iter()
                            .find(|o| o.kind == ApprovalOptionKind::AllowOnce)
                    })
                    .map(|o| o.id.clone())
            });
            match id {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => json!({ "outcome": "cancelled" }),
            }
        }
        ApprovalDecision::Deny { option_id, .. } => {
            let id = option_id.clone().or_else(|| {
                options
                    .iter()
                    .find(|o| o.kind == ApprovalOptionKind::RejectOnce)
                    .or_else(|| {
                        options
                            .iter()
                            .find(|o| o.kind == ApprovalOptionKind::RejectAlways)
                    })
                    .map(|o| o.id.clone())
            });
            match id {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => json!({ "outcome": "cancelled" }),
            }
        }
    }
}

fn collect_acp_option_values(entries: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries {
        if let Some(group) = entry["options"].as_array() {
            out.extend(collect_acp_option_values(group));
        } else if let Some(val) = entry["value"].as_str() {
            out.push(val.to_owned());
        }
    }
    out
}

fn normalize_mode_token(raw: &str) -> String {
    let tail = raw.rsplit('#').next().unwrap_or(raw).trim();
    let mut out = String::with_capacity(tail.len());
    for ch in tail.chars() {
        if ch == '_' || ch == ' ' {
            out.push('-');
        } else {
            out.extend(ch.to_lowercase());
        }
    }
    out
}

fn is_permission_mode_token(norm: &str) -> bool {
    matches!(
        norm,
        "plan"
            | "architect"
            | "read-only"
            | "readonly"
            | "yolo"
            | "bypass"
            | "bypass-permissions"
            | "bypasspermissions"
            | "full-access"
            | "fullaccess"
            | "dont-ask"
            | "dontask"
            | "auto"
            | "auto-edit"
            | "autoedit"
            | "accept-edits"
            | "acceptedits"
            | "ask"
    )
}

fn has_permission_mode_choices(choices: &[String]) -> bool {
    choices
        .iter()
        .any(|c| is_permission_mode_token(&normalize_mode_token(c)))
}

fn select_permission_mode_value(choices: &[String], mode: ApprovalMode) -> Option<String> {
    if !has_permission_mode_choices(choices) {
        return None;
    }
    let tiers: &[&[&str]] = match mode {
        ApprovalMode::Yolo => &[
            &[
                "yolo",
                "bypass-permissions",
                "bypasspermissions",
                "bypass",
                "full-access",
                "fullaccess",
                "dont-ask",
                "dontask",
            ],
            &["auto"],
            // Restore out of plan mode when the agent only exposes build/default vs plan (e.g. OpenCode).
            &["build", "agent", "code", "default", "ask"],
        ],
        ApprovalMode::AutoEdit => &[
            &["auto-edit", "autoedit", "accept-edits", "acceptedits"],
            // Restore out of plan mode without escalating to yolo/auto.
            &["build", "agent", "code", "default", "ask"],
        ],
        ApprovalMode::Ask => &[&["ask", "default"], &["build", "agent", "code"]],
        ApprovalMode::Plan => &[&["plan", "architect", "read-only", "readonly"]],
    };
    for tier in tiers {
        if let Some(found) = choices
            .iter()
            .find(|c| tier.contains(&normalize_mode_token(c).as_str()))
        {
            return Some(found.clone());
        }
    }
    None
}

fn is_read_only_kind(kind: Option<&str>) -> bool {
    matches!(
        kind.map(str::to_ascii_lowercase).as_deref(),
        Some("read" | "search" | "think")
    )
}

fn is_edit_or_read_kind(kind: Option<&str>) -> bool {
    is_read_only_kind(kind)
        || matches!(
            kind.map(str::to_ascii_lowercase).as_deref(),
            Some("edit" | "write" | "delete" | "move" | "fetch")
        )
}

fn format_acp_mcp_servers(servers: &[McpServerSpec]) -> Vec<Value> {
    servers
        .iter()
        .map(|srv| {
            let env_arr: Vec<Value> = srv
                .env
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": v }))
                .collect();
            json!({
                "name": srv.name,
                "command": srv.command,
                "args": srv.args,
                "env": env_arr
            })
        })
        .collect()
}

fn extract_acp_models(session_result: &Value) -> (Option<String>, Option<String>, Vec<ModelInfo>) {
    let mut current = None;
    let mut config_id = None;
    let mut models = Vec::new();
    let mut seen_ids = HashSet::new();

    if let Some(opts) = session_result
        .get("configOptions")
        .and_then(Value::as_array)
    {
        for opt in opts {
            let is_model = opt.get("category").and_then(Value::as_str) == Some("model")
                || opt.get("id").and_then(Value::as_str) == Some("model");
            if is_model {
                config_id = opt.get("id").and_then(Value::as_str).map(str::to_owned);
                current = opt
                    .get("currentValue")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(entries) = opt.get("options").and_then(Value::as_array) {
                    collect_acp_select_options(entries, None, &mut seen_ids, &mut models);
                }
            }
        }
    }

    if current.is_none() {
        current = session_result
            .pointer("/models/currentModelId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    if models.is_empty()
        && let Some(arr) = session_result
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
    {
        for entry in arr {
            if let Some(id) = entry
                .get("modelId")
                .or_else(|| entry.get("value"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_owned();
                if seen_ids.insert(id.to_owned()) {
                    models.push(ModelInfo {
                        id: id.to_owned(),
                        name,
                        provider: None,
                        context_window: None,
                        supports_reasoning: None,
                    });
                }
            }
        }
    }

    (current, config_id, models)
}

fn extract_acp_thinking(
    session_result: &Value,
) -> (Option<ThinkingLevel>, Option<String>, Vec<ThinkingLevel>) {
    let mut current = None;
    let mut config_id = None;
    let mut levels = Vec::new();

    if let Some(opts) = session_result
        .get("configOptions")
        .and_then(Value::as_array)
    {
        for opt in opts {
            let id = opt.get("id").and_then(Value::as_str).unwrap_or_default();
            let category = opt
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let is_thinking = matches!(
                category,
                "thought_level" | "thinking" | "reasoning_effort" | "effort"
            ) || matches!(
                id,
                "thought_level" | "thinking" | "thinking_level" | "reasoning_effort" | "effort"
            );
            if is_thinking {
                config_id = Some(id.to_owned());
                current = opt
                    .get("currentValue")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<ThinkingLevel>().ok());
                if let Some(entries) = opt.get("options").and_then(Value::as_array) {
                    for entry in entries {
                        if let Some(val) = entry.get("value").and_then(Value::as_str)
                            && let Ok(lvl) = val.parse::<ThinkingLevel>()
                            && !levels.contains(&lvl)
                        {
                            levels.push(lvl);
                        }
                    }
                }
                break;
            }
        }
    }

    (current, config_id, levels)
}

fn collect_acp_select_options(
    entries: &[Value],
    group_provider: Option<&str>,
    seen_ids: &mut HashSet<String>,
    models: &mut Vec<ModelInfo>,
) {
    for entry in entries {
        if let Some(nested) = entry.get("options").and_then(Value::as_array) {
            let group = entry
                .get("group")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            collect_acp_select_options(nested, group.or(group_provider), seen_ids, models);
            continue;
        }

        let Some(val) = entry
            .get("value")
            .or_else(|| entry.get("modelId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(val)
            .to_owned();
        if seen_ids.insert(val.to_owned()) {
            models.push(ModelInfo {
                id: val.to_owned(),
                name,
                provider: group_provider.map(str::to_owned),
                context_window: None,
                supports_reasoning: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use loomd_core::DriverKind;

    use super::*;

    #[test]
    fn extract_acp_models_supports_grouped_config_options() {
        let session_result = json!({
            "sessionId": "s-1",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "anthropic/claude-opus-5-5",
                    "options": [
                        {
                            "group": "anthropic",
                            "name": "Anthropic",
                            "options": [
                                { "value": "anthropic/claude-opus-5-5", "name": "Claude Opus 5.5" },
                                { "value": "anthropic/claude-sonnet-5-5", "name": "Claude Sonnet 5.5" }
                            ]
                        },
                        {
                            "group": "openai",
                            "name": "OpenAI",
                            "options": [
                                { "value": "openai/gpt-6.2-sol", "name": "GPT-6.2-Sol" }
                            ]
                        }
                    ]
                }
            ]
        });

        let (current, cfg_id, models) = extract_acp_models(&session_result);
        assert_eq!(current.as_deref(), Some("anthropic/claude-opus-5-5"));
        assert_eq!(cfg_id.as_deref(), Some("model"));
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(models[2].id, "openai/gpt-6.2-sol");
        assert_eq!(models[2].provider.as_deref(), Some("openai"));
    }

    #[test]
    fn legacy_models_survive_option_replacement_and_effort_uses_latest_selector() {
        let effort = |id: &str, v: &str| json!({"id":id,"category":"thought_level","currentValue":v,"options":[{"value":"low"},{"value":"high"}]});
        let mut c = Catalog::default();
        c.apply(&json!({"models":{"currentModelId":"legacy","availableModels":[{"modelId":"legacy"}]}, "configOptions":[effort("effort","low")]}));
        c.apply(&json!({"configOptions":[effort("depth","high")]}));
        assert_eq!(c.current_model.as_deref(), Some("legacy"));
        assert_eq!(c.models[0].id, "legacy");
        assert_eq!(c.thinking, Some(ThinkingLevel::High));
        assert_eq!(c.thinking_id.as_deref(), Some("depth"));
        assert_eq!(c.levels, vec![ThinkingLevel::Low, ThinkingLevel::High]);
        let mut config_only = Catalog::default();
        config_only.apply(&json!({"configOptions":[{"id":"engine","category":"model","currentValue":"old","options":[{"value":"old"}]},effort("depth","low")]}));
        assert_eq!(config_only.current_model.as_deref(), Some("old"));
        config_only.apply(&json!({"configOptions":[]}));
        assert!(config_only.current_model.is_none() && config_only.models.is_empty());
        assert!(
            config_only.thinking.is_none()
                && config_only.thinking_id.is_none()
                && config_only.levels.is_empty()
        );
    }

    #[tokio::test]
    async fn acp_driver_applies_config_option_updates_and_set_model() {
        let script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {}}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "acp-1"}}), flush=True)
        for n in range(3):
            print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-1","update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"effort","currentValue":str(n)}]}}}),flush=True)
        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "acp-1",
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": [{
                        "id": "model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "model-a",
                        "options": [
                            {"value": "model-a", "name": "Model A"},
                            {"value": "model-b", "name": "Model B"}
                        ]
                    }]
                }
            }
        }), flush=True)
    elif method == "session/set_model":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{}}),flush=True)
    elif method == "session/set_config_option":
        val = params.get("value")
        if val in ("clear-catalog", "effort-only"):
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":[{"id":"effort","currentValue":"low"}]}}),flush=True)
            continue
        if val == "unlisted":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"use legacy set_model"}}),flush=True)
            continue
        if val == "legacy":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"models":{"currentModelId":"a","availableModels":[{"modelId":"a"},{"modelId":"b"}]},"configOptions":[]}}),flush=True)
            continue
        if val == "b":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":[{"id":"effort","currentValue":"high"}]}}),flush=True)
            continue
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "configOptions": [{
                    "id": "model",
                    "category": "model",
                    "type": "select",
                    "currentValue": val,
                    "options": [
                        {"value": "model-a", "name": "Model A"},
                        {"value": "model-b", "name": "Model B"}
                    ]
                }]
            }
        }), flush=True)
"#;
        let cfg = ProviderConfig {
            driver: DriverKind::Acp,
            command: vec![
                "python3".to_owned(),
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
            ],
            env: BTreeMap::new(),
            model: None,
            description: None,
            enabled: Some(true),
        };
        let opts = SessionStartOptions::new(
            "fake-acp".to_owned(),
            std::env::temp_dir(),
            ApprovalMode::Ask,
            None,
            None,
        );
        let (session, mut events) = AcpDriver.start_session(&cfg, opts).await.unwrap();

        // Wait briefly for the async config_option_update notification to be processed.
        let mut models = Vec::new();
        for _ in 0..20 {
            models = session.list_models().await.unwrap();
            if !models.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(models.len(), 2);
        assert_eq!(session.current_model().as_deref(), Some("model-a"));

        // The model RPC reply is a barrier: all preceding idle notifications
        // have finished dispatch, not just their snapshot writes.
        assert_eq!(session.config_options().await.unwrap()[0]["id"], "model");
        session.set_model("model-b").await.unwrap();
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, RuntimeEvent::ProviderExtension { .. }));
        }
        assert_eq!(session.current_model().as_deref(), Some("model-b"));
        session
            .set_config_option("preset", &json!("model-a"))
            .await
            .unwrap();
        assert_eq!(session.current_model().as_deref(), Some("model-a"));
        assert_eq!(
            session.config_options().await.unwrap()[0]["currentValue"],
            "model-a"
        );
        session
            .set_config_option("preset", &json!("clear-catalog"))
            .await
            .unwrap();
        assert_eq!(session.current_model(), None);
        session.set_model("unlisted").await.unwrap();
        session
            .set_config_option("effort", &json!("effort-only"))
            .await
            .unwrap();
        assert_eq!(session.current_model().as_deref(), Some("unlisted"));
        assert!(session.list_models().await.unwrap().is_empty());
        session
            .set_config_option("preset", &json!("legacy"))
            .await
            .unwrap();
        assert_eq!(session.current_model().as_deref(), Some("a"));
        session.set_model("b").await.unwrap();
        assert_eq!(session.current_model().as_deref(), Some("b"));
        assert_eq!(session.list_models().await.unwrap().len(), 2);
        let _ = session.close().await;
    }
}
