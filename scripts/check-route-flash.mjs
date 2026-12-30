#!/usr/bin/env node
// Exercise the actual route-flash hook with controlled events and expiry timers.
import assert from "node:assert/strict";
import { registerHooks } from "node:module";

const harnesses = new Map();
globalThis.__routeFlashChecks = harnesses;

registerHooks({
  resolve(specifier, context, nextResolve) {
    const parent = context.parentURL ? new URL(context.parentURL) : null;
    const check = parent?.searchParams.get("check");
    if (check && parent.pathname.endsWith("/hooks/useRouteFlash.ts")) {
      const mock = { react: "react", "@/runtime": "runtime" }[specifier];
      if (mock) return { url: `cc-router-flash-check:${check}/${mock}`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    const mock = /^cc-router-flash-check:(\d+)\/(react|runtime)$/.exec(url);
    if (!mock) return nextLoad(url, context);
    const lookup = `globalThis.__routeFlashChecks.get(${mock[1]})`;
    const source = mock[2] === "runtime" ? `export const runtime = ${lookup}.runtime;`
      : "export const useCallback = (fn) => fn; export const useEffect = (fn) => fn(); "
        + `export const useSyncExternalStore = (subscribe, snapshot) => { ${lookup}.subscribe = subscribe; return snapshot(); };`;
    return { format: "module", source, shortCircuit: true };
  },
});

const originalSetTimeout = globalThis.setTimeout;
const settle = async () => {
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
};
const VM = "model-flash-check";
const SUB = "shared-subscription";

async function harness() {
  const id = harnesses.size + 1;
  const h = { listeners: new Map(), timers: [] };
  globalThis.setTimeout = (fn, delay) => h.timers.push({ fn, delay });
  h.runtime = {
    async listen(name, handler) {
      const handlers = h.listeners.get(name) ?? new Set();
      h.listeners.set(name, handlers);
      handlers.add(handler);
      return () => handlers.delete(handler);
    },
  };
  harnesses.set(id, h);
  h.hook = await import(`../src/hooks/useRouteFlash.ts?check=${id}`);
  h.hook.useRouteFlashListener();
  await settle();
  h.emit = (name, payload) => {
    for (const handler of h.listeners.get(name) ?? []) handler({ payload });
  };
  h.start = (model, extra = {}) => h.emit("route_attempt_started", {
    virtual_model: VM, subscription_id: SUB, upstream_model: model, ...extra,
  });
  h.finish = (model, success, extra = {}) => h.emit("route_attempt_finished", {
    virtual_model: VM, subscription_id: SUB, upstream_model: model, success, ...extra,
  });
  h.read = (model, vm = VM, sub = SUB) => h.hook.useRouteFlashState(vm, sub, model);
  h.any = (ids = [SUB]) => h.hook.useAnyRouteFlashState(ids);
  return h;
}

const checks = [
  ["repeated bindings keep attempt, success, and error flashes separate", async () => {
    const h = await harness();
    h.start("deepseek-v4.1-flash");
    assert.equal(h.read("deepseek-v4.1-flash")?.kind, "attempt");
    assert.equal(h.read("glm-5.3-flash"), undefined);
    h.finish("deepseek-v4.1-flash", false);
    h.start("glm-5.3-flash");
    assert.equal(h.read("deepseek-v4.1-flash")?.kind, "error");
    assert.equal(h.read("glm-5.3-flash")?.kind, "attempt");
    h.finish("glm-5.3-flash", true);
    assert.equal(h.read("deepseek-v4.1-flash")?.kind, "error");
    assert.equal(h.read("glm-5.3-flash")?.kind, "success");
  }],
  ["built-in routes and legacy missing or null models still flash", async () => {
    const h = await harness();
    h.start(undefined, { virtual_model: "model-sonnet" });
    assert.equal(h.read(undefined, "model-sonnet")?.kind, "attempt");
    for (const upstream_model of [undefined, null]) {
      h.start(upstream_model);
      assert.equal(h.read("model-a")?.kind, "attempt");
      assert.equal(h.read("model-b")?.kind, "attempt");
      h.finish(upstream_model, false);
      assert.equal(h.read("model-a")?.kind, "error");
      assert.equal(h.read("model-b")?.kind, "error");
    }
    h.finish(null, true, { virtual_model: "model-sonnet" });
    assert.equal(h.read(undefined, "model-sonnet")?.kind, "success");
  }],
  ["provider aggregation selects the latest model or virtual route", async () => {
    const h = await harness();
    h.start("model-a");
    assert.strictEqual(h.any(), h.read("model-a"));
    h.finish("model-b", false);
    assert.strictEqual(h.any(), h.read("model-b"));
    h.start("model-c", { virtual_model: "model-another" });
    assert.strictEqual(h.any(), h.read("model-c", "model-another"));
    h.start("model-d", { subscription_id: "another-subscription" });
    assert.equal(h.any([SUB]).kind, "attempt");
    assert.strictEqual(h.any([SUB, "another-subscription"]), h.read("model-d", VM, "another-subscription"));
    assert.equal(h.any([]), undefined);
    assert.equal(h.any(["missing-subscription"]), undefined);
  }],
  ["expiry preserves newer attempts and other bindings", async () => {
    const h = await harness();
    h.start("model-a");
    const oldAttempt = h.read("model-a");
    h.finish("model-a", true);
    const completed = h.read("model-a");
    h.start("model-b");
    assert.ok(completed.token > oldAttempt.token);
    assert.equal(h.timers[0].delay, 600);
    h.timers[0].fn();
    assert.strictEqual(h.read("model-a"), completed);
    h.timers[1].fn();
    assert.equal(h.read("model-a"), undefined);
    assert.equal(h.read("model-b")?.kind, "attempt");
    h.timers[2].fn();
    assert.equal(h.any(), undefined);
  }],
  ["legacy fallback follows event recency and stable snapshot identity", async () => {
    const h = await harness();
    h.finish("model-a", false);
    const exact = h.read("model-a");
    h.start(null);
    const legacy = h.read("model-a");
    assert.equal(legacy.kind, "attempt");
    assert.strictEqual(h.read("model-b"), legacy);
    h.finish("model-a", true);
    const latest = h.read("model-a");
    assert.equal(latest.kind, "success");
    assert.strictEqual(h.read("model-a"), latest);
    assert.strictEqual(h.any(), latest);
    assert.strictEqual(h.read("model-b"), legacy);
    h.timers[1].fn();
    assert.equal(h.read("model-b"), undefined);
    h.timers[0].fn();
    assert.strictEqual(h.read("model-a"), latest);
    assert.notStrictEqual(exact, latest);
  }],
  ["subscription notifications unsubscribe cleanly", async () => {
    const h = await harness();
    h.read("model-a");
    let calls = 0;
    const unsubscribe = h.subscribe(() => { calls += 1; });
    h.start("model-a");
    h.timers[0].fn();
    assert.equal(calls, 2);
    unsubscribe();
    h.start("model-b");
    assert.equal(calls, 2);
  }],
  ["binding identity remains isolated across virtual models and unusual names", async () => {
    const h = await harness();
    h.start("model-a::nested", { virtual_model: "model-one::two", subscription_id: "sub" });
    assert.equal(h.read("model-a::nested", "model-one::two", "sub")?.kind, "attempt");
    assert.equal(h.read("model-a::nested", "model-one", "two::sub"), undefined);
    h.start("model-b");
    assert.equal(h.read("model-a"), undefined);
    assert.equal(h.read("model-b", "model-other"), undefined);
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
  globalThis.setTimeout = originalSetTimeout;
  delete globalThis.__routeFlashChecks;
}
if (failures) process.exitCode = 1;
else console.log(`check-route-flash: ${checks.length} checks passed`);
