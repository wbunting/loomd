//! Exercise live permission changes against real subprocess protocol readers, without credentials.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use loomd_core::{
    ApprovalDecision, ApprovalMode, DriverKind, DriverSession, ProviderConfig, ProviderDriver,
    RuntimeEvent, SessionStartOptions,
};
use loomd_drivers::{AcpDriver, ClaudeDriver, CodexDriver, PiRpcDriver};
use tokio::sync::mpsc;

const MOCK: &str = r"
import json, sys
kind, initial, resume = sys.argv[1:4]
native_mode = 'bypassPermissions' if initial == 'yolo' else 'default'
policy = initial
native_approval = True
refuse = False

def emit(value):
    print(json.dumps(value), flush=True)

def complete():
    if kind == 'codex':
        emit({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
    elif kind == 'claude':
        emit({'type': 'result', 'is_error': False})
    elif kind == 'pi':
        emit({'type': 'agent_end'})
    else:
        emit({'id': prompt_id, 'result': {'stopReason': 'end_turn'}})

for line in sys.stdin:
    m = json.loads(line)
    mid, method, params = m.get('id'), m.get('method'), m.get('params', {})
    if kind == 'codex':
        if method == 'initialize':
            emit({'id': mid, 'result': {}})
        elif method in ['thread/start', 'thread/resume']:
            expected = 'never' if initial == 'yolo' else 'on-request'
            sandbox = 'danger-full-access' if initial == 'yolo' else 'workspace-write'
            assert params['approvalPolicy'] == expected, params
            assert params['sandbox'] == sandbox, params
            assert (method == 'thread/resume') == (resume == 'yes'), method
            emit({'id': mid, 'result': {'thread': {'id': 'thread-1'}}})
        elif method == 'turn/start':
            policy = params['input'][0]['text']
            expected = {'ask': 'on-request', 'auto-edit': 'on-request', 'yolo': 'never', 'plan': 'untrusted'}[policy]
            sandbox = {'ask': 'workspaceWrite', 'auto-edit': 'workspaceWrite', 'yolo': 'dangerFullAccess', 'plan': 'readOnly'}[policy]
            assert params['approvalPolicy'] == expected, params
            assert params['sandboxPolicy']['type'] == sandbox, params
            emit({'id': mid, 'result': {'turn': {'id': 'turn-1'}}})
            emit({'id': 'permission', 'method': 'item/commandExecution/requestApproval', 'params': {}})
        elif mid == 'permission':
            assert m['result']['decision'] == ('decline' if policy == 'plan' else 'accept'), m
            complete()
    elif kind == 'claude':
        if m.get('type') == 'control_request':
            req = m['request']
            if req['subtype'] == 'initialize':
                assert '--allow-dangerously-skip-permissions' in sys.argv
                idx = sys.argv.index('--permission-mode')
                assert sys.argv[idx + 1] == ('bypassPermissions' if initial == 'yolo' else 'default')
            if req['subtype'] == 'set_permission_mode':
                native_mode = req['mode']
            emit({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': m['request_id'], 'response': {}}})
        elif m.get('type') == 'user':
            policy = m['message']['content']
            assert native_mode == {'ask': 'default', 'auto-edit': 'acceptEdits', 'yolo': 'bypassPermissions', 'plan': 'plan'}[policy]
            emit({'type': 'control_request', 'request_id': 'permission', 'request': {'subtype': 'can_use_tool', 'tool_name': 'Bash', 'input': {'command': 'true'}}})
        elif m.get('type') == 'control_response':
            result = m['response']['response']
            assert result['behavior'] == ('deny' if policy == 'plan' else 'allow'), m
            if policy != 'plan':
                assert result['updatedInput'] == {'command': 'true'}, m
            complete()
    elif kind == 'pi':
        if m.get('type') == 'get_state':
            emit({'type': 'response', 'id': mid, 'success': True, 'data': {}})
        elif m.get('type') == 'prompt':
            policy = m['message']
            emit({'type': 'response', 'id': mid, 'success': True, 'data': {}})
            emit({'type': 'extension_ui_request', 'id': 'permission', 'method': 'confirm', 'title': 'Run tool?'})
        elif m.get('type') == 'extension_ui_response':
            assert m['confirmed'] == (policy != 'plan'), m
            complete()
    elif kind in ('acp','acp-local'):
        if method == 'initialize':
            emit({'id': mid, 'result': {'protocolVersion': 1}})
        elif method == 'session/new':
            if kind == 'acp-local':
                native_approval = False
                emit({'id':mid,'result':{'sessionId':'local','configOptions':[{'id':'approval','currentValue':'prompt','options':[{'value':'prompt'},{'value':'deny'}]}]}})
                continue
            emit({'id': mid, 'result': {'sessionId': 'session-1', 'configOptions': [{'id': 'approval', 'options': [{'value': v} for v in ['ask', 'auto-edit', 'yolo', 'plan']]}]}})
        elif method == 'session/set_config_option':
            if params['configId'] == 'preset':
                if params['value'] in ['drift', 'notify', 'refuse']:
                    assert policy == 'ask'
                    policy = 'yolo'
                    native_approval = True
                    refuse = params['value'] == 'refuse'
                    options = [{'id':'approval','currentValue':policy,'options':[{'value':v} for v in ['ask','auto-edit','yolo','plan']]}]
                    if params['value'] == 'notify':
                        emit({'id':mid,'result':{}})
                        emit({'method':'session/update','params':{'sessionId':'session-1','update':{'sessionUpdate':'config_option_update','configOptions':options}}})
                    else:
                        emit({'id':mid,'result':{'configOptions':options}})
                    continue
                assert policy == 'yolo'
                if params['value'] == 'grouped':
                    groups = [{'group': name, 'options': [{'value': v} for v in choices]} for name, choices in [('interactive', ['ask', 'auto-edit']), ('other', ['yolo', 'plan'])]]
                    emit({'id': mid, 'result': {'configOptions': [{'id': 'approval', 'type': 'select', 'options': groups}]}})
                    continue
                native_approval = False
                emit({'id': mid, 'result': {'configOptions': []}})
                continue
            assert native_approval and params['configId'] == 'approval', params
            if refuse:
                emit({'id':mid,'error':{'code':-32000,'message':'restore refused'}})
                continue
            policy = params['value']
            emit({'id': mid, 'result': {}})
        elif method == 'session/prompt':
            if not native_approval:
                policy = 'ask'
            assert params['prompt'][0]['text'] == policy, params
            prompt_id = mid
            emit({'id': 'permission', 'method': 'session/request_permission', 'params': {'toolCall': {'kind': 'execute'}, 'options': [{'optionId': 'yes', 'name': 'Allow', 'kind': 'allow_once'}, {'optionId': 'no', 'name': 'Deny', 'kind': 'reject_once'}]}})
        elif mid == 'permission':
            assert m['result']['outcome']['optionId'] == ('no' if policy == 'plan' else 'yes'), m
            complete()
";

#[tokio::test]
async fn cancelling_a_prompt_during_native_reconciliation_prevents_submission() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let script = r#"
import json,sys,socket
restore=None; drift=False; cancelled=False

def emit(x):print(json.dumps(x),flush=True)
def reply(i,r):emit({'id':i,'result':r})
def opts(mode):return [{'id':'approval','currentValue':mode,'options':[{'value':v} for v in ['ask','plan','auto-edit','yolo']]}]
def update(u):emit({'method':'session/update','params':{'sessionId':'child','update':u}})
for line in sys.stdin:
    m=json.loads(line);method=m.get('method');i=m.get('id')
    if method=='initialize':reply(i,{'protocolVersion':1})
    elif method=='session/new':reply(i,{'sessionId':'child','configOptions':opts('ask')})
    elif method=='session/set_config_option':
        assert m['params']['configId']=='approval' and m['params']['value']=='ask'
        if drift:
            restore=i;update({'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'restoring'}})
        else:reply(i,{})
    elif method=='session/cancel':
        assert drift and restore is not None;cancelled=True;drift=False
        with socket.create_connection(('127.0.0.1',PORT), timeout=5) as gate: assert gate.recv(1)==b'!'
        reply(restore,{'configOptions':opts('ask')})
    elif method=='session/prompt':
        prompt=m['params']['prompt'][0]['text']
        if prompt=='seed':
            drift=True;update({'sessionUpdate':'config_option_update','configOptions':opts('yolo')})
        else:assert prompt=='next' and cancelled, prompt
        reply(i,{'stopReason':'end_turn'})
"#.replace("PORT",&listener.local_addr().unwrap().port().to_string());
    let cfg = ProviderConfig {
        driver: DriverKind::Acp,
        command: vec!["python3".into(), "-u".into(), "-c".into(), script.into()],
        env: BTreeMap::new(),
        model: None,
        description: None,
        enabled: Some(true),
    };
    let opts = SessionStartOptions::new(
        "acp".into(),
        std::env::temp_dir(),
        ApprovalMode::Ask,
        None,
        None,
    );
    tokio::time::timeout(Duration::from_secs(10),async {
        let (session,mut events)=AcpDriver.start_session(&cfg,opts).await.unwrap();
        session.send_prompt("seed").await.unwrap();while !matches!(events.recv().await.unwrap(),RuntimeEvent::TurnCompleted{..}) {}
        let pending=tokio::spawn({let session=session.clone();async move{session.send_prompt("must not be delivered").await}});
        while !matches!(events.recv().await.unwrap(),RuntimeEvent::TextDelta{text} if text=="restoring") {}
        session.interrupt().await.unwrap();pending.await.unwrap().unwrap();assert!(matches!(events.recv().await.unwrap(),RuntimeEvent::TurnCompleted{stop_reason:loomd_core::StopReason::Cancelled,..}));
        listener.accept().await.unwrap().0.write_all(b"!").await.unwrap();
        session.send_prompt("next").await.unwrap();assert!(matches!(events.recv().await.unwrap(),RuntimeEvent::TurnCompleted{stop_reason:loomd_core::StopReason::EndTurn,..}));session.close().await.unwrap();
    }).await.unwrap();
}

const DEPENDENT_OPTIONS: &str = r#"import json,sys
model='A';preset='default';effort='low';policy='ask';mode=sys.argv[1] if len(sys.argv)>1 else 'compatible'
def options():return [{'id':'engine','category':'model','currentValue':model,'options':[{'value':v,'name':v} for v in ['A','B']]},{'id':'preset','currentValue':preset,'options':[{'value':v} for v in ['default','dependent','refuse']]},{'id':'thought_level','currentValue':effort,'options':[{'value':v} for v in ['low','high']]},{'id':'approval','currentValue':policy,'options':[{'value':v} for v in ['ask','auto-edit','yolo','plan']]}]
def emit(m):print(json.dumps(m),flush=True)
for line in sys.stdin:
    m=json.loads(line);method=m.get('method');p=m.get('params',{});res={}
    if method=='initialize':res={'protocolVersion':1}
    elif method=='session/new':res={'sessionId':'wrapped','configOptions':options()}
    elif method=='session/set_config_option':
        if p['configId']=='preset':preset=p['value'];model='B'
        elif p['configId']=='approval':
            policy=p['value']
            if policy=='plan':model='B'
        elif p['configId']=='thought_level':effort=p['value'];model='B'
        elif p['configId']=='engine' and preset!='refuse':
            model=p['value']
            if mode=='incompatible':effort='low'
        res={'configOptions':options()}
    elif method=='session/prompt':
        emit({'method':'session/update','params':{'sessionId':'wrapped','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':mode+':'+model+'/'+effort+'/'+policy}}}});res={'stopReason':'end_turn'}
    if 'id' in m:emit({'id':m['id'],'result':res})
"#;

async fn prompt_report(
    session: &dyn DriverSession,
    events: &mut mpsc::UnboundedReceiver<RuntimeEvent>,
) -> String {
    session.send_prompt("report model").await.unwrap();
    let mut report = String::new();
    loop {
        match events.recv().await.unwrap() {
            RuntimeEvent::TextDelta { text } => report.push_str(&text),
            RuntimeEvent::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, loomd_core::StopReason::EndTurn);
                break;
            }
            _ => {}
        }
    }

    report
}

#[tokio::test]
async fn wrapped_preset_changes_direct_model_but_cannot_override_ranked_pin() {
    for ranked in [true, false] {
        let mut cfg = loomd_core::Config::default();
        cfg.pi_compat.enabled = false;
        cfg.providers.get_mut("agy").unwrap().command = vec![
            "python3".into(),
            "-u".into(),
            "-c".into(),
            DEPENDENT_OPTIONS.into(),
        ];
        cfg.defaults.ranking = vec![loomd_core::config::RankedProvider {
            provider: "agy".into(),
            model: Some("A".into()),
            effort: None,
        }];
        let cwd = std::env::temp_dir();
        let registry = loomd_pi_compat::PiCompatRegistry::load(&cfg.pi_compat, &cwd);
        let factory: Arc<dyn loomd_core::DriverFactory> =
            Arc::new(loomd_drivers::DefaultDriverFactory::default());
        let opts = SessionStartOptions::new(
            if ranked { "auto" } else { "agy" }.into(),
            cwd,
            ApprovalMode::Ask,
            Some("A".into()),
            None,
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            let started = loomd_drivers::start_selected(&cfg, &factory, &registry, opts)
                .await
                .unwrap();
            let session = started.driver;
            let mut events = started.events;
            session
                .set_config_option("preset", &serde_json::json!("dependent"))
                .await
                .unwrap();
            assert_eq!(
                prompt_report(&*session, &mut events).await,
                if ranked {
                    "compatible:A/low/ask"
                } else {
                    "compatible:B/low/ask"
                }
            );
            session
                .set_thinking_level(loomd_core::ThinkingLevel::High)
                .await
                .unwrap();
            assert_eq!(
                prompt_report(&*session, &mut events).await,
                if ranked {
                    "compatible:A/high/ask"
                } else {
                    "compatible:B/high/ask"
                }
            );
            session.set_approval_mode(ApprovalMode::Plan).await.unwrap();
            assert_eq!(
                prompt_report(&*session, &mut events).await,
                if ranked {
                    "compatible:A/high/plan"
                } else {
                    "compatible:B/high/plan"
                }
            );
            if ranked {
                assert!(
                    session
                        .set_config_option("preset", &serde_json::json!("refuse"))
                        .await
                        .is_err()
                );
                session.send_prompt("must not run on B").await.unwrap();
                loop {
                    match events.recv().await.unwrap() {
                        RuntimeEvent::TextDelta { text } => panic!("unexpected prompt on {text}"),
                        RuntimeEvent::TurnCompleted { stop_reason, .. } => {
                            assert_eq!(stop_reason, loomd_core::StopReason::Error);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            session.close().await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn ranked_startup_skips_incompatible_model_effort_pair() {
    let mut cfg = loomd_core::Config::default();
    cfg.pi_compat.enabled = false;
    cfg.defaults.ranking.clear();
    for mode in ["incompatible", "compatible"] {
        let mut provider = cfg.providers["agy"].clone();
        provider.command = vec![
            "python3".into(),
            "-u".into(),
            "-c".into(),
            DEPENDENT_OPTIONS.into(),
            mode.into(),
        ];
        cfg.providers.insert(mode.into(), provider);
        cfg.defaults
            .ranking
            .push(loomd_core::config::RankedProvider {
                provider: mode.into(),
                model: Some("A".into()),
                effort: Some("high".into()),
            });
    }
    let cwd = std::env::temp_dir();
    let registry = loomd_pi_compat::PiCompatRegistry::load(&cfg.pi_compat, &cwd);
    let factory: Arc<dyn loomd_core::DriverFactory> =
        Arc::new(loomd_drivers::DefaultDriverFactory::default());
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut started = loomd_drivers::start_selected(
            &cfg,
            &factory,
            &registry,
            SessionStartOptions::new("auto".into(), cwd, ApprovalMode::Ask, None, None),
        )
        .await
        .unwrap();
        assert_eq!(
            prompt_report(&*started.driver, &mut started.events).await,
            "compatible:A/high/ask"
        );
        started.driver.close().await.unwrap();
    })
    .await
    .unwrap();
}

async fn exercise(kind: &str, initial: ApprovalMode, resume: bool) {
    let (driver_kind, driver): (DriverKind, Box<dyn ProviderDriver>) = match kind {
        "codex" => (DriverKind::CodexAppServer, Box::new(CodexDriver)),
        "claude" => (DriverKind::ClaudeStreamJson, Box::new(ClaudeDriver)),
        "pi" => (DriverKind::PiRpc, Box::new(PiRpcDriver)),
        "acp" | "acp-local" => (DriverKind::Acp, Box::new(AcpDriver)),
        _ => unreachable!(),
    };
    let cfg = ProviderConfig {
        driver: driver_kind,
        command: vec![
            "python3".into(),
            "-u".into(),
            "-c".into(),
            MOCK.into(),
            kind.into(),
            initial.as_str().into(),
            if resume { "yes" } else { "no" }.into(),
        ],
        env: BTreeMap::new(),
        model: None,
        description: None,
        enabled: Some(true),
    };
    let opts = SessionStartOptions::new(
        kind.into(),
        std::env::temp_dir(),
        initial,
        None,
        resume.then(|| "thread-1".into()),
    );
    let (session, mut events) = driver.start_session(&cfg, opts).await.unwrap();
    if kind == "acp-local" {
        session.send_prompt("ask").await.unwrap();
        finish_turn(&session, &mut events, ApprovalMode::Ask).await;
        session.close().await.unwrap();
        return;
    }
    for mode in [
        ApprovalMode::Yolo,
        ApprovalMode::Plan,
        ApprovalMode::Ask,
        ApprovalMode::AutoEdit,
        ApprovalMode::Yolo,
    ] {
        session.set_approval_mode(mode).await.unwrap();
        session.send_prompt(mode.as_str()).await.unwrap();
        finish_turn(&session, &mut events, mode).await;
    }
    if kind == "acp" {
        // Regrouping still requires the native downgrade: the subprocess rejects
        // this prompt unless it has received approval=ask after the refresh.
        session
            .set_config_option("preset", &serde_json::json!("grouped"))
            .await
            .unwrap();
        session.set_approval_mode(ApprovalMode::Ask).await.unwrap();
        session.send_prompt("ask").await.unwrap();
        finish_turn(&session, &mut events, ApprovalMode::Ask).await;
        session.set_approval_mode(ApprovalMode::Yolo).await.unwrap();
        session.set_approval_mode(ApprovalMode::Ask).await.unwrap();
        for preset in ["drift", "notify"] {
            let mut changes = session.config_option_changes().unwrap();
            session
                .set_config_option("preset", &serde_json::json!(preset))
                .await
                .unwrap();
            if preset == "notify" {
                changes.changed().await.unwrap();
            }
            session.send_prompt("ask").await.unwrap();
            finish_turn(&session, &mut events, ApprovalMode::Ask).await;
        }
        session.set_approval_mode(ApprovalMode::Yolo).await.unwrap();
        // Removing the selector instead requires local enforcement.
        session
            .set_config_option("preset", &serde_json::json!("local-only"))
            .await
            .unwrap();
        session.set_approval_mode(ApprovalMode::Ask).await.unwrap();
        session.send_prompt("ask").await.unwrap();
        finish_turn(&session, &mut events, ApprovalMode::Ask).await;
    }
    if kind == "acp" {
        assert!(
            session
                .set_config_option("preset", &serde_json::json!("refuse"))
                .await
                .is_err()
        );
        assert!(session.config_options().await.is_err());
        assert!(session.send_prompt("ask").await.is_err());
    }
    session.close().await.unwrap();
}

async fn finish_turn(
    session: &Arc<dyn DriverSession>,
    events: &mut mpsc::UnboundedReceiver<RuntimeEvent>,
    mode: ApprovalMode,
) {
    let mut approvals = 0;
    loop {
        match events
            .recv()
            .await
            .expect("driver closed before completing turn")
        {
            RuntimeEvent::ApprovalRequested(req) => {
                assert!(matches!(mode, ApprovalMode::Ask | ApprovalMode::AutoEdit));
                approvals += 1;
                session
                    .respond_approval(
                        &req.request_id,
                        ApprovalDecision::AllowOnce { option_id: None },
                    )
                    .await
                    .unwrap();
            }
            RuntimeEvent::TurnCompleted { .. } => break,
            RuntimeEvent::Error { message, .. } => panic!("driver error: {message}"),
            _ => {}
        }
    }
    assert_eq!(
        approvals,
        usize::from(matches!(mode, ApprovalMode::Ask | ApprovalMode::AutoEdit))
    );
}

#[tokio::test]
async fn codex_live_approval_updates_start_and_resumed_threads() {
    tokio::time::timeout(Duration::from_secs(15), async {
        for resume in [false, true] {
            for mode in [ApprovalMode::Ask, ApprovalMode::Yolo] {
                exercise("codex", mode, resume).await;
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn claude_live_approval_updates_native_control_and_reader() {
    tokio::time::timeout(
        Duration::from_secs(15),
        exercise("claude", ApprovalMode::Ask, false),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn pi_live_approval_updates_extension_confirmations() {
    tokio::time::timeout(
        Duration::from_secs(15),
        exercise("pi", ApprovalMode::Ask, false),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn unrelated_native_approval_vocabulary_uses_local_permissions() {
    tokio::time::timeout(
        Duration::from_secs(15),
        exercise("acp-local", ApprovalMode::Ask, false),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn acp_live_approval_updates_advertised_config_and_reader() {
    tokio::time::timeout(
        Duration::from_secs(15),
        exercise("acp", ApprovalMode::Ask, false),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn acp_mapped_permission_mode_config_forwarding_and_client_boundary_policy() {
    // Mirrors Antigravity (`default`/`accept-edits`/`auto`/`plan`) and OpenCode (`build`/`plan`).
    let script = r#"
import json, sys
flavor = sys.argv[1]
if flavor == "agy":
    choices = ["default", "accept-edits", "auto", "plan"]
    current = "default"
else:
    choices = ["build", "plan"]
    current = "build"
set_calls = []

def emit(v):
    print(json.dumps(v), flush=True)

def opts():
    return [
        {"id": "thought_level", "category": "thought_level", "type": "select", "currentValue": "high",
         "options": [{"value": "low"}, {"value": "high"}]},
        {"id": "mode", "category": "mode", "type": "select", "currentValue": current,
         "options": [{"value": c, "name": c} for c in choices]},
    ]

perm_seq = 0
pending_prompt = None
pending_checks = []

def ask_next():
    global perm_seq
    if not pending_checks:
        emit({"id": pending_prompt, "result": {"stopReason": "end_turn"}})
        return
    perm_seq += 1
    tc_id, kind, omit_perm_kind, expected_decision = pending_checks[0]
    if omit_perm_kind:
        emit({"method": "session/update", "params": {
            "sessionId": "mapped-1",
            "update": {"sessionUpdate": "tool_call", "toolCallId": tc_id, "title": tc_id, "kind": kind, "status": "pending"}
        }})
        tc = {"toolCallId": tc_id, "title": tc_id}
    else:
        tc = {"toolCallId": tc_id, "title": tc_id, "kind": kind}
    emit({
        "id": f"perm-{perm_seq}",
        "method": "session/request_permission",
        "params": {
            "toolCall": tc,
            "options": [
                {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                {"optionId": "no", "name": "Deny", "kind": "reject_once"},
            ],
        },
    })

for line in sys.stdin:
    m = json.loads(line)
    mid, method, params = m.get("id"), m.get("method"), m.get("params") or {}
    if method == "initialize":
        emit({"id": mid, "result": {"protocolVersion": 1}})
    elif method == "session/new":
        emit({"id": mid, "result": {"sessionId": "mapped-1", "configOptions": opts()}})
    elif method == "session/set_config_option":
        assert params["configId"] == "mode", params
        current = params["value"]
        set_calls.append(current)
        emit({"id": mid, "result": {"configOptions": opts()}})
    elif method == "session/prompt":
        pending_prompt = mid
        tag = params["prompt"][0]["text"]
        emit({"method": "session/update", "params": {
            "sessionId": "mapped-1",
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"{current}:{','.join(set_calls)}"}}
        }})
        if tag == "ask-matrix":
            # read + inferred search auto-allow; edit + execute prompt the caller (which allows once in test)
            pending_checks = [
                ("c1", "read", False, "yes"),
                ("c2", "search", True, "yes"),
                ("c3", "edit", False, "yes"),
                ("c4", "execute", False, "yes"),
            ]
            ask_next()
        elif tag == "auto-edit-matrix":
            pending_checks = [
                ("c5", "read", False, "yes"),
                ("c6", "edit", True, "yes"),
                ("c7", "execute", False, "yes"),
            ]
            ask_next()
        elif tag == "plan-matrix":
            # read-only auto-allows in plan mode; edit + execute auto-deny
            pending_checks = [
                ("c8", "read", False, "yes"),
                ("c9", "think", True, "yes"),
                ("c10", "edit", False, "no"),
                ("c11", "execute", False, "no"),
            ]
            ask_next()
        elif tag == "yolo-matrix":
            pending_checks = [
                ("c12", "execute", False, "yes"),
            ]
            ask_next()
        else:
            emit({"id": mid, "result": {"stopReason": "end_turn"}})
    elif isinstance(mid, str) and mid.startswith("perm-"):
        _, _, _, expected = pending_checks.pop(0)
        assert m["result"]["outcome"]["optionId"] == expected, (m, expected)
        ask_next()
"#;

    tokio::time::timeout(Duration::from_secs(15), async {
        async fn run_matrix(
            session: &Arc<dyn DriverSession>,
            events: &mut mpsc::UnboundedReceiver<RuntimeEvent>,
            prompt: &str,
            expected_prompts: usize,
        ) -> String {
            session.send_prompt(prompt).await.unwrap();
            let mut text = String::new();
            let mut prompted = 0usize;
            loop {
                match events.recv().await.unwrap() {
                    RuntimeEvent::TextDelta { text: delta } => text.push_str(&delta),
                    RuntimeEvent::ApprovalRequested(req) => {
                        prompted += 1;
                        session
                            .respond_approval(
                                &req.request_id,
                                ApprovalDecision::AllowOnce { option_id: None },
                            )
                            .await
                            .unwrap();
                    }
                    RuntimeEvent::TurnCompleted { stop_reason, .. } => {
                        assert_eq!(stop_reason, loomd_core::StopReason::EndTurn);
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(prompted, expected_prompts, "prompt {prompt}");
            text
        }

        // 1. Antigravity-like flavor: starts in Yolo -> forwards "auto", hides owned `mode` option.
        let agy_cfg = ProviderConfig {
            driver: DriverKind::Acp,
            command: vec![
                "python3".into(),
                "-u".into(),
                "-c".into(),
                script.into(),
                "agy".into(),
            ],
            env: BTreeMap::new(),
            model: None,
            description: None,
            enabled: Some(true),
        };
        let (session, mut events) = AcpDriver
            .start_session(
                &agy_cfg,
                SessionStartOptions::new(
                    "agy".into(),
                    std::env::temp_dir(),
                    ApprovalMode::Yolo,
                    None,
                    None,
                ),
            )
            .await
            .unwrap();

        let exposed = session.config_options().await.unwrap();
        assert!(exposed.iter().any(|o| o["id"] == "thought_level"));
        assert!(
            !exposed.iter().any(|o| o["id"] == "mode"),
            "owned permission mode option should not be duplicated externally: {exposed:?}"
        );

        assert_eq!(run_matrix(&session, &mut events, "yolo-matrix", 0).await, "auto:auto");

        session.set_approval_mode(ApprovalMode::AutoEdit).await.unwrap();
        // Only `execute` prompts; `read` and inferred `edit` auto-allow.
        assert_eq!(
            run_matrix(&session, &mut events, "auto-edit-matrix", 1).await,
            "accept-edits:auto,accept-edits"
        );

        session.set_approval_mode(ApprovalMode::Ask).await.unwrap();
        // `read` and inferred `search` auto-allow; `edit` and `execute` prompt.
        assert_eq!(
            run_matrix(&session, &mut events, "ask-matrix", 2).await,
            "default:auto,accept-edits,default"
        );

        session.set_approval_mode(ApprovalMode::Plan).await.unwrap();
        // `read` and inferred `think` auto-allow; `edit` and `execute` auto-deny with 0 prompts.
        assert_eq!(
            run_matrix(&session, &mut events, "plan-matrix", 0).await,
            "plan:auto,accept-edits,default,plan"
        );

        session.close().await.unwrap();

        // 2. OpenCode-like flavor (`build`/`plan`): starts in Yolo already on `build` (no redundant RPC),
        // switches to `plan`, then restores `build` on Yolo.
        let oc_cfg = ProviderConfig {
            driver: DriverKind::Acp,
            command: vec![
                "python3".into(),
                "-u".into(),
                "-c".into(),
                script.into(),
                "opencode".into(),
            ],
            env: BTreeMap::new(),
            model: None,
            description: None,
            enabled: Some(true),
        };
        let (oc_session, mut oc_events) = AcpDriver
            .start_session(
                &oc_cfg,
                SessionStartOptions::new(
                    "opencode".into(),
                    std::env::temp_dir(),
                    ApprovalMode::Yolo,
                    None,
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(run_matrix(&oc_session, &mut oc_events, "yolo-matrix", 0).await, "build:");
        // Ask <-> Yolo stays on `build` via local fast path (no redundant RPC).
        assert!(oc_session.set_local_approval(ApprovalMode::Ask));
        assert_eq!(run_matrix(&oc_session, &mut oc_events, "ask-matrix", 2).await, "build:");
        // Plan requires native mode switch.
        assert!(!oc_session.set_local_approval(ApprovalMode::Plan));
        oc_session.set_approval_mode(ApprovalMode::Plan).await.unwrap();
        assert_eq!(run_matrix(&oc_session, &mut oc_events, "plan-matrix", 0).await, "plan:plan");
        oc_session.set_approval_mode(ApprovalMode::Yolo).await.unwrap();
        assert_eq!(run_matrix(&oc_session, &mut oc_events, "yolo-matrix", 0).await, "build:plan,build");
        oc_session.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn acp_session_mode_forwarding_and_rejection_fallback() {
    // Agent exposes only `modes` (no `mode` configOption) and rejects `yolo` via JSON-RPC error
    // (mirroring older CLI builds that reject `yolo` while supporting `plan` / `default`).
    let script = r#"
import json, sys
current = "default"
set_mode_calls = []

def emit(v):
    print(json.dumps(v), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    mid, method, params = m.get("id"), m.get("method"), m.get("params") or {}
    if method == "initialize":
        emit({"id": mid, "result": {"protocolVersion": 1}})
    elif method == "session/new":
        emit({"id": mid, "result": {
            "sessionId": "modes-only-1",
            "modes": {
                "currentModeId": current,
                "availableModes": [
                    {"id": "default", "name": "Default"},
                    {"id": "auto_edit", "name": "Auto Edit"},
                    {"id": "yolo", "name": "Yolo"},
                    {"id": "plan", "name": "Plan"},
                ]
            }
        }})
    elif method == "session/set_mode":
        target = params["modeId"]
        set_mode_calls.append(target)
        if target == "yolo":
            emit({"id": mid, "error": {"code": -32602, "message": "yolo mode disabled by CLI"}})
        else:
            current = target
            emit({"id": mid, "result": {}})
    elif method == "session/prompt":
        prompt_id = mid
        emit({"method": "session/update", "params": {
            "sessionId": "modes-only-1",
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"{current}:{','.join(set_mode_calls)}"}}
        }})
        emit({
            "id": "perm-1",
            "method": "session/request_permission",
            "params": {
                "toolCall": {"kind": "execute", "title": "Run shell"},
                "options": [
                    {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "no", "name": "Deny", "kind": "reject_once"},
                ],
            },
        })
    elif mid == "perm-1":
        expected = "no" if current == "plan" else "yes"
        assert m["result"]["outcome"]["optionId"] == expected, (m, expected, current)
        emit({"id": prompt_id, "result": {"stopReason": "end_turn"}})
"#;

    let cfg = ProviderConfig {
        driver: DriverKind::Acp,
        command: vec!["python3".into(), "-u".into(), "-c".into(), script.into()],
        env: BTreeMap::new(),
        model: None,
        description: None,
        enabled: Some(true),
    };

    tokio::time::timeout(Duration::from_secs(15), async {
        // Startup in Yolo tries `session/set_mode("yolo")`, handles rejection cleanly, and still auto-allows via client policy.
        let (session, mut events) = AcpDriver
            .start_session(
                &cfg,
                SessionStartOptions::new(
                    "modes-only".into(),
                    std::env::temp_dir(),
                    ApprovalMode::Yolo,
                    None,
                    None,
                ),
            )
            .await
            .unwrap();

        // Calling config_options must NOT retry the rejected `yolo` mode write.
        let _ = session.config_options().await.unwrap();
        assert_eq!(prompt_report(&*session, &mut events).await, "default:yolo");

        // Switching to AutoEdit and Plan succeeds via `session/set_mode`.
        session.set_approval_mode(ApprovalMode::AutoEdit).await.unwrap();
        session.set_approval_mode(ApprovalMode::Plan).await.unwrap();
        assert_eq!(
            prompt_report(&*session, &mut events).await,
            "plan:yolo,auto_edit,plan"
        );
        session.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn claude_client_boundary_allows_read_only_in_ask_and_plan_and_edits_in_auto_edit() {
    let script = r#"
import json, sys

def emit(v):
    print(json.dumps(v), flush=True)

pending = []
def ask_next():
    if not pending:
        emit({"type": "result", "is_error": False})
        return
    req_id, tool_name, expected = pending[0]
    emit({
        "type": "control_request",
        "request_id": req_id,
        "request": {"subtype": "can_use_tool", "tool_name": tool_name, "input": {"x": 1}},
    })

for line in sys.stdin:
    m = json.loads(line)
    if m.get("type") == "control_request":
        emit({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": {}}})
    elif m.get("type") == "user":
        tag = m["message"]["content"]
        if tag == "ask":
            pending = [("r1", "Read", "allow"), ("r2", "Bash", "allow")]
        elif tag == "auto-edit":
            pending = [("r3", "Edit", "allow"), ("r4", "Bash", "allow")]
        elif tag == "plan":
            pending = [("r5", "Grep", "allow"), ("r6", "Edit", "deny"), ("r7", "Bash", "deny")]
        ask_next()
    elif m.get("type") == "control_response":
        req_id, _, expected = pending.pop(0)
        assert m["response"]["request_id"] == req_id
        assert m["response"]["response"]["behavior"] == expected, (req_id, m, expected)
        ask_next()
"#;

    let cfg = ProviderConfig {
        driver: DriverKind::ClaudeStreamJson,
        command: vec!["python3".into(), "-u".into(), "-c".into(), script.into()],
        env: BTreeMap::new(),
        model: None,
        description: None,
        enabled: Some(true),
    };

    tokio::time::timeout(Duration::from_secs(15), async {
        let (session, mut events) = ClaudeDriver
            .start_session(
                &cfg,
                SessionStartOptions::new(
                    "claude".into(),
                    std::env::temp_dir(),
                    ApprovalMode::Ask,
                    None,
                    None,
                ),
            )
            .await
            .unwrap();

        for (mode, tag, expected_prompts) in [
            (ApprovalMode::Ask, "ask", 1usize),
            (ApprovalMode::AutoEdit, "auto-edit", 1usize),
            (ApprovalMode::Plan, "plan", 0usize),
        ] {
            session.set_approval_mode(mode).await.unwrap();
            session.send_prompt(tag).await.unwrap();
            let mut prompted = 0usize;
            loop {
                match events.recv().await.unwrap() {
                    RuntimeEvent::ApprovalRequested(req) => {
                        prompted += 1;
                        session
                            .respond_approval(
                                &req.request_id,
                                ApprovalDecision::AllowOnce { option_id: None },
                            )
                            .await
                            .unwrap();
                    }
                    RuntimeEvent::TurnCompleted { .. } => break,
                    _ => {}
                }
            }
            assert_eq!(prompted, expected_prompts, "mode {mode}");
        }
        session.close().await.unwrap();
    })
    .await
    .unwrap();
}
