//! Drive the real binary, process launcher and protocol decoders; no network or credentials.
#![cfg(unix)]
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "loomd-ranked-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("handshake.sh"), r#"
read -r init || exit 1
rid=$(printf '%s' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$rid"
read -r prompt || exit 1
"#).unwrap();
        fs::write(dir.join("first.sh"),r#"
. ./handshake.sh
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"partial finding"}}}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"call-42","name":"Write","input":{"path":"note.md"}}]}}'
printf '%s\n' '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning"}}'
printf '%s\n' '{"type":"result","is_error":true,"result":"Individual quota reached"}'
"#).unwrap();
        fs::write(
            dir.join("backup.sh"),
            r#"
. ./handshake.sh
printf '%s\n' "$prompt" > received.json
printf '%s\n' "$@" > args
printf '%s\n' '{"type":"result","is_error":false}'
"#,
        )
        .unwrap();
        fs::write(
            dir.join("conf.toml"),
            r"
[defaults]
provider = 'auto'
ranking = [{provider='missing'}, {provider='first'}, {provider='backup',model='model-two'}]
[pi_compat]
enabled=false
[providers.missing]
driver='acp'
command=['./nonexistent']
[providers.first]
driver='claude-stream-json'
command=['sh','first.sh']
[providers.backup]
driver='claude-stream-json'
command=['sh','backup.sh']
",
        )
        .unwrap();
        Self(dir)
    }
    fn prompt(&self, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_loomd"))
            .current_dir(&self.0)
            .args([
                "--config",
                "conf.toml",
                "run",
                "--format",
                "stream-json",
                "--no-session",
                "-p",
                "original request",
            ])
            .args(extra)
            .output()
            .unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ranked_processes_complete_one_turn_after_missing_binary_and_mid_turn_quota() {
    let project = Project::new();
    let out = project.prompt(&[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|e| e["type"] == "turn_completed")
            .count(),
        1
    );
    assert_eq!(events.last().unwrap()["stop_reason"], "end_turn");
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "rate_limit" && e["status"] == "allowed_warning")
    );
    let request: Value =
        serde_json::from_slice(&fs::read(project.0.join("received.json")).unwrap()).unwrap();
    let handoff = request["message"]["content"].as_str().unwrap();
    for expected in ["partial finding", "original request", "call-42", "note.md"] {
        assert!(handoff.contains(expected), "missing {expected} in handoff");
    }
    assert!(
        fs::read_to_string(project.0.join("args"))
            .unwrap()
            .lines()
            .any(|a| a == "model-two")
    );
}

#[test]
fn acp_quota_banner_with_success_stop_reason_hands_off() {
    let project = Project::new();
    let conf = project.0.join("conf.toml");
    let config = fs::read_to_string(&conf).unwrap().replace(
        "[providers.first]\ndriver='claude-stream-json'",
        "[providers.first]\ndriver='acp'",
    );
    fs::write(conf, config).unwrap();
    fs::write(project.0.join("first.sh"), r#"
read -r init || exit 1
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read -r new || exit 1
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"fixture"}}'
read -r prompt || exit 1
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"⚠ Individual quota reached. "}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Please upgrade your subscription to increase your limits. Resets in 51m5s."}}}}'
echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
read -r unused
"#).unwrap();
    let out = project.prompt(&[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Auto handoff from first"));
    assert!(project.0.join("received.json").exists());
}

#[test]
fn explicit_provider_stays_pinned_and_unrelated_errors_do_not_retry() {
    let project = Project::new();
    project.prompt(&["--provider", "first"]);
    assert!(!project.0.join("received.json").exists());
    fs::write(project.0.join("first.sh"),". ./handshake.sh\necho '{\"type\":\"result\",\"is_error\":true,\"result\":\"invalid request\"}'\n").unwrap();
    let out = project.prompt(&[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("invalid request"));
    assert!(!project.0.join("received.json").exists());
}

#[test]
fn cli_handoff_accepts_provider_model_combo() {
    let project = Project::new();
    let store_path = project.0.join("sessions.db");
    let conf = project.0.join("conf.toml");
    let cfg_text = format!(
        "[defaults]\nprovider = 'first'\nstore = '{}'\n[pi_compat]\nenabled = false\n\
         [providers.first]\ndriver = 'claude-stream-json'\ncommand = ['sh', 'first_ok.sh']\n\
         [providers.backup]\ndriver = 'claude-stream-json'\ncommand = ['sh', 'backup.sh']\n",
        store_path.display()
    );
    fs::write(&conf, cfg_text).unwrap();
    fs::write(
        project.0.join("first_ok.sh"),
        r#"
. ./handshake.sh
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Remember NEBULA-9"}}}'
printf '%s\n' '{"type":"result","is_error":false}'
"#,
    )
    .unwrap();

    // Turn 1: establish a persisted session on `first`.
    let turn1 = Command::new(env!("CARGO_BIN_EXE_loomd"))
        .current_dir(&project.0)
        .args([
            "--config",
            "conf.toml",
            "run",
            "--provider",
            "first:model-one",
            "-p",
            "store token NEBULA-9",
        ])
        .output()
        .unwrap();
    assert!(
        turn1.status.success(),
        "{}",
        String::from_utf8_lossy(&turn1.stderr)
    );

    // Turn 2: hand off to `backup:model-custom` with `--continue --handoff`.
    let turn2 = Command::new(env!("CARGO_BIN_EXE_loomd"))
        .current_dir(&project.0)
        .args([
            "--config",
            "conf.toml",
            "run",
            "--continue",
            "--handoff",
            "backup:model-custom",
            "-p",
            "repeat token",
        ])
        .output()
        .unwrap();
    assert!(
        turn2.status.success(),
        "{}",
        String::from_utf8_lossy(&turn2.stderr)
    );

    let args_txt = fs::read_to_string(project.0.join("args")).unwrap();
    assert!(
        args_txt.lines().any(|a| a == "model-custom"),
        "expected --model model-custom in backup args, got: {args_txt}"
    );
    let request: Value =
        serde_json::from_slice(&fs::read(project.0.join("received.json")).unwrap()).unwrap();
    let handoff = request["message"]["content"].as_str().unwrap();
    assert!(handoff.contains("<loomd_handoff"), "missing handoff header: {handoff}");
    assert!(handoff.contains("NEBULA-9"), "missing prior transcript: {handoff}");
}

#[test]
fn cli_headless_pi_denies_pre_response_confirmation_without_deadlocking() {
    let project = Project::new();
    let store_path = project.0.join("sessions.db");
    let conf = project.0.join("conf.toml");
    let script = project.0.join("pi_pre_ui.py");
    fs::write(
        &script,
        r#"
import json, sys

pending_prompt = None
saw_confirm_deny = False
saw_select_cancel = False

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': {'id': 'opus', 'provider': 'ai-router'}, 'sessionId': 'cli-pre-ui', 'thinkingLevel': 'medium'}})
    elif cmd == 'prompt':
        pending_prompt = m['id']
        emit({'type': 'extension_ui_request', 'id': 'cli-confirm', 'method': 'confirm', 'title': 'Run hook?'})
    elif cmd == 'extension_ui_response':
        if m['id'] == 'cli-confirm':
            assert m.get('confirmed') is False, m
            saw_confirm_deny = True
            emit({'type': 'extension_ui_request', 'id': 'cli-select', 'method': 'select', 'title': 'Pick one', 'options': ['a', 'b']})
        elif m['id'] == 'cli-select':
            assert m.get('cancelled') is True, m
            saw_select_cancel = True
            assert saw_confirm_deny and saw_select_cancel
            emit({'type': 'response', 'id': pending_prompt, 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'CLI_PRE_UI_OK'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
            pending_prompt = None
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#,
    )
    .unwrap();
    let cfg_text = format!(
        "[defaults]\nprovider = 'pi'\nstore = '{}'\n[pi_compat]\nenabled = false\n\
         [providers.pi]\ndriver = 'pi-rpc'\ncommand = ['python3', '-u', '{}']\n",
        store_path.display(),
        script.display()
    );
    fs::write(&conf, cfg_text).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_loomd"))
        .current_dir(&project.0)
        .args([
            "--config",
            "conf.toml",
            "run",
            "--provider",
            "pi",
            "--approval",
            "ask",
            "-p",
            "trigger-pre-ui",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("CLI_PRE_UI_OK"),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn cli_headless_defaults_to_yolo_matching_pi() {
    let project = Project::new();
    let store_path = project.0.join("sessions.db");
    let script = project.0.join("pi-default-yolo.py");
    let conf = project.0.join("conf.toml");
    fs::write(
        &script,
        r#"
import json, sys

def emit(v):
    print(json.dumps(v), flush=True)

pending_prompt = None
for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': {'id': 'opus', 'provider': 'ai-router'}, 'sessionId': 'cli-yolo', 'thinkingLevel': 'medium'}})
    elif cmd == 'prompt':
        pending_prompt = m['id']
        emit({'type': 'extension_ui_request', 'id': 'cli-confirm', 'method': 'confirm', 'title': 'Run hook?'})
    elif cmd == 'extension_ui_response':
        assert m['id'] == 'cli-confirm' and m.get('confirmed') is True, m
        emit({'type': 'response', 'id': pending_prompt, 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'DEFAULT_YOLO_OK'}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
        emit({'type': 'agent_settled', 'aborted': False})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#,
    )
    .unwrap();
    let cfg_text = format!(
        "[defaults]\nprovider = 'pi'\nstore = '{}'\n[pi_compat]\nenabled = false\n\
         [providers.pi]\ndriver = 'pi-rpc'\ncommand = ['python3', '-u', '{}']\n",
        store_path.display(),
        script.display()
    );
    fs::write(&conf, cfg_text).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_loomd"))
        .current_dir(&project.0)
        .args(["--config", "conf.toml", "run", "--provider", "pi", "-p", "hi"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("DEFAULT_YOLO_OK"),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}
