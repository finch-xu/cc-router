// Loads each adapter the way cc-router renders it (core.js spliced in, paths filled),
// with node:child_process swapped for a recorder, then drives it with fake agent events.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const read = (name) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");
const IMPORT = 'import { spawn } from "node:child_process";';

async function load(name) {
  const reports = [];
  globalThis.__ccrSpawn = (exe, args) => {
    const child = {
      stdin: { on() {}, end(data) { reports.push({ client: args[1], ...JSON.parse(data) }); } },
      on() {}, kill() {}, unref() {},
    };
    return child;
  };
  const adapter = read(name);
  assert.ok(adapter.includes(IMPORT), "adapter imports spawn");
  assert.ok(adapter.includes("/*__CCR_CORE__*/"), "adapter has the core slot");
  const source = adapter
    .replace(IMPORT, "const spawn = (...args) => globalThis.__ccrSpawn(...args);")
    .replace("/*__CCR_CORE__*/", read("core.js"))
    .replace("__CCR_EXE__", JSON.stringify("/app/cc-router"))
    .replace("__CCR_ROOT__", JSON.stringify("/data/session-monitor"));
  const module = await import(`data:text/javascript,${encodeURIComponent(source)}#${Math.random()}`);
  return { plugin: module.default, reports };
}

const secret = "SECRET-CONTENT";

test("pi adapter reports lifecycle metadata and tags only loopback requests", async () => {
  const { plugin, reports } = await load("pi.js");
  const handlers = {};
  plugin({ on: (name, fn) => { handlers[name] = fn; } });
  const ctx = (baseUrl) => ({
    cwd: "/repo",
    model: { id: "model-opus", baseUrl },
    sessionManager: { getSessionId: () => "pi-ses-1" },
    getContextUsage: () => ({ tokens: 5000, contextWindow: 200000, percent: 2.5 }),
  });
  const local = ctx("http://127.0.0.1:23456");
  await handlers.session_start({ reason: "startup" }, local);
  await handlers.agent_start({}, local);
  await handlers.tool_execution_start({ toolCallId: "c1", toolName: "bash", args: { cmd: secret } }, local);
  await handlers.tool_execution_end({ toolCallId: "c1", toolName: "bash", isError: true, durationMs: 12, result: secret }, local);
  const replaced = await handlers.message_end({ message: {
    role: "assistant", model: "claude-x", stopReason: "stop", content: [{ type: "text", text: secret }],
    usage: { input: 10, output: 4, cacheRead: 90, cacheWrite: 5, reasoning: 1 },
  } }, local);
  assert.equal(replaced, undefined, "message_end must not replace the message");
  await handlers.agent_settled({}, local);
  await handlers.session_shutdown({ reason: "quit" }, local);

  assert.deepEqual(reports.map((r) => r.hook_event_name), [
    "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUseFailure", "PostModelRequest", "Stop", "SessionEnd",
  ]);
  assert.ok(reports.every((r) => r.client === "pi" && r.session_id === "pi-ses-1"));
  assert.equal(JSON.stringify(reports).includes(secret), false);
  const model = reports.find((r) => r.hook_event_name === "PostModelRequest");
  assert.deepEqual(model.token_usage, {
    input_tokens: 105, output_tokens: 4, cache_read_input_tokens: 90, cache_write_input_tokens: 5, reasoning_output_tokens: 1,
  });
  assert.deepEqual(reports.find((r) => r.hook_event_name === "Stop").context, { used: 5000, window: 200000 });

  const tagged = { headers: {} };
  await handlers.before_provider_headers(tagged, local);
  assert.equal(tagged.headers["x-ccr-session"], "pi:pi-ses-1");
  const remote = { headers: {} };
  await handlers.before_provider_headers(remote, ctx("https://api.anthropic.com"));
  assert.equal("x-ccr-session" in remote.headers, false);
});

test("pi adapter swallows errors from the agent context", async () => {
  const { plugin } = await load("pi.js");
  const handlers = {};
  plugin({ on: (name, fn) => { handlers[name] = fn; } });
  const broken = { get sessionManager() { throw new Error("boom"); } };
  for (const [name, fn] of Object.entries(handlers)) {
    await fn({ headers: {}, message: { role: "assistant" } }, broken);
    assert.ok(true, name);
  }
});

test("opencode adapter reports metadata and tags only loopback requests", async () => {
  const { plugin, reports } = await load("opencode.js");
  assert.equal(plugin.id, "cc-router-session-monitor");
  const hooks = await plugin.server({ directory: "/repo" });
  const model = { id: "model-opus", limit: { context: 100000 }, api: { url: "" } };
  const send = (event) => hooks.event({ event });

  await send({ type: "session.created", properties: { info: { id: "ses_1", directory: "/repo", title: secret } } });
  await send({ type: "session.created", properties: { info: { id: "ses_child", directory: "/repo", parentID: "ses_1" } } });
  await hooks["chat.message"]({ sessionID: "ses_1" }, { message: {}, parts: [{ text: secret }] });
  const local = { headers: {} };
  await hooks["chat.headers"]({ sessionID: "ses_1", model, provider: { options: { baseURL: "http://localhost:23456" } } }, local);
  assert.equal(local.headers["x-ccr-session"], "opencode:ses_1");
  const remote = { headers: {} };
  await hooks["chat.headers"]({ sessionID: "ses_1", model, provider: { options: { baseURL: "https://api.openai.com/v1" } } }, remote);
  assert.equal("x-ccr-session" in remote.headers, false);

  const part = (status, time) => ({ type: "message.part.updated", properties: { part: {
    type: "tool", sessionID: "ses_1", callID: "call_1", tool: "bash", state: { status, input: { cmd: secret }, output: secret, time },
  } } });
  await send(part("pending"));
  await send(part("running", { start: 1000 }));
  await send(part("running", { start: 1000 }));
  await send(part("completed", { start: 1000, end: 1250 }));
  const assistant = { id: "msg_1", sessionID: "ses_1", role: "assistant", modelID: "claude-x", path: { cwd: "/repo" },
    time: { created: 1, completed: 2 }, tokens: { input: 10, output: 5, reasoning: 0, cache: { read: 100, write: 3 } } };
  await send({ type: "message.updated", properties: { info: assistant } });
  await send({ type: "message.updated", properties: { info: assistant } });
  await send({ type: "session.idle", properties: { sessionID: "ses_1" } });

  assert.deepEqual(reports.map((r) => r.hook_event_name), [
    "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "PostModelRequest", "Stop",
  ]);
  assert.ok(reports.every((r) => r.client === "opencode" && r.session_id === "ses_1"));
  assert.equal(JSON.stringify(reports).includes(secret), false);
  assert.equal(reports.find((r) => r.hook_event_name === "PostToolUse").duration_ms, 250);
  const request = reports.find((r) => r.hook_event_name === "PostModelRequest");
  assert.deepEqual(request.token_usage, {
    input_tokens: 113, output_tokens: 5, cache_read_input_tokens: 100, cache_write_input_tokens: 3, reasoning_output_tokens: 0,
  });
  assert.deepEqual(request.context, { used: 118, window: 100000 });
});

test("opencode adapter maps session errors and ignores aborts", async () => {
  const { plugin, reports } = await load("opencode.js");
  const hooks = await plugin.server({ directory: "/repo" });
  await hooks.event({ event: { type: "session.error", properties: { sessionID: "s", error: { name: "ProviderAuthError", data: { message: secret } } } } });
  await hooks.event({ event: { type: "session.error", properties: { sessionID: "s", error: { name: "MessageAbortedError" } } } });
  await hooks.event({ event: { type: "session.error", properties: {} } });
  assert.deepEqual(reports.map((r) => [r.hook_event_name, r.error]), [["StopFailure", "authentication_failed"]]);
});
