#!/usr/bin/env node
// Exercise the real traffic store and web runtime with controlled events, queries, and timers.
import assert from "node:assert/strict";
import { existsSync, statSync } from "node:fs";
import { registerHooks } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = fileURLToPath(new URL("../", import.meta.url));
const OPEN_EVENT = "ccr:event-stream-opened";
const harnesses = new Map();
globalThis.__liveRoutingChecks = harnesses;
const isFile = (path) => existsSync(path) && statSync(path).isFile();

registerHooks({
  resolve(specifier, context, nextResolve) {
    const parent = context.parentURL ? new URL(context.parentURL) : null;
    const check = parent?.searchParams.get("check");
    if (check && parent.pathname.endsWith("/hooks/useLiveTraffic.ts")) {
      const mock = { react: "react", "@/api/tauri": "api", "@/runtime": "runtime" }[specifier];
      if (mock) return { url: `cc-router-check:${check}/${mock}`, shortCircuit: true };
    }
    let base;
    if (specifier.startsWith("@/")) base = `${ROOT}src/${specifier.slice(2)}`;
    else if (parent?.pathname.endsWith(".ts") && specifier.startsWith(".") && !/\.[cm]?[jt]sx?$/.test(specifier)) {
      base = fileURLToPath(new URL(specifier, parent));
    }
    if (base) {
      for (const candidate of [base, `${base}.ts`, `${base}/index.ts`]) {
        if (isFile(candidate)) return { url: pathToFileURL(candidate).href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    const mock = /^cc-router-check:(\d+)\/(react|api|runtime)$/.exec(url);
    if (!mock) return nextLoad(url, context);
    const lookup = `globalThis.__liveRoutingChecks.get(${mock[1]})`;
    const sources = {
      react: "export const useEffect = (effect) => effect(); export const useSyncExternalStore = (_subscribe, snapshot) => snapshot();",
      api: `export const api = ${lookup}.api;`,
      runtime: `export const runtime = ${lookup}.runtime; export const EVENT_STREAM_OPENED_EVENT = ${JSON.stringify(OPEN_EVENT)};`,
    };
    return { format: "module", source: sources[mock[2]], shortCircuit: true };
  },
});

const original = {
  now: Date.now,
  setTimeout,
  clearTimeout,
  setInterval,
  clearInterval,
  window: globalThis.window,
  EventSource: globalThis.EventSource,
};
const settle = async () => {
  for (let i = 0; i < 20; i += 1) await Promise.resolve();
};
const deferred = () => {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, resolve };
};
const request = (id, timestamp, extra = {}) => ({
  id, timestamp, virtual_model: "model-opus", subscription_id: "s", provider_id: "p",
  status: "success", retry_count: 0, trace_id: "trace", client_tool: "codex", ...extra,
});

async function harness({ web = false, rows = [], failListen = 0 } = {}) {
  const id = harnesses.size + 1;
  const h = {
    now: original.now(), rows, calls: [], sources: [], flows: [], listeners: new Map(), timers: new Map(),
    window: new EventTarget(), failListen, listens: 0, active: 0, maxActive: 0,
  };
  let timerId = 0;
  Date.now = () => h.now;
  globalThis.window = h.window;
  globalThis.setTimeout = (fn, delay) => {
    h.timers.set(++timerId, { fn, delay, interval: false });
    return timerId;
  };
  globalThis.setInterval = (fn, delay) => {
    h.timers.set(++timerId, { fn, delay, interval: true });
    return timerId;
  };
  globalThis.clearTimeout = globalThis.clearInterval = (key) => h.timers.delete(key);
  globalThis.EventSource = class extends EventTarget {
    static CLOSED = 2;
    readyState = 1;
    constructor() { super(); h.sources.push(this); }
    close() { this.readyState = 2; }
    emit(name, payload) { this.dispatchEvent(new MessageEvent(name, { data: JSON.stringify(payload) })); }
  };
  h.fetch = async () => [...h.rows];
  h.api = {
    async getLiveRequests(since) {
      h.calls.push(since);
      h.maxActive = Math.max(h.maxActive, ++h.active);
      try { return await h.fetch(since); }
      finally { h.active -= 1; }
    },
  };
  h.runtime = {
    kind: "desktop",
    async listen(name, handler) {
      if (++h.listens === h.failListen) throw new Error("listener installation failed");
      const handlers = h.listeners.get(name) ?? new Set();
      h.listeners.set(name, handlers);
      handlers.add(handler);
      return () => handlers.delete(handler);
    },
  };
  if (web) {
    h.web = await import(`../src/runtime/web.ts?check=${id}`);
    h.runtime = h.web.webRuntime;
  }
  harnesses.set(id, h);
  h.store = await import(`../src/hooks/useLiveTraffic.ts?check=${id}`);
  h.store.onFlowEvent((event) => h.flows.push(event));
  h.start = async () => { h.store.useLiveTraffic(); await settle(); };
  h.view = () => h.store.useLiveTraffic();
  h.reconnect = async () => { h.window.dispatchEvent(new Event(OPEN_EVENT)); await settle(); };
  h.emit = (name, payload) => {
    if (web) h.sources.at(-1).emit(name, payload);
    else for (const handler of h.listeners.get(name) ?? []) handler({ payload });
  };
  h.tick = async (delay) => {
    for (const [key, timer] of [...h.timers]) {
      if (timer.delay !== delay) continue;
      if (!timer.interval) h.timers.delete(key);
      timer.fn();
    }
    await settle();
  };
  return h;
}

const checks = [
  ["SSE open, reconnect, and login restore missed records", async () => {
    const h = await harness({ web: true });
    h.rows.push(request("first", h.now - 20));
    await h.start();
    assert.equal(h.view().loaded, true);
    assert.equal(h.calls.length, 1);
    h.sources[0].emit("open");
    await settle();
    h.rows.push(request("missed", h.now - 10));
    h.sources[0].emit("open");
    h.emit("live_request", request("live", h.now));
    await settle();
    assert.deepEqual(h.view().records.map((r) => r.id), ["first", "missed", "live"]);
    assert.equal(h.calls.length, 3);
    h.web.resetWebEventSource();
    h.rows.push(request("during-login", h.now + 1));
    await h.runtime.listen("settings_changed", () => {});
    assert.equal(h.sources.length, 2);
    h.sources[1].emit("open");
    await settle();
    h.emit("live_request", request("after-login", h.now + 2));
    assert.equal(h.view().records.at(-2).id, "during-login");
    assert.equal(h.flows.filter((e) => e.type === "done").length, 2);
  }],
  ["overlapping refreshes coalesce and preserve live arrivals", async () => {
    const h = await harness({ web: true });
    const first = deferred();
    const second = deferred();
    h.fetch = () => h.calls.length === 1 ? first.promise : second.promise;
    await h.start();
    for (let i = 0; i < 4; i += 1) await h.reconnect();
    assert.equal(h.calls.length, 1);
    h.emit("live_request", request("new", h.now));
    first.resolve([request("old", h.now - 10), request("new", h.now)]);
    await settle();
    assert.equal(h.calls.length, 2);
    second.resolve([request("old", h.now - 10), request("middle", h.now - 5)]);
    await settle();
    assert.deepEqual(h.view().records.map((r) => r.id), ["old", "middle", "new"]);
    assert.equal(h.maxActive, 1);
  }],
  ["history and duplicate completions preserve new inflight attempts", async () => {
    const h = await harness({ web: true });
    await h.start();
    const done = request("done", h.now);
    const started = { virtual_model: "model-opus", subscription_id: "s" };
    h.emit("route_attempt_started", started);
    h.rows.push(done);
    await h.reconnect();
    assert.equal(h.view().inflight.size, 1);
    assert.equal(h.flows.filter((e) => e.type === "done").length, 0);
    h.emit("live_request", done);
    assert.equal(h.view().inflight.size, 0);
    h.emit("route_attempt_started", started);
    h.emit("live_request", done);
    await h.reconnect();
    assert.equal(h.view().inflight.size, 1);
    assert.equal(h.view().records.length, 1);
    assert.equal(h.flows.filter((e) => e.type === "done").length, 1);
    h.now += 3_600_001;
    await h.tick(15_000);
    assert.equal(h.view().records.length, 0);
    h.emit("live_request", { ...done, timestamp: h.now });
    assert.equal(h.flows.filter((e) => e.type === "done").length, 2);
  }],
  ["failed refresh retries once and accepts later reconnects", async () => {
    const h = await harness({ web: true });
    h.fetch = async () => { throw new Error("offline"); };
    await h.start();
    h.emit("live_request", request("live", h.now));
    await h.tick(1000);
    assert.equal(h.calls.length, 2);
    assert.equal([...h.timers.values()].filter((timer) => !timer.interval).length, 0);
    assert.equal(h.view().records.length, 1);
    h.fetch = async () => [request("missed", h.now - 10)];
    await h.reconnect();
    assert.deepEqual(h.view().records.map((r) => r.id), ["missed", "live"]);
  }],
  ["successful reconnect cancels a pending retry", async () => {
    const h = await harness({ web: true });
    h.fetch = async () => { throw new Error("offline"); };
    await h.start();
    h.fetch = async () => [];
    await h.reconnect();
    await h.tick(1000);
    assert.equal(h.calls.length, 2);
  }],
  ["partial listener failure cleans up before reinstalling", async () => {
    const h = await harness({ failListen: 2 });
    await h.start();
    assert.equal(h.listeners.get("route_attempt_started").size, 0);
    assert.equal(h.calls.length, 0);
    h.failListen = 0;
    await h.start();
    h.emit("route_attempt_started", { virtual_model: "model-opus", subscription_id: "s" });
    assert.equal(h.view().inflight.size, 1);
    assert.equal(h.flows.length, 1);
    assert.equal(h.calls.length, 1);
  }],
  ["retry targets use trace and consecutive retry count", async () => {
    const { retryTargets } = await import("../src/lib/liveStats.ts");
    const a = request("a", 1000, { status: "error", trace_id: "a" });
    const b = request("b", 1000, { status: "error", trace_id: "b" });
    const br = request("br", 1000, { trace_id: "b", retry_count: 1 });
    const ar = request("ar", 200_000, { trace_id: "a", retry_count: 1 });
    const legacy = request("legacy", 1000, { status: "error", trace_id: null });
    const legacyRetry = request("legacyRetry", 1010, { trace_id: null, retry_count: 1 });
    const skipped = request("skipped", 1000, { status: "error", trace_id: "gap" });
    const gap = request("gap", 1020, { trace_id: "gap", retry_count: 2 });
    const targets = retryTargets([a, b, br, legacy, legacyRetry, ar, skipped, gap]);
    assert.deepEqual([...targets.keys()], ["a", "b"]);
    assert.equal(targets.get("a"), ar);
    assert.equal(targets.get("b"), br);
    assert.equal(retryTargets([a]).size, 0);
    assert.equal(retryTargets([ar, a]).get("a"), ar);
  }],
];

let failures = 0;
try {
  for (const [name, check] of checks) {
    try {
      await check();
      console.log(`PASS ${name}`);
    } catch (error) {
      failures += 1;
      console.error(`FAIL ${name}`, error);
    }
  }
} finally {
  Date.now = original.now;
  for (const name of ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "window", "EventSource"]) {
    globalThis[name] = original[name];
  }
  delete globalThis.__liveRoutingChecks;
}
if (failures) process.exitCode = 1;
else console.log("check-live-routing: all checks passed");
