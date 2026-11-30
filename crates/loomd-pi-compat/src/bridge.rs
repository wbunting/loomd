use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use loomd_core::{
    CoreError, McpServerSpec, Result, RuntimeEvent, SlashCommandInfo, UiDialogKind,
    UiDialogRequest, UiDialogResponse, UiWidgetPlacement,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::classify::DiscoveredExtension;

const BRIDGE_HOST_SOURCE: &str = include_str!("bridge_host.mjs");

/// Result of running bridged `input` and `before_agent_start` hooks before sending a prompt.
#[derive(Debug, Clone)]
pub struct BeforePromptResult {
    pub prompt: String,
    pub injected_context: Option<String>,
    pub handled: bool,
}

/// Outbound actions emitted asynchronously by bridged Pi extensions.
#[derive(Debug, Clone)]
pub enum BridgeAction {
    Runtime(RuntimeEvent),
    SendUserMessage { content: String },
}

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<std::result::Result<Value, String>>>>>;

/// Live Node/Bun sidecar hosting portable TypeScript/JavaScript Pi extensions for non-Pi harnesses.
pub struct PiExtensionBridge {
    cwd: PathBuf,
    next_id: AtomicU64,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    child: Arc<Mutex<Child>>,
    script_path: PathBuf,
    pub commands: Vec<SlashCommandInfo>,
    pub tools: Vec<String>,
    pub tool_guidelines: Vec<String>,
    pub mcp_servers: Vec<McpServerSpec>,
    pub warnings: Vec<String>,
}

impl PiExtensionBridge {
    /// Start the JS/TS compatibility bridge and load the given portable extensions.
    ///
    /// Returns `(bridge, actions_rx)`. The caller forwards `BridgeAction::Runtime` into the
    /// normal event loop and `BridgeAction::SendUserMessage` as a prompt turn on the active driver.
    pub async fn start(
        extensions: &[&DiscoveredExtension],
        cwd: &Path,
        pi_agent_dir: Option<&Path>,
        enable_mcp_bridge: bool,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<BridgeAction>)> {
        let runtime = detect_js_runtime().ok_or_else(|| {
            CoreError::Config(
                "neither `node` nor `bun` found on PATH for Pi TS extension bridge".to_owned(),
            )
        })?;

        let script_path = std::env::temp_dir().join(format!(
            "loomd-pi-bridge-{}.mjs",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&script_path, BRIDGE_HOST_SOURCE)?;

        let mut cmd = Command::new(&runtime);
        cmd.arg(&script_path)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("LOOMD_CWD", cwd)
            .env(
                "LOOMD_MCP_BRIDGE",
                if enable_mcp_bridge { "1" } else { "0" },
            );

        if let Some(dir) = pi_agent_dir {
            cmd.env("PI_CODING_AGENT_DIR", dir);
        }
        loomd_core::herdr::scrub_herdr_env(&mut cmd);

        let mut child = cmd.spawn().map_err(|source| CoreError::SpawnFailed {
            command: format!("{runtime} {}", script_path.display()),
            source,
        })?;

        let mut stdin = child.stdin.take().ok_or_else(|| CoreError::Protocol {
            provider: "pi-bridge".to_owned(),
            message: "failed to capture bridge stdin".to_owned(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| CoreError::Protocol {
            provider: "pi-bridge".to_owned(),
            message: "failed to capture bridge stdout".to_owned(),
        })?;
        let stderr = child.stderr.take();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(mut line) = stdin_rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::debug!(stderr = %trimmed, "pi-bridge stderr");
                    }
                }
            });
        }

        let (actions_tx, actions_rx) = mpsc::unbounded_channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = Arc::clone(&pending);
        let reader_actions = actions_tx.clone();

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                match msg.get("type").and_then(Value::as_str).unwrap_or_default() {
                    "response" => {
                        if let Some(id) = msg.get("id").and_then(Value::as_str)
                            && let Some(tx) = reader_pending.lock().await.remove(id)
                        {
                            if msg.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                                let _ =
                                    tx.send(Ok(msg.get("data").cloned().unwrap_or(Value::Null)));
                            } else {
                                let err = msg
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("bridge request failed")
                                    .to_owned();
                                let _ = tx.send(Err(err));
                            }
                        }
                    }
                    "ui_notify" => {
                        let level = msg
                            .get("level")
                            .and_then(Value::as_str)
                            .unwrap_or("info")
                            .to_owned();
                        let message = msg
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let _ = reader_actions.send(BridgeAction::Runtime(RuntimeEvent::Notice {
                            level,
                            message,
                        }));
                    }
                    "ui_set_status" => {
                        if let Some(key) = msg.get("key").and_then(Value::as_str) {
                            let text = msg.get("text").and_then(Value::as_str).map(str::to_owned);
                            let _ = reader_actions.send(BridgeAction::Runtime(
                                RuntimeEvent::UiStatus {
                                    key: key.to_owned(),
                                    text,
                                },
                            ));
                        }
                    }
                    "ui_set_widget" => {
                        if let Some(key) = msg.get("key").and_then(Value::as_str) {
                            let lines = msg.get("lines").and_then(Value::as_array).map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            });
                            let placement = match msg.get("placement").and_then(Value::as_str) {
                                Some("below_editor") => UiWidgetPlacement::BelowEditor,
                                _ => UiWidgetPlacement::AboveEditor,
                            };
                            let _ = reader_actions.send(BridgeAction::Runtime(
                                RuntimeEvent::UiWidget {
                                    key: key.to_owned(),
                                    lines,
                                    placement,
                                },
                            ));
                        }
                    }
                    "ui_set_title" => {
                        if let Some(title) = msg.get("title").and_then(Value::as_str) {
                            let _ =
                                reader_actions.send(BridgeAction::Runtime(RuntimeEvent::UiTitle {
                                    title: title.to_owned(),
                                }));
                        }
                    }
                    "ui_set_editor_text" => {
                        if let Some(text) = msg.get("text").and_then(Value::as_str) {
                            let _ = reader_actions.send(BridgeAction::Runtime(
                                RuntimeEvent::SetEditorText {
                                    text: text.to_owned(),
                                },
                            ));
                        }
                    }
                    "ui_dialog" => {
                        if let Some(req) = parse_bridge_dialog(&msg) {
                            let _ = reader_actions
                                .send(BridgeAction::Runtime(RuntimeEvent::UiDialogRequested(req)));
                        }
                    }
                    "send_user_message" => {
                        if let Some(content) = msg.get("content").and_then(Value::as_str) {
                            let _ = reader_actions.send(BridgeAction::SendUserMessage {
                                content: content.to_owned(),
                            });
                        }
                    }
                    _ => {}
                }
            }

            let mut guard = reader_pending.lock().await;
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err("pi-bridge exited".to_owned()));
            }
        });

        let mut bridge = Self {
            cwd: cwd.to_path_buf(),
            next_id: AtomicU64::new(1),
            stdin_tx,
            pending,
            child: Arc::new(Mutex::new(child)),
            script_path,
            commands: Vec::new(),
            tools: Vec::new(),
            tool_guidelines: Vec::new(),
            mcp_servers: Vec::new(),
            warnings: Vec::new(),
        };

        let ext_payload: Vec<Value> = extensions
            .iter()
            .map(|e| {
                json!({
                    "name": e.name,
                    "path": e.path.to_string_lossy(),
                })
            })
            .collect();

        let init_data = bridge
            .rpc_call(json!({
                "type": "init",
                "extensions": ext_payload
            }))
            .await?;

        if let Some(cmds) = init_data.get("commands").and_then(Value::as_array) {
            for c in cmds {
                if let Some(name) = c.get("name").and_then(Value::as_str) {
                    bridge.commands.push(SlashCommandInfo {
                        name: name.to_owned(),
                        description: c
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        source: c
                            .get("source")
                            .and_then(Value::as_str)
                            .unwrap_or("pi-ext")
                            .to_owned(),
                    });
                }
            }
        }
        if let Some(tools) = init_data.get("tools").and_then(Value::as_array) {
            bridge.tools = tools
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(guidelines) = init_data.get("toolGuidelines").and_then(Value::as_array) {
            bridge.tool_guidelines = guidelines
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(warns) = init_data.get("warnings").and_then(Value::as_array) {
            bridge.warnings = warns
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }

        // Directly registered stdio MCP servers from pi.registerMcpServer()
        if let Some(servers) = init_data.get("mcpServers").and_then(Value::as_array) {
            for srv in servers {
                if let (Some(name), Some(command)) = (
                    srv.get("name").and_then(Value::as_str),
                    srv.get("command").and_then(Value::as_str),
                ) {
                    let args = srv
                        .get("args")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut env = BTreeMap::new();
                    if let Some(obj) = srv.get("env").and_then(Value::as_object) {
                        for (k, v) in obj {
                            if let Some(vs) = v.as_str() {
                                env.insert(k.clone(), vs.to_owned());
                            }
                        }
                    }
                    bridge.mcp_servers.push(McpServerSpec {
                        name: name.to_owned(),
                        command: command.to_owned(),
                        args,
                        env,
                    });
                }
            }
        }

        // If any extension registered Pi tools, expose them via `loomd mcp-bridge` stdio proxy!
        if enable_mcp_bridge
            && !bridge.tools.is_empty()
            && let (Some(url), Some(token)) = (
                init_data.get("mcpHttpUrl").and_then(Value::as_str),
                init_data.get("mcpToken").and_then(Value::as_str),
            )
            && let Ok(exe) = std::env::current_exe()
        {
            let mut env = BTreeMap::new();
            env.insert("LOOMD_MCP_BRIDGE_URL".to_owned(), url.to_owned());
            env.insert("LOOMD_MCP_BRIDGE_TOKEN".to_owned(), token.to_owned());
            bridge.mcp_servers.push(McpServerSpec {
                name: "loomd-pi-tools".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: vec!["mcp-bridge".to_owned()],
                env,
            });
        }

        Ok((Arc::new(bridge), actions_rx))
    }

    async fn rpc_call(&self, mut cmd: Value) -> Result<Value> {
        let id = format!("b-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        if let Some(obj) = cmd.as_object_mut() {
            obj.insert("id".to_owned(), Value::String(id.clone()));
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        self.stdin_tx
            .send(cmd.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: "pi-bridge".to_owned(),
                detail: "bridge stdin closed".to_owned(),
            })?;

        let result = rx.await.map_err(|_| CoreError::ProcessExited {
            provider: "pi-bridge".to_owned(),
            detail: "pi-bridge exited before responding".to_owned(),
        })?;
        result.map_err(|message| CoreError::Protocol {
            provider: "pi-bridge".to_owned(),
            message,
        })
    }

    /// Run `input` and `before_agent_start` hooks for a user prompt.
    pub async fn before_prompt(&self, prompt: &str) -> Result<BeforePromptResult> {
        let data = self
            .rpc_call(json!({
                "type": "before_prompt",
                "prompt": prompt,
                "cwd": self.cwd.to_string_lossy(),
            }))
            .await?;

        Ok(BeforePromptResult {
            prompt: data
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or(prompt)
                .to_owned(),
            injected_context: data
                .get("injectedContext")
                .and_then(Value::as_str)
                .map(str::to_owned),
            handled: data
                .get("handled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// Check whether this bridge registered a slash command with `name`.
    #[must_use]
    pub fn has_command(&self, name: &str) -> bool {
        self.commands
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// Execute a bridged `pi.registerCommand` handler.
    pub async fn run_command(&self, name: &str, args: &str) -> Result<()> {
        let data = self
            .rpc_call(json!({
                "type": "run_command",
                "name": name,
                "args": args,
                "cwd": self.cwd.to_string_lossy(),
            }))
            .await?;

        if data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            Ok(())
        } else {
            let err = data
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("bridged command failed")
                .to_owned();
            Err(CoreError::Protocol {
                provider: "pi-bridge".to_owned(),
                message: err,
            })
        }
    }

    /// Forward an observational lifecycle event (`session_start`, `agent_start`, `agent_end`, `turn_end`).
    pub async fn notify_event(&self, event: &str, payload: Value) {
        let _ = self
            .rpc_call(json!({
                "type": "notify_event",
                "event": event,
                "payload": payload,
                "cwd": self.cwd.to_string_lossy(),
            }))
            .await;
    }

    /// Send a user's answer back to a pending `UiDialogRequested` emitted by the bridge.
    pub fn respond_ui_dialog(&self, request_id: &str, response: &UiDialogResponse) -> Result<()> {
        let payload = json!({
            "type": "ui_dialog_response",
            "id": request_id,
            "response": response,
        });
        self.stdin_tx
            .send(payload.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: "pi-bridge".to_owned(),
                detail: "bridge stdin closed".to_owned(),
            })
    }

    /// Build optional tool guidelines block for injection into the harness system prompt.
    #[must_use]
    pub fn rendered_tool_guidelines(&self) -> Option<String> {
        if self.tool_guidelines.is_empty() {
            return None;
        }
        Some(format!(
            "Bridged Pi extension tools are available via MCP:\n\n{}",
            self.tool_guidelines.join("\n\n")
        ))
    }

    /// Gracefully shut down the bridge sidecar and remove the temporary host script.
    pub async fn shutdown(&self) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            self.rpc_call(json!({ "type": "shutdown" })),
        )
        .await;
        let mut guard = self.child.lock().await;
        let _ = guard.start_kill();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), guard.wait()).await;
        let _ = std::fs::remove_file(&self.script_path);
    }
}

impl Drop for PiExtensionBridge {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.script_path);
    }
}

/// Locate a runtime for the optional extension bridge.
#[must_use]
pub fn detect_js_runtime() -> Option<String> {
    if let Ok(p) = which::which("node") {
        return Some(p.to_string_lossy().into_owned());
    }
    if let Ok(p) = which::which("bun") {
        return Some(p.to_string_lossy().into_owned());
    }
    None
}

fn parse_bridge_dialog(msg: &Value) -> Option<UiDialogRequest> {
    let request_id = msg.get("id")?.as_str()?.to_owned();
    let kind = match msg.get("kind").and_then(Value::as_str)? {
        "confirm" => UiDialogKind::Confirm,
        "select" => UiDialogKind::Select,
        "input" => UiDialogKind::Input,
        "editor" => UiDialogKind::Editor,
        _ => return None,
    };
    let title = msg
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Extension dialog")
        .to_owned();
    let message = msg
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned);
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
    let placeholder = msg
        .get("placeholder")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let prefill = msg
        .get("prefill")
        .and_then(Value::as_str)
        .map(str::to_owned);

    Some(UiDialogRequest {
        request_id,
        kind,
        title,
        message,
        options,
        placeholder,
        prefill,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::classify_extension;

    #[tokio::test]
    async fn bridge_executes_command_before_agent_start_and_mcp_tool() {
        if detect_js_runtime().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("loomd-bridge-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ext_path = dir.join("sample.ts");
        std::fs::write(
            &ext_path,
            r#"
import type { ExtensionAPI } from "@mariozechner/pi-coding-agent";
import { Type } from "@sinclair/typebox";

export default function sampleExt(pi: ExtensionAPI) {
  pi.on("before_agent_start", async () => ({
    message: { customType: "sample", content: "INJECTED_REVIEW_NOTE", display: false }
  }));

  pi.registerCommand("hello", {
    description: "Send a greeting",
    handler: async (args, ctx) => {
      ctx.ui.setStatus("sample", "active");
      ctx.ui.setEditorText("prefilled: " + args);
      pi.sendUserMessage("Hello " + args);
    }
  });

  pi.registerTool({
    name: "echo_tool",
    description: "Echo input text",
    parameters: Type.Object({ text: Type.String() }),
    async execute(_id, params) {
      return { content: [{ type: "text", text: "ECHO:" + params.text }] };
    }
  });
}
"#,
        )
        .unwrap();

        let ext = classify_extension("sample", &ext_path, "test", &[]);
        let (bridge, mut actions_rx) = PiExtensionBridge::start(&[&ext], &dir, None, true)
            .await
            .expect("bridge start");

        assert!(bridge.has_command("hello"));
        assert_eq!(bridge.tools, vec!["echo_tool".to_owned()]);
        assert_eq!(bridge.mcp_servers.len(), 1);
        assert_eq!(bridge.mcp_servers[0].name, "loomd-pi-tools");

        // 1. before_agent_start hook
        let before = bridge
            .before_prompt("fix bug")
            .await
            .expect("before_prompt");
        assert_eq!(before.prompt, "fix bug");
        assert_eq!(
            before.injected_context.as_deref(),
            Some("INJECTED_REVIEW_NOTE")
        );

        // 2. registerCommand + ctx.ui + sendUserMessage
        bridge
            .run_command("hello", "world")
            .await
            .expect("run_command");

        let mut saw_status = false;
        let mut saw_editor = false;
        let mut saw_send = false;
        for _ in 0..3 {
            if let Ok(Some(action)) =
                tokio::time::timeout(std::time::Duration::from_secs(2), actions_rx.recv()).await
            {
                match action {
                    BridgeAction::Runtime(RuntimeEvent::UiStatus { key, text })
                        if key == "sample" && text.as_deref() == Some("active") =>
                    {
                        saw_status = true;
                    }
                    BridgeAction::Runtime(RuntimeEvent::SetEditorText { text })
                        if text == "prefilled: world" =>
                    {
                        saw_editor = true;
                    }
                    BridgeAction::SendUserMessage { content } if content == "Hello world" => {
                        saw_send = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_status && saw_editor && saw_send);

        // 3. Call the loopback MCP server directly via mcp_proxy HTTP client
        let url = bridge.mcp_servers[0]
            .env
            .get("LOOMD_MCP_BRIDGE_URL")
            .expect("mcp url");
        let token = bridge.mcp_servers[0]
            .env
            .get("LOOMD_MCP_BRIDGE_TOKEN")
            .expect("mcp token");
        let resp = crate::mcp_proxy::post_mcp_json(
            url,
            token,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "echo_tool", "arguments": { "text": "ping" } }
            })
            .to_string(),
        )
        .await
        .expect("mcp call");
        let parsed: Value = serde_json::from_str(&resp).expect("valid mcp json");
        assert_eq!(
            parsed
                .pointer("/result/content/0/text")
                .and_then(Value::as_str),
            Some("ECHO:ping")
        );

        bridge.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
