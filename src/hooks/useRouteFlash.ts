import { useCallback, useEffect, useSyncExternalStore } from "react";
import { runtime } from "@/runtime";
import type {
  RouteAttemptFinishedEvent,
  RouteAttemptStartedEvent,
  RouteFlashKind,
  CustomVirtualModelName,
} from "@/types";

// (vm, subId, upstreamModel) → 当前 flash 状态。token 单调递增, 用作组件 React key 触发动画 restart。
type FlashEntry = { kind: RouteFlashKind; token: number; subscriptionId: string };

const FLASH_DURATION_MS = 600;
const FLASHES = new Map<string, FlashEntry>();
const SUBSCRIBERS = new Set<() => void>();
let TOKEN_COUNTER = 0;

function flashKey(vm: CustomVirtualModelName, subId: string, upstreamModel?: string | null) {
  return JSON.stringify([vm, subId, upstreamModel ?? null]);
}

function notify() {
  SUBSCRIBERS.forEach((fn) => fn());
}

function setFlash(payload: RouteAttemptStartedEvent, kind: RouteFlashKind) {
  const key = flashKey(payload.virtual_model, payload.subscription_id, payload.upstream_model);
  TOKEN_COUNTER += 1;
  const myToken = TOKEN_COUNTER;
  FLASHES.set(key, { kind, token: myToken, subscriptionId: payload.subscription_id });
  notify();
  setTimeout(() => {
    const cur = FLASHES.get(key);
    if (cur && cur.token === myToken) {
      FLASHES.delete(key);
      notify();
    }
  }, FLASH_DURATION_MS);
}

function subscribe(callback: () => void) {
  SUBSCRIBERS.add(callback);
  return () => {
    SUBSCRIBERS.delete(callback);
  };
}

let listenerInstalled = false;

async function installListener() {
  if (listenerInstalled) return;
  listenerInstalled = true;
  try {
    await runtime.listen<RouteAttemptStartedEvent>("route_attempt_started", (e) => {
      setFlash(e.payload, "attempt");
    });
    await runtime.listen<RouteAttemptFinishedEvent>("route_attempt_finished", (e) => {
      setFlash(
        e.payload,
        e.payload.success ? "success" : "error",
      );
    });
  } catch {
    listenerInstalled = false;
  }
}

/** 在 App 顶层挂一次, 启动全局事件监听。 */
export function useRouteFlashListener() {
  useEffect(() => {
    installListener();
  }, []);
}

/** 按绑定读取 flash; 旧后端未带上游模型时兼容订阅级 flash。无 flash 时返回 undefined。 */
export function useRouteFlashState(
  vm: CustomVirtualModelName,
  subId: string,
  upstreamModel?: string | null,
): FlashEntry | undefined {
  const key = flashKey(vm, subId, upstreamModel);
  const legacyKey = flashKey(vm, subId);
  return useSyncExternalStore(
    subscribe,
    () => {
      const exact = FLASHES.get(key);
      const legacy = FLASHES.get(legacyKey);
      return !exact || (legacy && legacy.token > exact.token) ? legacy : exact;
    },
    () => undefined,
  );
}

/**
 * 跨虚拟模型聚合: 给定一组订阅, 返回其中最新的 flash。
 * 用于按 provider 维度高亮 —— 一个 provider 下可能有多条订阅, 每条又被多个
 * 虚拟模型引用, 逐对调 useRouteFlashState 会让 hook 数量随数据变化。
 *
 * getSnapshot 返回的是 FLASHES 里的 entry 引用本身(同一次 flash 内不变),
 * 无匹配时返回 undefined —— 两者都引用稳定, 不会触发重渲染循环。
 */
export function useAnyRouteFlashState(subIds: string[]): FlashEntry | undefined {
  const joined = subIds.join("|");
  const getSnapshot = useCallback(() => {
    if (!joined) return undefined;
    const wanted = new Set(joined.split("|"));
    let latest: FlashEntry | undefined;
    for (const entry of FLASHES.values()) {
      if (!wanted.has(entry.subscriptionId)) continue;
      if (!latest || entry.token > latest.token) latest = entry;
    }
    return latest;
  }, [joined]);
  return useSyncExternalStore(subscribe, getSnapshot, () => undefined);
}
