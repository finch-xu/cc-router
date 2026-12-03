use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{inprocess, AgentSpec, Correlation, Installer, Quirks};
use crate::error::AppResult;
use crate::session_monitor::{Client, Event};

fn normalize(raw: &Value, at: i64) -> Option<Event> {
    inprocess::normalize(Client::OpenCode, raw, at)
}

fn dir() -> AppResult<PathBuf> {
    // OpenCode auto-loads global plugins from its config dir (`~/.config/opencode`).
    Ok(inprocess::config_dir("XDG_CONFIG_HOME", ".config")?
        .join("opencode")
        .join("plugins"))
}

fn render(exe: &Path, root: &Path) -> AppResult<String> {
    inprocess::render(include_str!("../js/opencode.js"), exe, root)
}

pub(super) static SPEC: AgentSpec = AgentSpec {
    client: Client::OpenCode,
    executable: "opencode",
    min_version: Some("1.18.29"),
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
