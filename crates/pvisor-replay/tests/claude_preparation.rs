use proptest::prelude::*;
use pvisor_replay::api::{
    AgentKind, AgentStatus, PlaybackRequest, ReplayErrorKind, ReplayMode, ReplayPhase,
    ReplayRequest,
};
use serde_json::{Value, json};
use std::{fs, path::Path};

#[cfg(unix)]
use pvisor_replay::api::ReplayQuality;
#[cfg(unix)]
use std::{
    ffi::OsString,
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    thread::JoinHandle,
    time::Duration,
};

#[cfg(unix)]
struct EnvGuard {
    previous: Vec<(&'static str, Option<OsString>)>,
}

#[cfg(unix)]
impl EnvGuard {
    fn set(values: &[(&'static str, String)]) -> Self {
        let previous = values
            .iter()
            .map(|(key, _)| (*key, std::env::var_os(key)))
            .collect();
        unsafe {
            for (key, value) in values {
                std::env::set_var(key, value);
            }
        }
        Self { previous }
    }
}

#[cfg(unix)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        unsafe {
            for (key, value) in self.previous.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[cfg(unix)]
fn mock_openai_upstream(requests: usize) -> (String, Receiver<Vec<u8>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while request.len() < body_start + length {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                sender
                    .send(request[body_start..body_start + length].to_vec())
                    .unwrap();
                break;
            }
            let response_body = br#"{"id":"chat-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                response_body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.write_all(response_body).unwrap();
        }
    });
    (format!("http://{address}"), receiver, handle)
}

fn request(root: &Path, after_step: usize) -> PlaybackRequest {
    PlaybackRequest {
        agent: AgentKind::ClaudeCode,
        trajectory: root.join("source.jsonl"),
        after_step,
        workspace: root.join("workspace"),
        state_dir: root.join("state"),
        output_dir: root.join("output"),
        agent_entrypoint: None,
        agent_runtime: None,
        disallowed_tools: vec![],
        trajectory_assets: None,
        session_id: Some("router-session".into()),
        max_steps: None,
        mode: ReplayMode::PrepareOnly,
        allow_stale_observations: false,
        run_id: Some("claude-contract".into()),
        disable_thinking: false,
        boundary_user_prompt: None,
    }
}

fn event(kind: &str, uuid: &str, parent: Value, message: Value) -> Value {
    json!({
        "type": kind, "uuid": uuid, "parentUuid": parent, "message": message,
        "sessionId": "native-session", "version": "2.1.220"
    })
}

fn events(
    fragments: usize,
    calls: usize,
    streamed: bool,
    payload: &str,
    error: bool,
) -> Vec<Value> {
    let mut events = vec![event(
        "user",
        "root",
        Value::Null,
        json!({"role": "user", "content": "task"}),
    )];
    let mut parent = "root".to_owned();
    for fragment in 0..fragments {
        let assistant = format!("assistant-{fragment}");
        let result = format!("result-{fragment}");
        let mut content = vec![
            json!({"type": "text", "text": payload}),
            json!({"type": "thinking", "thinking": payload}),
        ];
        let mut results = Vec::new();
        for call in 0..calls {
            let id = format!("call-{fragment}-{call}");
            content.push(json!({
                "type": "tool_use", "id": id, "name": "Bash",
                "input": {"command": "touch must-not-run", "retained": payload}
            }));
            let mut block = json!({"type": "tool_result", "tool_use_id": id, "content": payload});
            if error {
                block["is_error"] = json!(true);
            }
            results.push(block);
        }
        let message_id = if streamed {
            "stream".into()
        } else {
            format!("message-{fragment}")
        };
        let stop = if streamed && fragment + 1 < fragments {
            Value::Null
        } else {
            json!("tool_use")
        };
        events.push(event(
            "assistant",
            &assistant,
            json!(parent),
            json!({
                "id": message_id, "role": "assistant", "stop_reason": stop, "content": content
            }),
        ));
        let mut result_event = event(
            "user",
            &result,
            json!(assistant),
            json!({"role": "user", "content": results}),
        );
        result_event["sourceToolAssistantUUID"] = json!(assistant);
        result_event["toolUseResult"] = json!({"summary": "must be removed"});
        events.push(result_event);
        parent = result;
    }
    events.push(event(
        "assistant",
        "next",
        json!(parent),
        json!({
            "id": "next-message", "role": "assistant", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "next"}]
        }),
    ));
    events
}

fn stale_tool_events(tool: &str, arguments: Value, observation: Value) -> Vec<Value> {
    let mut result = event(
        "user",
        "result-stale",
        json!("assistant-stale"),
        json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call-stale",
                "content": observation,
            }],
        }),
    );
    result["sourceToolAssistantUUID"] = json!("assistant-stale");
    vec![
        event(
            "user",
            "root",
            Value::Null,
            json!({"role": "user", "content": "task"}),
        ),
        event(
            "assistant",
            "assistant-stale",
            json!("root"),
            json!({
                "id": "message-stale",
                "role": "assistant",
                "stop_reason": "tool_use",
                "content": [{
                    "type": "tool_use",
                    "id": "call-stale",
                    "name": tool,
                    "input": arguments,
                }],
            }),
        ),
        result,
        event(
            "assistant",
            "next",
            json!("result-stale"),
            json!({
                "id": "next-message",
                "role": "assistant",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "next"}],
            }),
        ),
    ]
}

#[cfg(unix)]
fn fake_claude_bridge_entrypoint(root: &Path) -> PathBuf {
    let script = root.join("fake-claude-bridge.py");
    fs::write(
        &script,
        r#"#!/usr/bin/env python3
import glob, http.client, json, os, sys, urllib.parse, uuid

args = sys.argv[1:]
if "--version" in args:
    print("2.1.299 (Claude Code)")
    raise SystemExit(0)

session = None
for index, arg in enumerate(args):
    if arg == "--resume" and index + 1 < len(args):
        session = args[index + 1]
if session is None:
    raise SystemExit("missing --resume session")

nonce = sys.stdin.read().strip()
config = os.environ["CLAUDE_CONFIG_DIR"]
paths = glob.glob(os.path.join(config, "projects", "*", session + ".jsonl"))
if len(paths) != 1:
    raise SystemExit("session file not found")
path = paths[0]
events = [json.loads(line) for line in open(path, encoding="utf-8") if line.strip()]
prompt_index = next(i for i, event in enumerate(events) if event.get("pvisorBoundaryPrompt"))
prompt_event = events[prompt_index]
boundary = events[prompt_index - 1]
root_event = next(event for event in events[:prompt_index] if event.get("type") == "user")
assistant_event = next(
    event
    for event in events[:prompt_index]
    if event.get("type") == "assistant"
    and any(block.get("type") == "tool_use" for block in event["message"]["content"])
)
prompt = prompt_event["message"]["content"]
messages = [
    {"role": "user", "content": root_event["message"]["content"]},
    {"role": "assistant", "content": assistant_event["message"]["content"]},
    {
        "role": "user",
        "content": boundary["message"]["content"] + [{"type": "text", "text": prompt}],
    },
    {"role": "assistant", "content": "No response requested."},
    {"role": "user", "content": nonce},
]
base = urllib.parse.urlsplit(os.environ["ANTHROPIC_BASE_URL"])
rounds = int(os.environ.get("FAKE_CLAUDE_REQUESTS", "1"))
for round_index in range(rounds):
    payload_messages = messages
    if round_index > 0:
        payload_messages = messages + [
            {"role": "assistant", "content": "first answer"},
            {"role": "user", "content": "follow-up"},
        ]
    headers = {
        "content-type": "application/json",
        "x-api-key": os.environ.get("ANTHROPIC_API_KEY", ""),
        "authorization": "Bearer " + os.environ.get("ANTHROPIC_AUTH_TOKEN", ""),
    }
    payload = {
        "model": os.environ.get("ANTHROPIC_MODEL", "test-model"),
        "max_tokens": 64,
        "messages": payload_messages,
        "stream": False,
    }
    connection = http.client.HTTPConnection(base.hostname, base.port, timeout=10)
    try:
        connection.request("POST", "/v1/messages", json.dumps(payload), headers)
        response = connection.getresponse()
        response.read()
    except Exception as error:
        sys.stderr.write(str(error))
    finally:
        connection.close()

sid = boundary.get("sessionId")
no_response_uuid = str(uuid.uuid4())
nonce_uuid = str(uuid.uuid4())
real_uuid = str(uuid.uuid4())
appended = [
    {"type": "queue-operation", "operation": "enqueue", "sessionId": sid, "content": nonce},
    {"type": "queue-operation", "operation": "dequeue", "sessionId": sid},
    {
        "type": "assistant",
        "uuid": no_response_uuid,
        "parentUuid": prompt_event["uuid"],
        "message": {
            "id": "no-response-message",
            "role": "assistant",
            "content": "No response requested.",
        },
    },
    {
        "type": "user",
        "uuid": nonce_uuid,
        "parentUuid": no_response_uuid,
        "message": {"role": "user", "content": nonce},
    },
    {
        "type": "assistant",
        "uuid": real_uuid,
        "parentUuid": nonce_uuid,
        "isSidechain": False,
        "message": {
            "id": "real-message",
            "type": "message",
            "role": "assistant",
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "done"}],
        },
    },
    {"type": "last-prompt", "lastPrompt": nonce, "leafUuid": real_uuid, "sessionId": sid},
]
with open(path, "a", encoding="utf-8") as stream:
    for event in appended:
        stream.write(json.dumps(event) + "\n")
raise SystemExit(0)
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();

    let path = root.join("fake-claude-bridge");
    fs::write(
        &path,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           echo \"2.1.299 (Claude Code)\"\n\
           exit 0\n\
         fi\n\
         exec python3 \"$(dirname \"$0\")/fake-claude-bridge.py\" \"$@\"\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

#[cfg(unix)]
fn fake_claude_entrypoint(root: &Path) -> PathBuf {
    let path = root.join("fake-claude");
    fs::write(
        &path,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"2.1.220 (Claude Code)\"; fi\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

fn write_source(request: &PlaybackRequest, events: &[Value]) -> String {
    let raw = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&request.trajectory, &raw).unwrap();
    raw
}

fn assert_prefix(events: &[Value], selected: usize, retained_fragments: usize, calls: usize) {
    let root = tempfile::tempdir().unwrap();
    let request = request(root.path(), selected);
    fs::create_dir(&request.workspace).unwrap();
    let raw = write_source(&request, events);
    let report = request.clone().execute().unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.result.phase, ReplayPhase::Prepared);
    assert_eq!(report.result.agent_status, AgentStatus::NotStarted);
    assert_eq!(report.result.replayed_tool_calls, 0);
    assert_eq!(
        report.result.metadata["native_session_id"],
        "native-session"
    );
    let output = request.output_dir.join("claude-contract");
    let prepared = fs::read_to_string(output.join("native/prepared-prefix.jsonl")).unwrap();
    let actual = prepared
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let mut expected = events[..1 + 2 * retained_fragments].to_vec();
    for event in &mut expected {
        event.as_object_mut().unwrap().remove("toolUseResult");
    }
    assert_eq!(actual, expected);
    let manifest: Value =
        serde_json::from_slice(&fs::read(output.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["boundary"]["prefix_model_turns"], selected);
    let batches = manifest["batches"].as_array().unwrap();
    assert_eq!(batches.len(), selected);
    let ids = batches
        .iter()
        .flat_map(|batch| batch["tool_calls"].as_array().unwrap())
        .map(|call| call["call_id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let expected_ids = (0..retained_fragments)
        .flat_map(|fragment| (0..calls).map(move |call| format!("call-{fragment}-{call}")))
        .collect::<Vec<_>>();
    assert_eq!(ids, expected_ids);
    assert_eq!(fs::read_to_string(&request.trajectory).unwrap(), raw);
    assert_eq!(fs::read_dir(&request.workspace).unwrap().count(), 0);
}

#[rstest::rstest]
#[case::single(1, 1, false, 1, false)]
#[case::streamed(3, 2, true, 1, false)]
#[case::independent_prefix(3, 2, false, 2, false)]
#[case::error_results(2, 2, true, 1, true)]
fn preparation_preserves_streamed_batches_and_native_owners(
    #[case] fragments: usize,
    #[case] calls: usize,
    #[case] streamed: bool,
    #[case] selected: usize,
    #[case] error: bool,
) {
    let source = events(fragments, calls, streamed, "内容\n\"quoted\"\0", error);
    assert_prefix(
        &source,
        selected,
        if streamed { fragments } else { selected },
        calls,
    );
}

#[rstest::rstest]
fn completed_response_does_not_merge_a_later_fragment_with_the_same_message_id() {
    let mut source = events(2, 1, true, "content", false);
    source[1]["message"]["stop_reason"] = json!("tool_use");
    assert_prefix(&source, 1, 1, 1);
}

proptest! {
    #[test]
    fn generated_preparation_preserves_exact_prefix_and_executes_no_tools(
        fragments in 1usize..4,
        calls in 1usize..4,
        streamed in any::<bool>(),
        selection in 0usize..3,
        error in any::<bool>(),
        payload in prop::collection::vec(any::<char>(), 0..33),
    ) {
        let payload: String = payload.into_iter().collect();
        let selected = if streamed { 1 } else { 1 + selection % fragments };
        let retained = if streamed { fragments } else { selected };
        assert_prefix(&events(fragments, calls, streamed, &payload, error), selected, retained, calls);
    }
}

#[rstest::rstest]
#[case::missing_session("missing-session", ReplayErrorKind::Trajectory)]
#[case::mixed_sessions("mixed-sessions", ReplayErrorKind::Trajectory)]
#[case::version_drift("version", ReplayErrorKind::UnsupportedVersion)]
#[case::missing_result("missing-result", ReplayErrorKind::Trajectory)]
#[case::result_owner("result-owner", ReplayErrorKind::Trajectory)]
#[case::duplicate_tool("duplicate-tool", ReplayErrorKind::Trajectory)]
#[case::duplicate_result("duplicate-result", ReplayErrorKind::Trajectory)]
#[case::dangling_parent("dangling-parent", ReplayErrorKind::Trajectory)]
#[case::cycle("cycle", ReplayErrorKind::Trajectory)]
#[case::no_active_result("no-active-result", ReplayErrorKind::Trajectory)]
fn invalid_trajectories_publish_nothing_and_allow_explicit_repair(
    #[case] fault: &str,
    #[case] kind: ReplayErrorKind,
) {
    let root = tempfile::tempdir().unwrap();
    let request = request(root.path(), 1);
    fs::create_dir(&request.workspace).unwrap();
    let valid = events(2, 1, true, "recorded", false);
    let mut invalid = valid.clone();
    match fault {
        "missing-session" => {
            for event in &mut invalid {
                event.as_object_mut().unwrap().remove("sessionId");
            }
        }
        "mixed-sessions" => invalid[2]["sessionId"] = json!("another-session"),
        "version" => invalid[2]["version"] = json!("2.1.153"),
        "missing-result" => invalid[2]["message"]["content"] = json!([]),
        "result-owner" => invalid[2]["sourceToolAssistantUUID"] = json!("another-owner"),
        "duplicate-tool" => invalid[3]["message"]["content"][2]["id"] = json!("call-0-0"),
        "duplicate-result" => {
            let block = invalid[2]["message"]["content"][0].clone();
            invalid[2]["message"]["content"]
                .as_array_mut()
                .unwrap()
                .push(block);
        }
        "dangling-parent" => invalid[5]["parentUuid"] = json!("missing"),
        "cycle" => invalid[5]["parentUuid"] = json!("next"),
        "no-active-result" => {
            invalid[3]["parentUuid"] = json!("assistant-0");
            invalid[5]["parentUuid"] = json!("assistant-1");
        }
        _ => unreachable!(),
    }
    let raw = write_source(&request, &invalid);
    let error = request.clone().execute().unwrap_err();
    assert_eq!(error.kind, kind);
    assert!(!request.state_dir.exists());
    assert!(!request.output_dir.exists());
    assert_eq!(fs::read_to_string(&request.trajectory).unwrap(), raw);
    assert_eq!(fs::read_dir(&request.workspace).unwrap().count(), 0);
    write_source(&request, &valid);
    assert_eq!(
        request.execute().unwrap().result.phase,
        ReplayPhase::Prepared
    );
}

#[rstest::rstest]
#[case::web_fetch(
    "WebFetch",
    json!({"url": "https://example.com", "prompt": "summarize"}),
    json!("fetched content")
)]
#[case::web_search(
    "WebSearch",
    json!({"query": "pvisor replay"}),
    json!("search results")
)]
#[case::task_stop("TaskStop", json!({"task_id": "task-1"}), json!("task stopped"))]
fn stale_tools_prepare_without_execution(
    #[case] tool: &str,
    #[case] arguments: Value,
    #[case] observation: Value,
) {
    let root = tempfile::tempdir().unwrap();
    let mut request = request(root.path(), 1);
    request.allow_stale_observations = true;
    fs::create_dir(&request.workspace).unwrap();
    write_source(
        &request,
        &stale_tool_events(tool, arguments, observation.clone()),
    );

    let report = request.clone().execute().unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.result.phase, ReplayPhase::Prepared);
    assert_eq!(report.result.replayed_tool_calls, 0);
    assert_eq!(report.result.agent_status, AgentStatus::NotStarted);

    let prepared = fs::read_to_string(
        request
            .output_dir
            .join("claude-contract")
            .join("native/prepared-prefix.jsonl"),
    )
    .unwrap();
    assert!(prepared.contains(&observation.to_string()));
    assert_eq!(fs::read_dir(&request.workspace).unwrap().count(), 0);
}

#[cfg(unix)]
#[rstest::rstest]
#[case::web_fetch(
    "WebFetch",
    json!({"url": "https://example.com", "prompt": "summarize"}),
    json!("fetched content"),
    "stale_source_observation"
)]
#[case::web_search(
    "WebSearch",
    json!({"query": "pvisor replay"}),
    json!("search results"),
    "stale_source_observation"
)]
#[case::task_stop(
    "TaskStop",
    json!({"task_id": "task-1"}),
    json!("task stopped"),
    "stale_task_state"
)]
fn stale_tools_are_marked_in_comparison_and_journal(
    #[case] tool: &str,
    #[case] arguments: Value,
    #[case] observation: Value,
    #[case] reason: &str,
) {
    let root = tempfile::tempdir().unwrap();
    let mut request = request(root.path(), 1);
    request.mode = ReplayMode::ReplayOnly;
    request.allow_stale_observations = true;
    request.agent_entrypoint = Some(fake_claude_entrypoint(root.path()));
    fs::create_dir(&request.workspace).unwrap();
    write_source(&request, &stale_tool_events(tool, arguments, observation));

    let report = request.clone().execute().unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.result.phase, ReplayPhase::Replayed);
    assert_eq!(report.result.quality, ReplayQuality::Degraded);

    let run_dir = request.output_dir.join("claude-contract");
    let comparison: Value =
        serde_json::from_slice(&fs::read(run_dir.join("observation-comparison.json")).unwrap())
            .unwrap();
    assert_eq!(comparison[0]["stale"], json!(true));
    assert_eq!(comparison[0]["degradation_reason"], json!(reason));
    assert_eq!(comparison[0]["exact"], json!(false));

    let journal = fs::read_to_string(run_dir.join("replay-events.jsonl")).unwrap();
    assert!(journal.contains("\"stale\":true"));
    assert!(journal.contains(reason));
}

#[rstest::rstest]
#[case::version_2_1_119("2.1.119")]
#[case::version_2_1_154("2.1.154")]
#[case::version_2_1_201("2.1.201")]
#[case::version_2_1_220("2.1.220")]
#[case::version_2_1_299("2.1.299")]
fn supported_claude_versions_prepare(#[case] version: &str) {
    let root = tempfile::tempdir().unwrap();
    let request = request(root.path(), 1);
    fs::create_dir(&request.workspace).unwrap();
    let mut events = events(1, 1, false, "payload", false);
    for event in &mut events {
        event["version"] = json!(version);
    }
    write_source(&request, &events);

    let report = request.execute().unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.result.phase, ReplayPhase::Prepared);
}

#[cfg(unix)]
#[test]
fn boundary_prompt_is_persisted_and_injected() {
    let root = tempfile::tempdir().unwrap();
    let prompt = "Diagnostic hint: check the service before editing.";
    let (upstream, upstream_rx, upstream_handle) = mock_openai_upstream(2);
    let _environment = EnvGuard::set(&[
        ("OPENAI_BASE_URL", upstream),
        ("OPENAI_API_KEY", "test".into()),
        ("MODEL_NAME", "test-model".into()),
        ("SANDBOX_PLAYBACK_BRIDGE_RETRY_DELAYS_SECONDS", "0".into()),
        ("FAKE_CLAUDE_REQUESTS", "2".into()),
    ]);
    let mut request = request(root.path(), 1);
    request.mode = ReplayMode::ReplayAndContinue;
    request.allow_stale_observations = true;
    request.boundary_user_prompt = Some(prompt.into());
    request.agent_entrypoint = Some(fake_claude_bridge_entrypoint(root.path()));
    request.max_steps = Some(2);
    fs::create_dir(&request.workspace).unwrap();
    write_source(
        &request,
        &stale_tool_events("TodoWrite", json!({"todos": []}), json!("Todos updated.")),
    );

    let report = request.clone().execute().unwrap();
    assert_eq!(
        report.result.phase,
        ReplayPhase::Continued,
        "{:?}",
        report.result.failure
    );
    assert_eq!(report.result.quality, ReplayQuality::Degraded);
    assert_eq!(
        report.result.metadata["boundary_user_prompt"]["injected"],
        true
    );
    assert_eq!(
        report.result.metadata["boundary_user_prompt"]["injection_count"],
        1
    );
    assert_eq!(report.result.metadata["validated_model_requests"], 2);

    let run_dir = request.output_dir.join("claude-contract");
    let reconstructed =
        fs::read_to_string(run_dir.join("native/reconstructed-prefix.jsonl")).unwrap();
    assert!(!reconstructed.contains("pvisorBoundaryPrompt"));
    assert!(!reconstructed.contains(prompt));
    let continued = fs::read_to_string(run_dir.join("native/continued-session.jsonl")).unwrap();
    assert_eq!(continued.matches("pvisorBoundaryPrompt").count(), 1);
    assert_eq!(continued.matches(prompt).count(), 1);

    let project_key: String = request
        .workspace
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let native_path = request
        .state_dir
        .join("claude-contract/claude-config/projects")
        .join(project_key)
        .join("native-session.jsonl");
    let native = fs::read_to_string(native_path).unwrap();
    assert_eq!(native.matches("pvisorBoundaryPrompt").count(), 1);
    assert!(native.contains(prompt));

    let comparison: Value =
        serde_json::from_slice(&fs::read(run_dir.join("next-action-comparison.json")).unwrap())
            .unwrap();
    assert_eq!(
        comparison["input_condition"],
        "boundary_user_prompt_appended"
    );

    let assert_prompt_after_boundary = |upstream_body: &[u8],
                                        expected_boundary: Option<usize>|
     -> usize {
        let upstream_request: Value = serde_json::from_slice(upstream_body).unwrap();
        let messages = upstream_request["messages"].as_array().unwrap();
        let prompt_indexes: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                (message.get("role").and_then(Value::as_str) == Some("user")
                    && message.get("content").and_then(Value::as_str) == Some(prompt))
                .then_some(index)
            })
            .collect();
        assert_eq!(prompt_indexes.len(), 1, "{upstream_request}");
        let boundary_index = match expected_boundary {
            Some(index) => {
                assert_eq!(
                    messages[index].get("role").and_then(Value::as_str),
                    Some("tool"),
                    "{upstream_request}"
                );
                index
            }
            None => messages
                .iter()
                .rposition(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
                .expect("boundary tool message"),
        };
        assert_eq!(
            prompt_indexes[0],
            boundary_index + 1,
            "boundary prompt must directly follow the boundary observation"
        );
        boundary_index
    };
    let first = upstream_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let boundary_index = assert_prompt_after_boundary(&first, None);
    let second = upstream_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        assert_prompt_after_boundary(&second, Some(boundary_index)),
        boundary_index,
        "continuation must keep the boundary at the same prefix position"
    );
    upstream_handle.join().unwrap();
    let second_request: Value = serde_json::from_slice(&second).unwrap();
    assert!(
        second_request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message.get("content").and_then(Value::as_str) == Some("first answer")),
        "{second_request}"
    );
}

#[test]
fn previous_boundary_prompt_in_replay_prefix_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let request = request(root.path(), 1);
    fs::create_dir(&request.workspace).unwrap();
    let mut events = events(1, 1, false, "payload", false);
    let mut prompt = event(
        "user",
        "old-boundary-prompt",
        json!("root"),
        json!({"role": "user", "content": "previous hint"}),
    );
    prompt["pvisorBoundaryPrompt"] = json!(true);
    events[1]["parentUuid"] = json!("old-boundary-prompt");
    events.insert(1, prompt);
    write_source(&request, &events);

    let error = request.execute().unwrap_err();
    assert_eq!(error.kind, ReplayErrorKind::UnsupportedVersion);
    assert!(
        error
            .to_string()
            .contains("previous pvisor boundary prompt")
    );
}

#[test]
fn off_chain_or_post_boundary_prompt_markers_do_not_block_preparation() {
    for sidechain in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let request = request(root.path(), 1);
        fs::create_dir(&request.workspace).unwrap();
        let mut events = events(1, 1, false, "payload", false);
        let mut prompt = event(
            "user",
            if sidechain {
                "off-chain-prompt"
            } else {
                "post-boundary-prompt"
            },
            json!("root"),
            json!({"role": "user", "content": "previous hint"}),
        );
        prompt["pvisorBoundaryPrompt"] = json!(true);
        if sidechain {
            prompt["isSidechain"] = json!(true);
            events.insert(1, prompt);
        } else {
            events.insert(3, prompt);
        }
        write_source(&request, &events);

        let report = request.execute().unwrap();
        assert_eq!(report.exit_code, 0);
        assert_eq!(report.result.phase, ReplayPhase::Prepared);
    }
}

#[test]
fn off_active_chain_main_event_marker_before_boundary_is_allowed() {
    let root = tempfile::tempdir().unwrap();
    let request = request(root.path(), 1);
    fs::create_dir(&request.workspace).unwrap();
    let mut events = events(1, 1, false, "payload", false);
    let mut prompt = event(
        "user",
        "branch-prompt",
        json!("root"),
        json!({"role": "user", "content": "branch hint"}),
    );
    prompt["pvisorBoundaryPrompt"] = json!(true);
    events.insert(1, prompt);
    write_source(&request, &events);

    let report = request.execute().unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.result.phase, ReplayPhase::Prepared);
}

#[test]
fn mixed_supported_claude_versions_prepare() {
    let root = tempfile::tempdir().unwrap();
    let request = request(root.path(), 1);
    fs::create_dir(&request.workspace).unwrap();
    let mut events = events(1, 1, false, "payload", false);
    for (index, event) in events.iter_mut().enumerate() {
        event["version"] = json!(if index % 2 == 0 { "2.1.201" } else { "2.1.220" });
    }
    write_source(&request, &events);

    let report = request.execute().unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.result.phase, ReplayPhase::Prepared);
}
