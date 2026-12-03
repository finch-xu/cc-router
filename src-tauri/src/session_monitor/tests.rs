use super::*;
use serde_json::json;

#[test]
fn hooks_keep_metadata_without_recording_content() {
    let event = Event::from_payload(
        Client::Claude,
        &json!({
            "session_id":"session-a", "hook_event_name":"PostToolUseFailure",
            "cwd":"/repo", "tool_name":"Bash", "tool_input":{"command":"sensitive"},
            "tool_response":"sensitive", "error":"Exit code 1\nsensitive", "duration_ms":84
        }),
        15,
    )
    .unwrap();
    let output = serde_json::to_string(&event).unwrap();
    assert!(!output.contains("sensitive"));
    assert_eq!(event.activity.kind, "tool_failed");
    assert_eq!(event.activity.duration_ms, Some(84));
}

#[test]
fn contexts_and_states_are_isolated_by_client_and_session() {
    let mut store = Store::default();
    for (client, id, event, at) in [
        (Client::Claude, "same", "UserPromptSubmit", 10),
        (Client::Claude, "same", "PreCompact", 20),
        (Client::Claude, "same", "PostCompact", 25),
        (Client::Codex, "same", "Interrupt", 30),
    ] {
        store.apply(
            Event::from_payload(
                client,
                &json!({
                    "session_id": id, "turn_id":"turn", "hook_event_name":event, "trigger":"auto"
                }),
                at,
            )
            .unwrap(),
        );
    }
    let sessions = store.snapshot(31);
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].status, "interrupted");
    assert_eq!(sessions[1].status, "running");
    assert_eq!(sessions[1].activities[0].kind, "compact_finished");
    assert!(sessions[1].context.is_none());
}

#[test]
fn compaction_waits_for_a_new_context_snapshot() {
    let mut store = Store::default();
    let hook = |name, at| {
        Event::from_payload(
            Client::Claude,
            &json!({
                "session_id": "test", "hook_event_name": name, "trigger": "manual"
            }),
            at,
        )
        .unwrap()
    };
    let status = |used: u64, at| {
        Event::from_payload(Client::Claude, &json!({
        "session_id": "test", "model": {"id": "sonnet"},
        "context_window": {"context_window_size": 200, "total_input_tokens": used, "used_percentage": used / 2}
    }), at).unwrap()
    };
    store.apply(hook("UserPromptSubmit", 10));
    store.apply(status(150, 12));
    store.apply(hook("PreCompact", 20));
    store.apply(hook("PostCompact", 25));
    store.apply(status(150, 13));
    assert!(store.snapshot(26)[0].context.is_none());
    store.apply(status(40, 27));
    let session = &store.snapshot(28)[0];
    assert_eq!(session.context.as_ref().unwrap().percent, 20.0);
    assert_eq!(session.activities[0].context_before, Some(75.0));
    assert_eq!(session.activities[0].context_after, Some(20.0));
}

#[test]
fn codex_approval_is_provisional_and_retries_keep_the_turn_open() {
    let mut store = Store::default();
    let hook = |name, at, fields: Value| {
        let mut raw = json!({"session_id":"sample", "turn_id":"turn", "hook_event_name":name});
        raw.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        Event::from_payload(Client::Codex, &raw, at).unwrap()
    };
    store.apply(hook("UserPromptSubmit", 100, json!({})));
    store.apply(hook("PermissionRequest", 101, json!({"tool_name":"Bash"})));
    assert_eq!(store.snapshot(102)[0].status, "approval_requested");
    store.apply(hook(
        "PostModelRequest",
        104,
        json!({"status":"failed", "error":"private error"}),
    ));
    assert_eq!(store.snapshot(105)[0].status, "running");
    store.apply(hook("PreModelRequest", 106, json!({})));
    store.apply(hook(
        "PostModelRequest",
        108,
        json!({
            "status": "completed",
            "token_usage": {"input_tokens": 30, "output_tokens": 2, "cached_input_tokens": 15}
        }),
    ));
    store.apply(hook("Stop", 109, json!({})));
    let rows = store.snapshot(110);
    assert_eq!(rows[0].status, "idle");
    assert_eq!(rows[0].observed_usage.unwrap().requests, Some(1));
    assert_eq!(rows[0].observed_usage.unwrap().input, 30);
    assert!(!serde_json::to_string(&rows).unwrap().contains("private"));
}

#[test]
fn only_exact_local_session_keys_join_requests() {
    use crate::proxy::client_fingerprint::{ClientContext, ClientInfo, RequestEntryKind};
    let mut context = ClientContext {
        info: ClientInfo {
            tool: Some("claude-code"),
            ..Default::default()
        },
        ip: Some("::ffff:127.0.0.1".into()),
        entry_kind: RequestEntryKind::Messages,
        session_key: Some("hdr:session-a".into()),
        ..Default::default()
    };
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-claude-code-session-id", "session-a".parse().unwrap());
    assert_eq!(
        context
            .clone()
            .with_monitor_identity(&headers, &json!({}))
            .monitor_session(),
        Some((Client::Claude, "session-a".into()))
    );
    assert_eq!(
        context
            .clone()
            .with_monitor_identity(&Default::default(), &json!({}))
            .monitor_session(),
        None
    );
    context.ip = Some("192.0.2.3".into());
    assert_eq!(
        context
            .with_monitor_identity(&headers, &json!({}))
            .monitor_session(),
        None
    );
}

#[test]
fn upstream_input_respects_each_protocols_cache_counting() {
    assert_eq!(proxy_input(Some(AuthType::ApiKey), 40, 55, 5), 100);
    assert_eq!(proxy_input(Some(AuthType::ChatgptOauth), 100, 55, 5), 100);
    assert_eq!(proxy_input(Some(AuthType::GeminiApiKey), 100, 55, 0), 100);
}

#[test]
fn codex_cache_key_never_links_a_fork_to_the_parent() {
    use crate::proxy::client_fingerprint::{ClientContext, ClientInfo, RequestEntryKind};
    let context = ClientContext {
        info: ClientInfo {
            tool: Some("codex-cli"),
            ..Default::default()
        },
        ip: Some("127.0.0.1".into()),
        entry_kind: RequestEntryKind::Responses,
        ..Default::default()
    };
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("session-id", "parent".parse().unwrap());
    let body = json!({ "prompt_cache_key":"parent", "client_metadata": {
        "x-codex-turn-metadata": json!({"session_id":"fork"}).to_string()
    }});
    assert_eq!(
        context
            .clone()
            .with_monitor_identity(&headers, &body)
            .monitor_session(),
        Some((Client::Codex, "fork".into()))
    );
    assert_eq!(
        context
            .with_monitor_identity(&headers, &json!({"prompt_cache_key":"parent"}))
            .monitor_session(),
        None
    );
}

#[test]
fn subagent_events_do_not_change_the_parent_turn() {
    let mut store = Store::default();
    for (event, turn, agent, at) in [
        ("UserPromptSubmit", "parent-turn", None, 10),
        ("SubagentStart", "parent-turn", Some("child"), 20),
        ("UserPromptSubmit", "child-turn", Some("child"), 30),
        ("PermissionRequest", "child-turn", Some("child"), 32),
        ("Stop", "parent-turn", None, 40),
        ("SubagentStop", "child-turn", Some("child"), 45),
    ] {
        store.apply(Event::from_payload(Client::Codex, &json!({
            "session_id": "parent", "hook_event_name": event, "turn_id": turn, "agent_id": agent,
        }), at).unwrap());
    }
    let rows = store.snapshot(46);
    assert_eq!(rows[0].status, "idle");
    assert_eq!(rows[0].turn_started_ms, Some(10));
    assert_eq!(rows[0].turn_finished_ms, Some(40));
    assert!(!rows[0].agents[0].running);
}

#[test]
fn passive_status_updates_do_not_keep_a_lost_turn_running() {
    let mut store = Store::default();
    store.apply(
        Event::from_payload(
            Client::Claude,
            &json!({
                "session_id":"sample", "hook_event_name":"UserPromptSubmit", "prompt_id":"turn",
            }),
            10,
        )
        .unwrap(),
    );
    store.apply(
        Event::from_payload(
            Client::Claude,
            &json!({
                "session_id":"sample", "model":{"id":"sonnet"},
            }),
            STALE_MS + 20,
        )
        .unwrap(),
    );
    let rows = store.snapshot(STALE_MS + 21);
    assert_eq!(rows[0].status, "unknown");
    assert_eq!(rows[0].turn_finished_ms, Some(10));
}

#[test]
fn every_client_has_a_matching_spec() {
    let mut seen = std::collections::HashSet::new();
    for &client in Client::ALL {
        assert_eq!(client.spec().client, client);
        assert_eq!(Client::parse(client.name()), Some(client));
        assert!(seen.insert(client), "duplicate client {client:?}");
    }
}

fn inprocess(client: Client, raw: Value) -> Option<Event> {
    Event::from_payload(client, &raw, 100)
}

#[test]
fn inprocess_events_map_to_shared_kinds() {
    let cases = [
        (
            json!({"hook_event_name":"SessionStart","source":"resume"}),
            "session_started",
        ),
        (json!({"hook_event_name":"SessionEnd"}), "session_ended"),
        (
            json!({"hook_event_name":"UserPromptSubmit","turn_id":"t1"}),
            "turn_started",
        ),
        (
            json!({"hook_event_name":"Stop","turn_id":"t1"}),
            "turn_finished",
        ),
        (
            json!({"hook_event_name":"StopFailure","error":"rate_limit"}),
            "turn_failed",
        ),
        (
            json!({"hook_event_name":"PreToolUse","tool_name":"bash","tool_use_id":"c1"}),
            "tool_called",
        ),
        (
            json!({"hook_event_name":"PostToolUse","tool_name":"bash","duration_ms":5}),
            "tool_finished",
        ),
        (
            json!({"hook_event_name":"PostToolUseFailure","tool_name":"bash"}),
            "tool_failed",
        ),
        (
            json!({"hook_event_name":"PreCompact","trigger":"auto"}),
            "compact_started",
        ),
        (
            json!({"hook_event_name":"PostCompact","trigger":"manual"}),
            "compact_finished",
        ),
        (
            json!({"hook_event_name":"PostModelSwitch","to_model":"b","from_model":"a"}),
            "model_switched",
        ),
        (
            json!({"hook_event_name":"PostModelRequest","status":"completed"}),
            "model_finished",
        ),
        (
            json!({"hook_event_name":"PostModelRequest","status":"failed"}),
            "model_failed",
        ),
        (
            json!({"hook_event_name":"PostModelRequest","status":"cancelled"}),
            "model_cancelled",
        ),
    ];
    for client in [Client::OpenCode, Client::Pi] {
        for (raw, kind) in &cases {
            let mut raw = raw.clone();
            raw["session_id"] = json!("ses_1");
            let event = inprocess(client, raw.clone()).unwrap_or_else(|| panic!("{raw}"));
            assert_eq!(event.client, client);
            assert_eq!(event.activity.kind, *kind, "{raw}");
        }
    }
}

#[test]
fn inprocess_payload_drops_content() {
    for client in [Client::OpenCode, Client::Pi] {
        for name in [
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostModelRequest",
            "Stop",
        ] {
            let event = inprocess(
                client,
                json!({
                    "session_id":"ses_1", "hook_event_name":name, "tool_name":"bash",
                    "status":"completed", "prompt":"sensitive", "tool_input":{"cmd":"sensitive"},
                    "tool_response":"sensitive", "text":"sensitive", "error":"sensitive",
                    "token_usage":{"input_tokens":1,"output_tokens":2,"text":"sensitive"}
                }),
            )
            .unwrap();
            let output = serde_json::to_string(&event).unwrap();
            assert!(!output.contains("sensitive"), "{client:?} {name}: {output}");
        }
    }
}

#[test]
fn inprocess_context_is_exact_and_clamped() {
    let event = inprocess(
        Client::Pi,
        json!({"session_id":"s","hook_event_name":"Stop","context":{"used":300,"window":200}}),
    )
    .unwrap();
    let context = event.context.unwrap();
    assert_eq!(context.percent, 100.0);
    assert!(!context.approximate);
    let event = inprocess(
        Client::Pi,
        json!({"session_id":"s","hook_event_name":"Stop","context":{"used":1,"window":0}}),
    )
    .unwrap();
    assert!(event.context.is_none());
}

#[test]
fn inprocess_usage_counts_as_observed() {
    let mut store = Store::default();
    for at in [10, 20] {
        store.apply(
            Event::from_payload(
                Client::OpenCode,
                &json!({
                    "session_id":"s", "hook_event_name":"PostModelRequest", "status":"completed",
                    "token_usage":{"input_tokens":10,"output_tokens":3}
                }),
                at,
            )
            .unwrap(),
        );
    }
    let usage = store.snapshot(21)[0].observed_usage.unwrap();
    assert_eq!(usage.requests, Some(2));
    assert_eq!(usage.input, 20);
}

fn link(
    tool: Option<&'static str>,
    ip: &str,
    entry: crate::proxy::client_fingerprint::RequestEntryKind,
    headers: &[(&str, &str)],
) -> Option<(Client, String)> {
    use crate::proxy::client_fingerprint::{ClientContext, ClientInfo};
    let context = ClientContext {
        info: ClientInfo {
            tool,
            ..Default::default()
        },
        ip: Some(ip.into()),
        entry_kind: entry,
        ..Default::default()
    };
    let mut map = axum::http::HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    context
        .with_monitor_identity(&map, &json!({}))
        .monitor_session()
}

#[test]
fn header_links_pi_session_on_loopback() {
    use crate::proxy::client_fingerprint::RequestEntryKind::*;
    for entry in [Messages, Responses, ChatCompletions] {
        assert_eq!(
            link(
                None,
                "127.0.0.1",
                entry,
                &[(MONITOR_SESSION_HEADER, "pi:abc-1")]
            ),
            Some((Client::Pi, "abc-1".into()))
        );
    }
    assert_eq!(
        link(
            None,
            "::1",
            Messages,
            &[(MONITOR_SESSION_HEADER, "opencode:ses_9")]
        ),
        Some((Client::OpenCode, "ses_9".into()))
    );
}

#[test]
fn header_ignored_from_non_loopback_peer() {
    use crate::proxy::client_fingerprint::RequestEntryKind::Messages;
    assert_eq!(
        link(
            None,
            "192.168.1.5",
            Messages,
            &[(MONITOR_SESSION_HEADER, "pi:abc")]
        ),
        None
    );
}

#[test]
fn header_cannot_claim_native_clients() {
    use crate::proxy::client_fingerprint::RequestEntryKind::Messages;
    assert_eq!(
        link(
            None,
            "127.0.0.1",
            Messages,
            &[(MONITOR_SESSION_HEADER, "claude:abc")]
        ),
        None
    );
}

#[test]
fn header_rejects_malformed_ids() {
    use crate::proxy::client_fingerprint::RequestEntryKind::Messages;
    let long = format!("opencode:{}", "a".repeat(129));
    for value in ["pi:../x", "pi:", "pi", long.as_str()] {
        assert_eq!(
            link(
                None,
                "127.0.0.1",
                Messages,
                &[(MONITOR_SESSION_HEADER, value)]
            ),
            None,
            "{value}"
        );
    }
}

#[test]
fn header_ignored_on_systemone_entry() {
    use crate::proxy::client_fingerprint::RequestEntryKind::SystemOne;
    assert_eq!(
        link(
            None,
            "127.0.0.1",
            SystemOne,
            &[(MONITOR_SESSION_HEADER, "pi:abc")]
        ),
        None
    );
}

#[test]
fn bad_header_does_not_break_claude_native_link() {
    use crate::proxy::client_fingerprint::RequestEntryKind::Messages;
    assert_eq!(
        link(
            Some("claude-code"),
            "127.0.0.1",
            Messages,
            &[
                ("x-claude-code-session-id", "s1"),
                (MONITOR_SESSION_HEADER, "pi:../x")
            ]
        ),
        Some((Client::Claude, "s1".into()))
    );
}

#[test]
fn forward_never_sends_monitor_header() {
    assert!(crate::proxy::forward::is_hard_denied(
        MONITOR_SESSION_HEADER
    ));
}

#[test]
fn rendered_plugins_escape_paths() {
    use std::path::Path;
    let exe = Path::new("/Apps/it's \"cc\" router\\bin/cc-router");
    let root = Path::new("/data/session monitor");
    for client in [Client::OpenCode, Client::Pi] {
        let agents::Installer::PluginFile { render, .. } = client.spec().installer else {
            panic!("{client:?} must install a plugin file");
        };
        let text = render(exe, root).unwrap();
        assert!(text
            .lines()
            .next()
            .unwrap()
            .contains(plugin_file::OWNER_MARK));
        let exe_literal = serde_json::to_string(exe.to_str().unwrap()).unwrap();
        assert!(
            text.contains(&format!("const CCR_EXE = {exe_literal};")),
            "{text}"
        );
        assert!(
            !text.contains("__CCR_"),
            "unfilled placeholder in {client:?}"
        );
        assert!(
            text.contains("function ccrPayload"),
            "core missing in {client:?}"
        );
    }
}

#[tokio::test]
async fn plugin_file_clients_round_trip_through_configure() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = tempfile::tempdir().unwrap();
    // Only this test reads PI_CODING_AGENT_DIR.
    std::env::set_var("PI_CODING_AGENT_DIR", agent_dir.path());
    let monitor = Monitor::new(root.path().to_owned());
    let file = agent_dir
        .path()
        .join("extensions/cc-router-session-monitor.js");
    plugin::configure(&monitor, Client::Pi, MonitorAction::Enable)
        .await
        .unwrap();
    assert!(collector::flag(&monitor.root, Client::Pi).is_file());
    assert!(std::fs::read_to_string(&file)
        .unwrap()
        .contains(plugin_file::OWNER_MARK));
    plugin::configure(&monitor, Client::Pi, MonitorAction::Pause)
        .await
        .unwrap();
    assert!(file.is_file(), "pausing keeps the plugin installed");
    plugin::configure(&monitor, Client::Pi, MonitorAction::Enable)
        .await
        .unwrap();
    plugin::configure(&monitor, Client::Pi, MonitorAction::Clear)
        .await
        .unwrap();
    assert!(!file.exists());
    assert!(!collector::flag(&monitor.root, Client::Pi).is_file());
    std::env::remove_var("PI_CODING_AGENT_DIR");
}
