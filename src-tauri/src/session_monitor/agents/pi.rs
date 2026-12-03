use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{inprocess, AgentSpec, Correlation, Installer, Quirks};
use crate::error::AppResult;
use crate::session_monitor::{Client, Event};

fn normalize(raw: &Value, at: i64) -> Option<Event> {
    inprocess::normalize(Client::Pi, raw, at)
}

fn dir() -> AppResult<PathBuf> {
    // Pi auto-loads `<agent dir>/extensions/*.js`; `PI_CODING_AGENT_DIR` overrides `~/.pi/agent`.
    Ok(inprocess::config_dir("PI_CODING_AGENT_DIR", ".pi/agent")?.join("extensions"))
}

fn render(exe: &Path, root: &Path) -> AppResult<String> {
    inprocess::render(include_str!("../js/pi.js"), exe, root)
}

pub(super) static SPEC: AgentSpec = AgentSpec {
    client: Client::Pi,
    executable: "pi",
    min_version: Some("0.80.4"),
    installer: Installer::PluginFile {
        dir,
        file_name: "cc-router-session-monitor.js",
        render,
    },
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
