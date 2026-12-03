// Shared by the OpenCode and Pi monitor plugins; cc-router concatenates it into each
// generated plugin file. Plain script: no imports, no exports, no top-level side effects.
//
// The plugin reports metadata only. Every payload is rebuilt from the whitelist below,
// so prompts, tool input/output and model replies can never reach cc-router, and the
// Rust side projects it a second time.

const CCR_SESSION_ID = /^[A-Za-z0-9_-]{1,128}$/;
const CCR_TOKEN_KEYS = [
  "input_tokens",
  "output_tokens",
  "cache_read_input_tokens",
  "cache_write_input_tokens",
  "reasoning_output_tokens",
];
const CCR_ERRORS = [
  "rate_limit", "authentication_failed", "billing_error", "invalid_request",
  "model_not_found", "server_error", "max_output_tokens", "unknown",
];
// Allowed fields per event: true = required string, "?" = optional string, array = enum.
const CCR_EVENTS = {
  SessionStart: { source: ["startup", "resume", "clear", "fork"], model: "?" },
  SessionEnd: {},
  UserPromptSubmit: { turn_id: "?" },
  Stop: { turn_id: "?" },
  StopFailure: { error: CCR_ERRORS },
  PreToolUse: { tool_name: true, tool_use_id: "?" },
  PostToolUse: { tool_name: true, tool_use_id: "?", duration_ms: "n" },
  PostToolUseFailure: { tool_name: true, tool_use_id: "?", duration_ms: "n" },
  PreCompact: { trigger: ["auto", "manual"] },
  PostCompact: { trigger: ["auto", "manual"] },
  PostModelSwitch: { to_model: true, from_model: "?" },
  PostModelRequest: { status: ["completed", "failed", "cancelled", true], model: "?", token_usage: "usage" },
};

function ccrCount(value) {
  return Number.isSafeInteger(value) && value >= 0 ? value : undefined;
}

function ccrText(value, limit) {
  return typeof value === "string" && value.length > 0 ? value.slice(0, limit) : undefined;
}

/** Builds the hook-shaped payload, or null when a required field is missing. */
function ccrPayload(client, fields) {
  if (!fields || typeof fields !== "object") return null;
  const spec = CCR_EVENTS[fields.hook_event_name];
  const sessionId = fields.session_id;
  if (!spec || typeof sessionId !== "string" || !CCR_SESSION_ID.test(sessionId)) return null;
  const out = { hook_event_name: fields.hook_event_name, session_id: sessionId };
  for (const [key, rule] of Object.entries(spec)) {
    const value = fields[key];
    if (Array.isArray(rule)) {
      const required = rule.includes(true);
      if (typeof value === "string" && rule.includes(value)) out[key] = value;
      else if (required) return null;
    } else if (rule === "n") {
      const count = ccrCount(value);
      if (count !== undefined) out[key] = count;
    } else if (rule === "usage") {
      const usage = {};
      for (const name of CCR_TOKEN_KEYS) {
        const count = ccrCount(value && value[name]);
        if (count !== undefined) usage[name] = count;
      }
      if (usage.input_tokens !== undefined && usage.output_tokens !== undefined) out[key] = usage;
    } else {
      const text = ccrText(value, 128);
      if (text !== undefined) out[key] = text;
      else if (rule === true) return null;
    }
  }
  const cwd = ccrText(fields.cwd, 500);
  if (cwd !== undefined) out.cwd = cwd;
  const used = ccrCount(fields.context && fields.context.used);
  const window = ccrCount(fields.context && fields.context.window);
  if (used !== undefined && window) out.context = { used, window };
  return out;
}

/** True only for loopback targets, so the session header never leaves this machine. */
function ccrIsLoopbackHost(host) {
  return host === "localhost" || host === "[::1]" || host === "::1" || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host);
}

function isCcRouterTarget(url) {
  if (typeof url !== "string") return false;
  try {
    return ccrIsLoopbackHost(new URL(url).hostname);
  } catch {
    return false;
  }
}

/** Value for the `x-ccr-session` request header, or null for an unusable id. */
function ccrSessionHeader(client, sessionId) {
  return typeof sessionId === "string" && CCR_SESSION_ID.test(sessionId) ? `${client}:${sessionId}` : null;
}

/** Hands the payload to `cc-router --session-hook`. Fire and forget: never throws, never waits. */
function ccrReport(spawn, exe, root, client, payload) {
  try {
    const child = spawn(exe, ["--session-hook", client, root], {
      stdio: ["pipe", "ignore", "ignore"],
      windowsHide: true,
    });
    child.on("error", () => {});
    child.stdin.on("error", () => {});
    const timer = setTimeout(() => {
      try { child.kill(); } catch {}
    }, 2000);
    if (timer && timer.unref) timer.unref();
    child.on("exit", () => clearTimeout(timer));
    child.stdin.end(JSON.stringify(payload));
    child.unref();
  } catch {}
  return undefined;
}
