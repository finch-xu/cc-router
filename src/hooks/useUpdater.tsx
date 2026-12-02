import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { runtime } from "@/runtime";
import {
  isAppImageRuntime,
  isLinuxPlatform,
  manifestUrlForSource,
  relaunchApp,
} from "@/lib/updater";
import { api } from "@/api/tauri";
import { useSettings } from "@/hooks/useSettings";
import type { UpdaterProgressEvent } from "@/types";
import { version as PKG_VERSION } from "../../package.json";
import { errorText } from "@/lib/errorText";

export type UpdaterStatus =
  | "idle"
  | "checking"
  | "up_to_date"
  | "available"
  | "downloading"
  | "ready"
  | "error";

export interface UpdaterProgress {
  downloaded: number;
  total: number | null;
}

/**
 * 区分两种检测结果:
 * - auto: Rust 自定义 command 完整流程 (下载 + 验签 + 安装)
 * - manual: 仅检测到新版,需用户手动下载 (Linux deb 唯一情况)
 */
export type DetectedUpdate =
  | { kind: "auto"; version: string; body?: string }
  | { kind: "manual"; version: string; body?: string };

export interface UpdaterState {
  status: UpdaterStatus;
  detected: DetectedUpdate | null;
  progress: UpdaterProgress | null;
  errorMessage: string | null;
  check: () => Promise<void>;
  install: () => Promise<void>;
  restart: () => Promise<void>;
  dismiss: () => void;
}

interface UpdaterScheduleMeta {
  statusRef: { current: UpdaterStatus };
  lastCheckedAtRef: { current: number };
}

const UpdaterContext = createContext<UpdaterState | null>(null);
const UpdaterScheduleContext = createContext<UpdaterScheduleMeta | null>(null);

const PROGRESS_EVENT = "updater://progress";

/** 定时自动检查间隔 (12 小时)。 */
const AUTO_CHECK_INTERVAL_MS = 12 * 60 * 60 * 1000;
/**
 * 挂钟心跳间隔 (15 分钟)。
 * 用「挂钟时间差 + 短周期心跳」而非直接 setInterval(12h):
 * 1) 电脑合盖休眠期间计时器会被系统挂起, 唤醒后挂钟差值仍能准时触发;
 * 2) 手动检查会刷新 lastCheckedAtRef, 自然顺延下一次自动检查;
 * 3) React effect 重建不会重置 12h 倒计时。
 */
const AUTO_CHECK_POLL_MS = 15 * 60 * 1000;

export function UpdaterProvider({ children }: { children: ReactNode }) {
  const { data: settings } = useSettings();
  const [status, setStatus] = useState<UpdaterStatus>("idle");
  const [detected, setDetected] = useState<DetectedUpdate | null>(null);
  const [progress, setProgress] = useState<UpdaterProgress | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const statusRef = useRef<UpdaterStatus>("idle");
  const lastCheckedAtRef = useRef<number>(Date.now());
  const downloadedRef = useRef(0);
  const totalRef = useRef<number | null>(null);
  const rafIdRef = useRef<number | null>(null);

  const updateStatus = useCallback((next: UpdaterStatus) => {
    statusRef.current = next;
    setStatus(next);
  }, []);

  const flushProgress = useCallback(() => {
    rafIdRef.current = null;
    setProgress({ downloaded: downloadedRef.current, total: totalRef.current });
  }, []);

  const scheduleProgressFlush = useCallback(() => {
    if (rafIdRef.current === null) {
      rafIdRef.current = requestAnimationFrame(flushProgress);
    }
  }, [flushProgress]);

  // 监听 Rust 推送的下载进度
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    void (async () => {
      const fn = await runtime.listen<UpdaterProgressEvent>(PROGRESS_EVENT, (e) => {
        const payload = e.payload;
        if (payload.phase === "started") {
          totalRef.current = payload.content_length ?? null;
          downloadedRef.current = 0;
          scheduleProgressFlush();
        } else if (payload.phase === "progress") {
          downloadedRef.current += payload.chunk_length;
          scheduleProgressFlush();
        } else if (payload.phase === "finished") {
          if (rafIdRef.current !== null) {
            cancelAnimationFrame(rafIdRef.current);
            rafIdRef.current = null;
          }
          setProgress({
            downloaded: downloadedRef.current,
            total: totalRef.current,
          });
        }
      });
      if (cancelled) {
        fn();
      } else {
        unlisten = fn;
      }
    })();
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [scheduleProgressFlush]);

  const check = useCallback(async () => {
    lastCheckedAtRef.current = Date.now();
    updateStatus("checking");
    setErrorMessage(null);
    try {
      const linux = isLinuxPlatform();
      if (linux && !(await isAppImageRuntime())) {
        const manual = await fetchManifestForManualCompare(
          manifestUrlForSource(settings?.update_source ?? null),
        );
        if (manual) {
          setDetected(manual);
          updateStatus("available");
        } else {
          setDetected(null);
          updateStatus("up_to_date");
        }
        return;
      }

      const info = await api.checkForUpdate();
      if (!info) {
        setDetected(null);
        updateStatus("up_to_date");
        return;
      }
      setDetected({
        kind: "auto",
        version: info.version,
        body: info.body,
      });
      updateStatus("available");
    } catch (e) {
      console.warn("[updater] check failed", e);
      setErrorMessage(errorText(e));
      updateStatus("error");
    }
  }, [settings?.update_source, updateStatus]);

  const install = useCallback(async () => {
    if (!detected || detected.kind !== "auto") return;
    updateStatus("downloading");
    downloadedRef.current = 0;
    totalRef.current = null;
    setProgress({ downloaded: 0, total: null });
    try {
      // Rust 端跑 download_and_install,进度通过 PROGRESS_EVENT 推送(上面 useEffect 监听)
      // 解压安装但 *不* 自动重启,留给用户决定时机 (cc-router 是常驻代理)
      await api.downloadInstallUpdate();
      updateStatus("ready");
    } catch (e) {
      console.warn("[updater] install failed", e);
      setErrorMessage(errorText(e));
      updateStatus("error");
    }
  }, [detected, updateStatus]);

  const restart = useCallback(async () => {
    try {
      await relaunchApp();
    } catch (e) {
      console.warn("[updater] relaunch failed", e);
    }
  }, []);

  const dismiss = useCallback(() => {
    updateStatus("idle");
    setProgress(null);
    setErrorMessage(null);
  }, [updateStatus]);

  useEffect(
    () => () => {
      if (rafIdRef.current !== null) {
        cancelAnimationFrame(rafIdRef.current);
      }
    },
    [],
  );

  // 托盘菜单的「检查更新」一项在有新版本时换成「有新版本 vX · 查看」。
  // 检测结果只在前端有 (Linux deb 的手动比对也在这里), 所以由前端推给托盘。
  const detectedVersion = detected?.version ?? null;
  useEffect(() => {
    if (runtime.kind !== "desktop") return;
    api.setTrayUpdate(detectedVersion).catch(() => {});
  }, [detectedVersion]);

  const value = useMemo<UpdaterState>(
    () => ({
      status,
      detected,
      progress,
      errorMessage,
      check,
      install,
      restart,
      dismiss,
    }),
    [status, detected, progress, errorMessage, check, install, restart, dismiss],
  );

  const scheduleMeta = useMemo<UpdaterScheduleMeta>(
    () => ({ statusRef, lastCheckedAtRef }),
    [],
  );

  return (
    <UpdaterScheduleContext.Provider value={scheduleMeta}>
      <UpdaterContext.Provider value={value}>{children}</UpdaterContext.Provider>
    </UpdaterScheduleContext.Provider>
  );
}

export function useUpdater(): UpdaterState {
  const ctx = useContext(UpdaterContext);
  if (!ctx) {
    throw new Error("useUpdater must be used within UpdaterProvider");
  }
  return ctx;
}

/**
 * 自动检查更新: 启动时检查一次, 之后每 12 小时定时静默复查一次
 * (settings.auto_check_updates 关闭时跳过启动检查并停止定时器)。
 *
 * - 启动判定等设置加载完后至多执行一次 (带入正确的 update_source)。
 * - 定时检查基于挂钟时间差 (15 分钟心跳), 仅在 idle / up_to_date / error
 *   状态下触发, 绝不打断正在检查、下载、待重启或已发现新版本的状态。
 */
export function useUpdaterAutoCheck() {
  const { check } = useUpdater();
  const scheduleMeta = useContext(UpdaterScheduleContext);
  const { data: settings } = useSettings();
  const decidedRef = useRef(false);
  const checkRef = useRef(check);
  checkRef.current = check;

  useEffect(() => {
    if (!settings || decidedRef.current) return;
    decidedRef.current = true;
    if (!settings.auto_check_updates) return;
    void check();
  }, [settings, check]);

  const autoCheckEnabled = settings?.auto_check_updates === true;
  useEffect(() => {
    if (!autoCheckEnabled || !scheduleMeta) return;
    const id = window.setInterval(() => {
      const current = scheduleMeta.statusRef.current;
      if (
        current === "checking" ||
        current === "downloading" ||
        current === "ready" ||
        current === "available"
      ) {
        return;
      }
      if (Date.now() - scheduleMeta.lastCheckedAtRef.current < AUTO_CHECK_INTERVAL_MS) {
        return;
      }
      void checkRef.current();
    }, AUTO_CHECK_POLL_MS);
    return () => {
      window.clearInterval(id);
    };
  }, [autoCheckEnabled, scheduleMeta]);
}

async function fetchManifestForManualCompare(
  manifestUrl: string,
): Promise<DetectedUpdate | null> {
  try {
    const resp = await fetch(manifestUrl, { cache: "no-store" });
    if (!resp.ok) return null;
    const manifest = (await resp.json()) as { version: string; notes?: string };
    if (!isNewer(manifest.version, PKG_VERSION)) return null;
    return { kind: "manual", version: manifest.version, body: manifest.notes };
  } catch (e) {
    console.warn("[updater] manual manifest fetch failed", e);
    return null;
  }
}

function isNewer(a: string, b: string): boolean {
  const pa = a.split(".").map((n) => parseInt(n, 10) || 0);
  const pb = b.split(".").map((n) => parseInt(n, 10) || 0);
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const x = pa[i] ?? 0;
    const y = pb[i] ?? 0;
    if (x > y) return true;
    if (x < y) return false;
  }
  return false;
}
