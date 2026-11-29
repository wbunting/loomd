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
            r#"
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
"#,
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
