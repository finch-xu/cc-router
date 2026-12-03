use serde_json::Value;

use super::{inprocess, AgentSpec, Correlation, Installer, Quirks};
use crate::session_monitor::{Client, Event};

fn normalize(raw: &Value, at: i64) -> Option<Event> {
    inprocess::normalize(Client::OpenCode, raw, at)
}

pub(super) static SPEC: AgentSpec = AgentSpec {
    client: Client::OpenCode,
    executable: "opencode",
    min_version: None,
    installer: Installer::Unsupported,
    normalize,
    enrich: None,
    hook_stdout: None,
    correlation: Correlation::Header,
    caps: inprocess::CAPS,
    quirks: Quirks {
        model_switch_from_requests: false,
        steer_on_repeated_turn: false,
    },
};
