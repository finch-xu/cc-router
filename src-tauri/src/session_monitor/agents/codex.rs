use serde_json::Value;

use super::{hook_event, AgentSpec, Caps, Correlation, HookOpts, Installer, Quirks};
use crate::session_monitor::{Client, Event};

const HOOKS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "Stop",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "PreCompact",
    "PostCompact",
    "SubagentStart",
    "SubagentStop",
    "Interrupt",
    "PreModelRequest",
    "PostModelRequest",
];

fn normalize(raw: &Value, at: i64) -> Option<Event> {
    hook_event(
        Client::Codex,
        raw,
        at,
        HookOpts {
            status_line: false,
            exit_code_failures: true,
        },
    )
}

pub(super) static SPEC: AgentSpec = AgentSpec {
    client: Client::Codex,
    executable: "codex",
    min_version: None,
    installer: Installer::CliMarketplace { hook_events: HOOKS },
    normalize,
    enrich: Some(crate::session_monitor::collector::codex_rollout),
    hook_stdout: Some(b"{}\n"),
    correlation: Correlation::Native,
    caps: Caps {
        context: true,
        cumulative_usage: true,
        observed_usage: true,
        limits: true,
        cache: false,
        agents: true,
    },
    quirks: Quirks {
        model_switch_from_requests: true,
        steer_on_repeated_turn: true,
    },
};
