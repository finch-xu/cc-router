// Tests for core.js, the helpers shared by the OpenCode and Pi monitor plugins.
// core.js is a plain script (it is concatenated into each plugin), so load it in a vm context.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const context = vm.createContext({ URL, JSON, Number, Math, setTimeout, clearTimeout });
vm.runInContext(readFileSync(new URL("./core.js", import.meta.url), "utf8"), context);
const { isCcRouterTarget, ccrPayload, ccrSessionHeader, ccrReport } = context;
const plain = (value) => JSON.parse(JSON.stringify(value));

test("isCcRouterTarget accepts only loopback hosts", () => {
  for (const url of ["http://127.0.0.1:23456/v1/messages", "http://localhost:23456", "http://[::1]:23456", "https://127.9.0.1/x"]) {
    assert.equal(isCcRouterTarget(url), true, url);
  }
  for (const url of ["https://api.openai.com/v1", "http://127.0.0.1.evil.com/", "http://localhost.evil.com/", "not a url", undefined, null, 42]) {
    assert.equal(isCcRouterTarget(url), false, String(url));
  }
});

test("ccrPayload keeps only whitelisted metadata", () => {
  assert.deepEqual(
    plain(ccrPayload("pi", {
      hook_event_name: "PreToolUse", session_id: "s1", tool_name: "bash", tool_use_id: "c1",
      tool_input: { cmd: "secret" }, prompt: "secret",
    })),
    { hook_event_name: "PreToolUse", session_id: "s1", tool_name: "bash", tool_use_id: "c1" },
  );
  const usage = plain(ccrPayload("opencode", {
    hook_event_name: "PostModelRequest", session_id: "s1", status: "completed", model: "m",
    token_usage: { input_tokens: 5, output_tokens: 2, text: "secret" },
    context: { used: 10, window: 100, text: "secret" },
  }));
  assert.deepEqual(usage.token_usage, { input_tokens: 5, output_tokens: 2 });
  assert.deepEqual(usage.context, { used: 10, window: 100 });
  assert.equal(JSON.stringify(usage).includes("secret"), false);
});

test("ccrPayload rejects incomplete or unknown events", () => {
  assert.equal(ccrPayload("pi", { hook_event_name: "PreToolUse", tool_name: "bash" }), null);
  assert.equal(ccrPayload("pi", { hook_event_name: "PreToolUse", session_id: "s1" }), null);
  assert.equal(ccrPayload("pi", { hook_event_name: "Nope", session_id: "s1" }), null);
  assert.equal(ccrPayload("pi", { hook_event_name: "PostModelRequest", session_id: "s1", status: "weird" }), null);
  assert.equal(ccrPayload("pi", { hook_event_name: "SessionEnd", session_id: "a/b" }), null);
  assert.equal(ccrPayload("pi", { hook_event_name: "PostModelRequest", session_id: "s1", status: true }), null);
});

test("ccrPayload drops values outside enums and non-numeric counters", () => {
  const start = plain(ccrPayload("pi", { hook_event_name: "SessionStart", session_id: "s", source: "elsewhere", cwd: "/repo" }));
  assert.deepEqual(start, { hook_event_name: "SessionStart", session_id: "s", cwd: "/repo" });
  const usage = plain(ccrPayload("pi", {
    hook_event_name: "PostModelRequest", session_id: "s", status: "failed",
    token_usage: { input_tokens: "5", output_tokens: -1 },
  }));
  assert.equal(usage.token_usage, undefined);
});

test("ccrSessionHeader validates the session id", () => {
  assert.equal(ccrSessionHeader("pi", "a/b"), null);
  assert.equal(ccrSessionHeader("pi", ""), null);
  assert.equal(ccrSessionHeader("pi", undefined), null);
  assert.equal(ccrSessionHeader("pi", "abc-1"), "pi:abc-1");
});

test("ccrReport never throws, even when the executable is missing", () => {
  const spawn = () => { throw new Error("ENOENT"); };
  assert.equal(ccrReport(spawn, "/nonexistent/cc-router", "/tmp/root", "pi", { a: 1 }), undefined);
});

test("ccrReport writes the payload to the hook command's stdin", () => {
  const calls = [];
  const child = {
    stdin: { on() {}, end(data) { calls.push(["end", data]); } },
    on() {}, kill() {}, unref() { calls.push(["unref"]); },
  };
  const spawn = (exe, args, options) => { calls.push(["spawn", exe, args, options.stdio]); return child; };
  ccrReport(spawn, "/app/cc-router", "/data/session-monitor", "opencode", { session_id: "s" });
  assert.deepEqual(plain(calls[0]), ["spawn", "/app/cc-router", ["--session-hook", "opencode", "/data/session-monitor"], ["pipe", "ignore", "ignore"]]);
  assert.deepEqual(calls.find((c) => c[0] === "end"), ["end", '{"session_id":"s"}']);
});
