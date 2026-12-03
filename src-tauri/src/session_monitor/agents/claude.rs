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
    "StopFailure",
    "PostToolUseFailure",
    "PermissionDenied",
    "Notification",
    "PostModelSwitch",
    "CwdChanged",
];

fn normalize(raw: &Value, at: i64) -> Option<Event> {
    hook_event(
        Client::Claude,
        raw,
        at,
        HookOpts {
            status_line: true,
            exit_code_failures: false,
        },
    )
}

pub(super) static SPEC: AgentSpec = AgentSpec {
    client: Client::Claude,
    executable: "claude",
    min_version: None,
    installer: Installer::CliMarketplace { hook_events: HOOKS },
    normalize,
    enrich: None,
    hook_stdout: None,
    correlation: Correlation::Native,
    caps: Caps {
        context: true,
        cumulative_usage: false,
        observed_usage: false,
        limits: true,
        cache: true,
        agents: true,
    },
    quirks: Quirks {
        model_switch_from_requests: false,
        steer_on_repeated_turn: false,
    },
};
