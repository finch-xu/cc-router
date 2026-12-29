#!/usr/bin/env node
// Live routing KPI regression checks for missing first-token timings.
import assert from "node:assert/strict";
import { existsSync, statSync } from "node:fs";
import { registerHooks } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = fileURLToPath(new URL("../", import.meta.url));
const SRC = `${ROOT}src/`;
const isFile = (path) => existsSync(path) && statSync(path).isFile();

registerHooks({
  resolve(specifier, context, nextResolve) {
    const fromTs = context.parentURL?.endsWith(".ts");
    let base = null;
    if (specifier.startsWith("@/")) base = SRC + specifier.slice(2);
    else if (fromTs && specifier.startsWith(".") && !/\.[cm]?[jt]sx?$|\.json$/.test(specifier)) {
      base = fileURLToPath(new URL(specifier, context.parentURL));
    }
    if (base) {
      for (const candidate of [base, `${base}.ts`, `${base}/index.ts`]) {
        if (isFile(candidate)) return { url: pathToFileURL(candidate).href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
});

const { medianTtft, sparklineSegments, ttftBuckets } = await import("../src/lib/liveStats.ts");
const request = (status, timestamp, ttft_ms) => ({ status, timestamp, ttft_ms });
const rows = [
  request("success", 25, null),
  request("success", 75, null),
  request("success", 225, 900),
  request("failed", 225, 25),
  request("success", 550, 0),
];

assert.equal(medianTtft(rows), 900);
assert.deepEqual(ttftBuckets(rows, 1001, 1000, 4), [900, null, 0, null]);
assert.deepEqual(
  sparklineSegments(ttftBuckets(rows, 1001, 1000, 4)),
  [[[0, 900]], [[2, 0]]],
);
assert.equal(medianTtft([request("success", 25, 0)]), 0);
assert.deepEqual(ttftBuckets([request("success", 25, 0)], 1001, 1000, 4), [0, null, null, null]);
assert.equal(medianTtft([request("success", 25, null), request("failed", 75, 25)]), null);
assert.deepEqual(ttftBuckets([], 1001, 1000, 4), [null, null, null, null]);
assert.deepEqual(sparklineSegments([null, 0, 10, null, 5, null]), [[[1, 0], [2, 10]], [[4, 5]]]);

console.log("check-live-kpis: all checks passed");
