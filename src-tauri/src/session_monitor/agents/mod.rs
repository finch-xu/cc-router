//! Per-agent descriptors. Every client the monitor supports has one `AgentSpec`;
//! code outside this module iterates `Client::ALL` instead of naming clients.

mod claude;
mod codex;
mod inprocess;
mod opencode;
mod pi;

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::error::AppResult;

use super::{label, session_id, Activity, Cache, Client, Context, Event, RateLimit, Usage};

pub(crate) struct AgentSpec {
    pub client: Client,
    pub executable: &'static str,
    /// Oldest client version whose plugin API the monitor relies on.
    pub min_version: Option<&'static str>,
    pub(super) installer: Installer,
    pub(super) normalize: fn(&Value, i64) -> Option<Event>,
    /// Adds data read outside the hook payload (Codex rollout snapshot).
    pub(super) enrich: Option<fn(&Value, &mut Event)>,
    /// Bytes the hook must print on stdout (Codex expects JSON).
    pub hook_stdout: Option<&'static [u8]>,
    pub correlation: Correlation,
    pub caps: Caps,
    pub quirks: Quirks,
}

pub(super) enum Installer {
    CliMarketplace {
        hook_events: &'static [&'static str],
    },
    /// One file in a directory the agent auto-loads; `render(exe, root)` builds it.
    PluginFile {
        dir: fn() -> AppResult<PathBuf>,
        file_name: &'static str,
        render: fn(&Path, &Path) -> AppResult<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Correlation {
    None,
    /// Client-specific headers or body fields, see `client_fingerprint.rs`.
    Native,
    /// The client plugin sends `x-ccr-session: <client>:<id>`.
    Header,
}

/// What a client can report; the UI hides sections a client never fills.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Caps {
    pub context: bool,
    pub cumulative_usage: bool,
    pub observed_usage: bool,
    pub limits: bool,
    pub cache: bool,
    pub agents: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Quirks {
    /// Synthesize `model_switched` when consecutive model requests use different models.
    pub model_switch_from_requests: bool,
    /// A repeated `turn_started` with the open turn id is a steer, not a new turn.
    pub steer_on_repeated_turn: bool,
}

#[derive(Clone, Copy)]
pub(super) struct HookOpts {
    /// Payloads without `hook_event_name` are Claude status-line snapshots.
    pub status_line: bool,
    /// PostToolUse with a non-zero `tool_response.exit_code` counts as a failure.
    pub exit_code_failures: bool,
}

impl Client {
    pub const ALL: &'static [Client] =
        &[Client::Claude, Client::Codex, Client::OpenCode, Client::Pi];

    pub(crate) fn spec(self) -> &'static AgentSpec {
        let spec = match self {
            Client::Claude => &claude::SPEC,
            Client::Codex => &codex::SPEC,
            Client::OpenCode => &opencode::SPEC,
            Client::Pi => &pi::SPEC,
        };
        debug_assert_eq!(spec.client, self, "spec registered under the wrong client");
        spec
    }
}

const _: () = assert!(Client::ALL.len() == 4);

/// Shared projection for hook-shaped payloads (Claude Code style hook names).
/// Only whitelisted metadata is copied; prompts, tool input and tool output never are.
pub(super) fn hook_event(client: Client, raw: &Value, at: i64, opts: HookOpts) -> Option<Event> {
    let id = session_id(raw.get("session_id")?.as_str()?)?.to_owned();
    let event = raw.get("hook_event_name").and_then(Value::as_str);
    let window = raw.get("context_window");
    let context = (opts.status_line && event.is_none())
        .then_some(window)
        .flatten();
    let kind = match event {
        None if opts.status_line && raw.get("model").is_some_and(Value::is_object) => "status_line",
        Some("SessionStart") if raw["source"] == "compact" => "session_restored",
        Some("SessionStart") => "session_started",
        Some("SessionEnd") => "session_ended",
        Some("UserPromptSubmit") if raw["prompt_source"] == "steer" => "steered",
        Some("UserPromptSubmit") => "turn_started",
        Some("Stop") => "turn_finished",
        Some("StopFailure") => "turn_failed",
        Some("Interrupt") => "interrupted",
        Some("PreToolUse") => "tool_called",
        Some("PostToolUse") if raw["executed"] == false => "tool_skipped",
        Some("PostToolUse") => "tool_finished",
        Some("PostToolUseFailure") => "tool_failed",
        Some("PermissionRequest") => "approval_requested",
        Some("PermissionDenied") => "approval_denied",
        Some("Notification") if raw["notification_type"] == "permission_prompt" => {
            "waiting_approval"
        }
        Some("PreCompact") => "compact_started",
        Some("PostCompact") => "compact_finished",
        Some("SubagentStart") => "agent_started",
        Some("SubagentStop") => "agent_finished",
        Some("PostModelSwitch") => "model_switched",
        Some("PreModelRequest") => "model_started",
        Some("PostModelRequest") if raw["status"] == "completed" => "model_finished",
        Some("PostModelRequest") if raw["status"] == "cancelled" => "model_cancelled",
        Some("PostModelRequest") if raw["status"] == "failed" => "model_failed",
        Some("CwdChanged") => "cwd_changed",
        _ => return None,
    };
    let mut activity = Activity::new(kind, at);
    activity.tool = label(raw, "tool_name", 100);
    activity.duration_ms = raw["duration_ms"].as_u64();
    activity.tool_use_id = label(raw, "tool_use_id", 128);
    if !matches!(kind, "agent_started" | "agent_finished") && raw["agent_id"].is_string() {
        activity.agent_type = label(raw, "agent_type", 80);
    }
    if kind == "tool_finished" && opts.exit_code_failures {
        // Codex can call PostToolUse after a Bash failure. Keep only a structured
        // exit code when the tool supplies one, never copy the tool response.
        let result = &raw["tool_response"];
        if let Some(code) = result["exit_code"].as_i64().filter(|code| *code != 0) {
            activity.kind = "tool_failed".into();
            activity.detail = Some(code.to_string());
        }
    }
    activity.detail = activity.detail.or_else(|| match kind {
        "compact_started" | "compact_finished" => {
            label(raw, "trigger", 20).filter(|s| matches!(s.as_str(), "auto" | "manual"))
        }
        "session_started" => label(raw, "source", 32)
            .filter(|s| matches!(s.as_str(), "startup" | "resume" | "clear" | "fork")),
        "turn_failed" => label(raw, "error", 64).filter(|s| {
            matches!(
                s.as_str(),
                "rate_limit"
                    | "authentication_failed"
                    | "oauth_org_not_allowed"
                    | "account_on_hold"
                    | "billing_error"
                    | "invalid_request"
                    | "model_not_found"
                    | "server_error"
                    | "max_output_tokens"
                    | "cloud_credential_error"
                    | "unknown"
            )
        }),
        "tool_failed" => raw["error"]
            .as_str()
            .and_then(|s| s.lines().next())
            .and_then(|s| s.strip_prefix("Exit code "))
            .and_then(|s| s.parse::<i32>().ok())
            .map(|code| code.to_string()),
        "agent_started" | "agent_finished" => label(raw, "agent_type", 80),
        "model_switched" => label(raw, "to_model", 128),
        "model_started" | "model_finished" | "model_failed" | "model_cancelled" => {
            label(raw, "model", 128)
        }
        _ => None,
    });
    let context = context.and_then(|value| {
        let window = value["context_window_size"]
            .as_u64()
            .filter(|window| *window > 0)?;
        let percent = value["used_percentage"].as_f64()?.clamp(0.0, 100.0);
        let used = value["total_input_tokens"].as_u64()?;
        Some(Context {
            used,
            window,
            percent,
            approximate: false,
            at_ms: at,
        })
    });
    let cache = raw["prompt_cache"].as_object().map(|_| {
        let cache = &raw["prompt_cache"];
        Cache {
            hit_ratio: cache["hit_ratio"].as_f64(),
            expires_at: cache["expires_at"].as_u64(),
            warm: cache["warm"].as_bool(),
            requests: cache["requests"].as_u64(),
            misses: cache["misses"].as_u64(),
        }
    });
    let limits = (kind == "status_line").then(|| {
        ["five_hour", "seven_day", "spend_limit"]
            .into_iter()
            .filter_map(|key| {
                let data = raw["rate_limits"].get(key)?;
                Some(RateLimit {
                    window: key.to_owned(),
                    minutes: None,
                    used_percentage: data["used_percentage"].as_f64(),
                    resets_at: data["resets_at"].as_u64(),
                })
            })
            .collect()
    });
    Some(Event {
        client,
        id,
        activity,
        context,
        cache,
        limits,
        turn_id: label(raw, "turn_id", 128).or_else(|| label(raw, "prompt_id", 128)),
        agent_id: label(raw, "agent_id", 128),
        agent_type: label(raw, "agent_type", 80),
        cwd: label(raw, "new_cwd", 500).or_else(|| label(raw, "cwd", 500)),
        model: label(raw, "to_model", 128)
            .or_else(|| label(raw, "model", 128))
            .or_else(|| label(&raw["model"], "id", 128)),
        previous_model: label(raw, "from_model", 128),
        permission: label(raw, "permission_mode", 48),
        usage: (event == Some("PostModelRequest"))
            .then(|| Usage::read(&raw["token_usage"]))
            .flatten(),
        snapshot_usage: None,
    })
}
