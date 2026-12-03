//! Events reported by in-process plugins (OpenCode, Pi). The plugin builds a small
//! hook-shaped payload from a whitelist; this projection is the second whitelist.

use serde_json::Value;

use super::{hook_event, Caps, HookOpts};
use crate::session_monitor::{Client, Context, Event};

pub(super) const CAPS: Caps = Caps {
    context: true,
    cumulative_usage: false,
    observed_usage: true,
    limits: false,
    cache: false,
    agents: false,
};

pub(super) fn normalize(client: Client, raw: &Value, at: i64) -> Option<Event> {
    let mut event = hook_event(
        client,
        raw,
        at,
        HookOpts {
            status_line: false,
            exit_code_failures: false,
        },
    )?;
    event.context = context(&raw["context"], at);
    Some(event)
}

fn context(value: &Value, at: i64) -> Option<Context> {
    let window = value["window"].as_u64().filter(|window| *window > 0)?;
    let used = value["used"].as_u64()?;
    Some(Context {
        used,
        window,
        percent: (100.0 * used as f64 / window as f64).min(100.0),
        approximate: false,
        at_ms: at,
    })
}
