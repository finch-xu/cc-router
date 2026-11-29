import { useEffect, useState } from "react";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Spinner } from "@/components/Spinner";
import { api } from "@/api/tauri";
import { useT } from "@/i18n";
import { errorText } from "@/lib/errorText";
import { localized, type LocalizedText } from "@/plugins/manifest";
import { runtime } from "@/runtime";
import { useSubscriptions } from "@/hooks/useSubscriptions";
import type { InstalledPlugin, NotifierDeliveryRecord, RuleParamDecl, RulesDryRunResult, SearchTestResult, SubscriptionDto } from "@/types";

const VIRTUAL_MODEL_OPTIONS = [
  { value: "fable", label: "model-fable" },
  { value: "opus", label: "model-opus" },
  { value: "sonnet", label: "model-sonnet" },
  { value: "haiku", label: "model-haiku" },
  { value: "fallback", label: "model-fallback" },
];

/** 声明里的默认值 (订阅 / 密钥类参数没有默认值) */
function declDefault(decl: RuleParamDecl): string | number | boolean | undefined {
  return "default" in decl ? decl.default : undefined;
}

/** 订阅参数能选的订阅: Anthropic 透传 (api_key + 非 systemone), 且厂商在插件允许的范围内 */
function subscriptionChoices(decl: Extract<RuleParamDecl, { type: "subscription" }>, subs: SubscriptionDto[]): SubscriptionDto[] {
  const providers = decl.providers ?? [];
  return subs.filter(
    (s) => s.auth_type === "api_key" && s.endpoint_protocol !== "systemone" && (providers.length === 0 || providers.includes(s.provider_id)),
  );
}

function initialDraft(plugin: InstalledPlugin | null): Record<string, string | boolean> {
  const out: Record<string, string | boolean> = {};
  if (!plugin?.param_decls) return out;
  for (const decl of plugin.param_decls) {
    if (decl.type === "secret") {
      // secret 永不回显明文, 始终从空输入开始; 留空保存时后端保留已有密文
      out[decl.id] = "";
      continue;
    }
    const raw = plugin.params?.[decl.id] ?? declDefault(decl);
    if (decl.type === "bool") {
      out[decl.id] = typeof raw === "boolean" ? raw : false;
    } else if (raw !== undefined && raw !== null) {
      out[decl.id] = String(raw);
    } else {
      out[decl.id] = "";
    }
  }
  return out;
}

function buildPayload(
  decls: RuleParamDecl[],
  draft: Record<string, string | boolean>,
  clearedSecrets: Record<string, boolean>,
): { ok: true; data: Record<string, unknown> } | { ok: false; field: string } {
  const data: Record<string, unknown> = {};
  for (const decl of decls) {
    const v = draft[decl.id];
    if (decl.type === "bool") {
      data[decl.id] = Boolean(v);
      continue;
    }
    const text = typeof v === "string" ? v.trim() : "";
    if (decl.type === "secret") {
      if (clearedSecrets[decl.id]) {
        data[decl.id] = null;
      } else if (text) {
        data[decl.id] = text;
      }
      // 留空且未点清除 → 不传该键, 后端保留原密文
      continue;
    }
    if (!text) {
      data[decl.id] = null;
      continue;
    }
    if (decl.type === "number") {
      const n = Number(text);
      if (!Number.isFinite(n)) return { ok: false, field: decl.id };
      data[decl.id] = n;
    } else {
      data[decl.id] = text;
    }
  }
  return { ok: true, data };
}

function pluginName(p: InstalledPlugin, locale: string): string {
  const m = p.manifest as { name?: LocalizedText } | null;
  return localized(m?.name, locale) || p.id;
}

/**
 * 规则 / 通知插件的参数设置对话框: 按插件声明的 `param_decls` 动态生成表单, 保存后由 Rust 按类型校验。
 * 通知插件额外支持测试推送与最近发送记录查看。
 * `promptEnable`: 用户尝试启用缺参的插件时打开, 顶部给出提示并提供「保存并启用」。
 */
export function ParamsDialog({
  plugin,
  promptEnable = false,
  onClose,
}: {
  plugin: InstalledPlugin | null;
  promptEnable?: boolean;
  onClose: () => void;
}) {
  const { t, locale } = useT();
  const isDesktop = runtime.kind === "desktop";
  const isNotifier = plugin?.plugin_type === "notifier";
  const isRules = plugin?.plugin_type === "rules";
  const isSearch = plugin?.plugin_type === "search";
  const subscriptions = useSubscriptions();
  const [searchTest, setSearchTest] = useState<SearchTestResult | null>(null);
  const secretsSet = new Set(plugin?.secret_params_set ?? []);
  const [draft, setDraft] = useState<Record<string, string | boolean>>({});
  const [clearedSecrets, setClearedSecrets] = useState<Record<string, boolean>>({});
  const [busy, setBusy] = useState(false);
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<NotifierDeliveryRecord | null>(null);
  const [deliveries, setDeliveries] = useState<NotifierDeliveryRecord[]>([]);
  const [dryRunning, setDryRunning] = useState(false);
  const [dryRunResult, setDryRunResult] = useState<RulesDryRunResult | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setDraft(initialDraft(plugin));
    setClearedSecrets({});
    setError(null);
    setBusy(false);
    setTesting(false);
    setTestResult(null);
    setDryRunning(false);
    setDryRunResult(null);
    setSearchTest(null);
    if (plugin && plugin.plugin_type === "notifier") {
      api.listNotifierDeliveries(plugin.id).then(setDeliveries).catch(() => setDeliveries([]));
    } else {
      setDeliveries([]);
    }
  }, [plugin]);

  const decls = plugin?.param_decls ?? [];

  async function submit(andEnable: boolean) {
    if (!plugin) return;
    const built = buildPayload(decls, draft, clearedSecrets);
    if (!built.ok) {
      setError(t("plugins.params.invalidNumber", { field: built.field }));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await api.setPluginParams(plugin.id, built.data);
      if (andEnable && !plugin.enabled && isDesktop) {
        await api.enablePlugin(plugin.id);
      }
      onClose();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  }

  async function saveAndTest() {
    if (!plugin || !isNotifier || !isDesktop) return;
    const built = buildPayload(decls, draft, clearedSecrets);
    if (!built.ok) {
      setError(t("plugins.params.invalidNumber", { field: built.field }));
      return;
    }
    setTesting(true);
    setError(null);
    setTestResult(null);
    try {
      await api.setPluginParams(plugin.id, built.data);
      const rec = await api.testNotifierPlugin(plugin.id);
      setTestResult(rec);
      const list = await api.listNotifierDeliveries(plugin.id).catch(() => []);
      setDeliveries(list);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setTesting(false);
    }
  }

  async function saveAndTestSearch() {
    if (!plugin || !isSearch || !isDesktop) return;
    const built = buildPayload(decls, draft, clearedSecrets);
    if (!built.ok) {
      setError(t("plugins.params.invalidNumber", { field: built.field }));
      return;
    }
    setTesting(true);
    setError(null);
    setSearchTest(null);
    try {
      await api.setPluginParams(plugin.id, built.data);
      setSearchTest(await api.testSearchPlugin(plugin.id));
    } catch (e) {
      setError(errorText(e));
    } finally {
      setTesting(false);
    }
  }

  async function runDryRun() {
    if (!plugin || !isRules) return;
    const built = buildPayload(decls, draft, clearedSecrets);
    if (!built.ok) {
      setError(t("plugins.params.invalidNumber", { field: built.field }));
      return;
    }
    setDryRunning(true);
    setError(null);
    try {
      const res = await api.dryRunRulesPlugin(plugin.id, built.data, 50);
      setDryRunResult(res);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setDryRunning(false);
    }
  }

  const eventLabel = (ev: string) => {
    const key = `notify.event.${ev}`;
    const label = t(key);
    return label === key ? ev : label;
  };

  return (
    <Dialog open={!!plugin} onOpenChange={(v) => !v && !busy && !testing && onClose()}>
      <DialogContent className="cc-dialog">
        {plugin && (
          <>
            <DialogHeader>
              <DialogTitle>{t("plugins.params.title", { name: pluginName(plugin, locale) })}</DialogTitle>
              <DialogDescription>
                {isNotifier ? t("plugins.params.notifierDesc") : isSearch ? t("plugins.params.searchDesc") : t("plugins.params.desc")}
              </DialogDescription>
            </DialogHeader>

            {promptEnable && <div className="pg-alert warn">{t("plugins.params.requiredBeforeEnable")}</div>}

            <div className="pg-params-form">
              {decls.map((decl) => {
                const label = localized(decl.label, locale) || decl.id;
                const required =
                  decl.type === "secret" || decl.type === "subscription" ? !decl.optional : !decl.optional && declDefault(decl) === undefined;
                const value = draft[decl.id];
                if (decl.type === "bool") {
                  return (
                    <label key={decl.id} className="pg-param-bool">
                      <input
                        type="checkbox"
                        checked={Boolean(value)}
                        onChange={(e) => setDraft((prev) => ({ ...prev, [decl.id]: e.target.checked }))}
                      />
                      <span>{label}</span>
                    </label>
                  );
                }
                const hasSavedSecret = decl.type === "secret" && secretsSet.has(decl.id) && !clearedSecrets[decl.id];
                return (
                  <div key={decl.id} className="pg-param-row">
                    <label className="pg-param-label" htmlFor={`pg-param-${decl.id}`}>
                      <span>{label}</span>
                      {required && <span className="pg-param-req">{t("plugins.params.required")}</span>}
                      {hasSavedSecret && <span className="pg-badge ok">{t("plugins.params.secretSaved")}</span>}
                    </label>
                    {decl.type === "virtual_model" ? (
                      <select
                        id={`pg-param-${decl.id}`}
                        className="input"
                        value={typeof value === "string" ? value : ""}
                        onChange={(e) => setDraft((prev) => ({ ...prev, [decl.id]: e.target.value }))}
                      >
                        {required && <option value="">{t("plugins.params.choose")}</option>}
                        {VIRTUAL_MODEL_OPTIONS.map((o) => (
                          <option key={o.value} value={o.value}>
                            {o.label}
                          </option>
                        ))}
                      </select>
                    ) : decl.type === "enum" ? (
                      <select
                        id={`pg-param-${decl.id}`}
                        className="input"
                        value={typeof value === "string" ? value : ""}
                        onChange={(e) => setDraft((prev) => ({ ...prev, [decl.id]: e.target.value }))}
                      >
                        {required && <option value="">{t("plugins.params.choose")}</option>}
                        {decl.values.map((v) => (
                          <option key={v} value={v}>
                            {localized(decl.value_labels?.[v], locale) || v}
                          </option>
                        ))}
                      </select>
                    ) : decl.type === "subscription" ? (
                      (() => {
                        const choices = subscriptionChoices(decl, subscriptions.data ?? []);
                        const current = typeof value === "string" ? value : "";
                        const missing = current !== "" && !choices.some((c) => c.id === current);
                        return (
                          <>
                            <select
                              id={`pg-param-${decl.id}`}
                              className="input"
                              value={current}
                              onChange={(e) => setDraft((prev) => ({ ...prev, [decl.id]: e.target.value }))}
                            >
                              <option value="">{t("plugins.params.choose")}</option>
                              {missing && <option value={current}>{t("plugins.params.subscriptionGone")}</option>}
                              {choices.map((c) => (
                                <option key={c.id} value={c.id}>
                                  {c.display_name}
                                  {c.enabled ? "" : ` (${t("subscriptions.st.off")})`}
                                </option>
                              ))}
                            </select>
                            {choices.length === 0 && (
                              <div className="pg-param-hint">
                                {decl.providers?.length
                                  ? t("plugins.params.noSubscriptionFor", { providers: decl.providers.join(", ") })
                                  : t("plugins.params.noPassthroughSubscription")}
                              </div>
                            )}
                          </>
                        );
                      })()
                    ) : decl.type === "secret" ? (
                      <div className="pg-secret-row">
                        <input
                          id={`pg-param-${decl.id}`}
                          type="password"
                          autoComplete="off"
                          className="input"
                          value={typeof value === "string" ? value : ""}
                          placeholder={hasSavedSecret ? t("plugins.params.secretKeepHint") : undefined}
                          onChange={(e) => {
                            const next = e.target.value;
                            setDraft((prev) => ({ ...prev, [decl.id]: next }));
                            if (next) setClearedSecrets((prev) => ({ ...prev, [decl.id]: false }));
                          }}
                        />
                        {hasSavedSecret && decl.optional && (
                          <button
                            type="button"
                            className="btn sm"
                            onClick={() => {
                              setDraft((prev) => ({ ...prev, [decl.id]: "" }));
                              setClearedSecrets((prev) => ({ ...prev, [decl.id]: true }));
                            }}
                          >
                            {t("plugins.params.clearSecret")}
                          </button>
                        )}
                      </div>
                    ) : (
                      <>
                        <input
                          id={`pg-param-${decl.id}`}
                          type={decl.type === "number" ? "number" : decl.type === "base_url" ? "url" : "text"}
                          step={decl.type === "number" ? "any" : undefined}
                          className="input"
                          value={typeof value === "string" ? value : ""}
                          placeholder={declDefault(decl) !== undefined ? String(declDefault(decl)) : undefined}
                          onChange={(e) => setDraft((prev) => ({ ...prev, [decl.id]: e.target.value }))}
                        />
                        {decl.type === "base_url" && (
                          <div className="pg-param-hint">{t("plugins.params.baseUrlHint")}</div>
                        )}
                      </>
                    )}
                  </div>
                );
              })}
            </div>

            {testResult && (
              <div className={testResult.ok ? "pg-alert info" : "pg-alert err"}>
                {testResult.ok
                  ? t("plugins.notifier.testOk", { status: testResult.http_status ?? 200 })
                  : t("plugins.notifier.testFailed", { error: testResult.error ?? `HTTP ${testResult.http_status ?? "?"}` })}
              </div>
            )}

            {searchTest && (
              <div className={searchTest.ok ? "pg-alert info" : "pg-alert err"}>
                {searchTest.ok
                  ? t("plugins.search.testOk", { n: searchTest.results, s: (searchTest.latency_ms / 1000).toFixed(1) })
                  : t("plugins.search.testFailed", { error: searchTest.error ?? "?" })}
                {searchTest.samples.length > 0 && (
                  <ul className="pg-issues">
                    {searchTest.samples.map(([title, url]) => (
                      <li key={url}>
                        {title} <span className="mono">{url}</span>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            )}

            {isNotifier && deliveries.length > 0 && (
              <div className="pg-deliveries">
                <div className="pg-deliveries-title">{t("plugins.notifier.recentDeliveries")}</div>
                <ul className="pg-deliveries-list">
                  {deliveries.slice(0, 6).map((d, idx) => (
                    <li key={`${d.timestamp_ms}-${idx}`}>
                      <span className="pg-deliv-time mono">{new Date(d.timestamp_ms).toLocaleTimeString()}</span>
                      <span className="pg-deliv-ev">{eventLabel(d.event)}</span>
                      <span className={d.ok ? "pg-badge ok" : "pg-badge err"}>
                        {d.ok ? `OK ${d.http_status ?? ""}`.trim() : (d.error ?? `HTTP ${d.http_status ?? "?"}`)}
                      </span>
                    </li>
                  ))}
                </ul>
              </div>
            )}

            {isRules && dryRunResult && (
              <div className="pg-deliveries">
                <div className="pg-deliveries-title">
                  {dryRunResult.total_checked === 0
                    ? t("plugins.dryRun.empty")
                    : t("plugins.dryRun.summary", {
                        total: dryRunResult.total_checked,
                        matched: dryRunResult.matched_count,
                        unknown: dryRunResult.unknown_count,
                      })}
                </div>
                {dryRunResult.rule_counts.length > 0 && dryRunResult.total_checked > 0 && (
                  <div className="pg-tags" style={{ marginBottom: 8 }}>
                    {dryRunResult.rule_counts.map((rc) => (
                      <span key={rc.rule_id} className="pg-tag">
                        <code>{rc.rule_id}</code> · {t("plugins.dryRun.matched")} {rc.matched}
                        {rc.unknown > 0 ? ` · ${t("plugins.dryRun.unknown")} ${rc.unknown}` : ""}
                      </span>
                    ))}
                  </div>
                )}
                {dryRunResult.samples.length > 0 && (
                  <ul className="pg-deliveries-list">
                    {dryRunResult.samples.slice(0, 6).map((s) => (
                      <li key={s.request_id}>
                        <span className="pg-deliv-time mono">{new Date(s.timestamp_ms).toLocaleTimeString()}</span>
                        <span className="pg-deliv-ev">
                          <code>{s.virtual_model}</code> · {s.purpose}
                          {s.redirect_to ? ` → ${t("plugins.dryRun.redirect", { target: `model-${s.redirect_to}` })}` : ""}
                          {s.rejected ? ` · ${t("plugins.dryRun.rejected")}` : ""}
                          {s.unknown_fields.length > 0
                            ? ` (${t("plugins.dryRun.unknownFields", { fields: s.unknown_fields.join(", ") })})`
                            : ""}
                        </span>
                        <span className={s.status === "matched" ? "pg-badge ok" : "pg-badge warn"}>
                          {s.status === "matched" ? s.matched_rules.join(", ") : t("plugins.dryRun.unknown")}
                        </span>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            )}

            {error && <div className="pg-alert err">{error}</div>}

            <DialogFooter>
              {isRules && (
                <button className="btn" type="button" onClick={() => void runDryRun()} disabled={busy || testing || dryRunning}>
                  {dryRunning && <Spinner />}
                  {t("plugins.dryRun.btn")}
                </button>
              )}
              {isSearch && isDesktop && (
                <button className="btn" type="button" onClick={() => void saveAndTestSearch()} disabled={busy || testing || dryRunning}>
                  {testing && <Spinner />}
                  {t("plugins.search.test")}
                </button>
              )}
              {isNotifier && isDesktop && (
                <button className="btn" type="button" onClick={() => void saveAndTest()} disabled={busy || testing || dryRunning}>
                  {testing && <Spinner />}
                  {t("plugins.notifier.sendTest")}
                </button>
              )}
              <button className="btn" type="button" onClick={onClose} disabled={busy || testing || dryRunning}>
                {t("common.cancel")}
              </button>
              {decls.length > 0 && (
                <button className={promptEnable && !plugin.enabled && isDesktop ? "btn" : "btn primary"} type="button" onClick={() => void submit(false)} disabled={busy || testing || dryRunning}>
                  {busy && <Spinner />}
                  {t("common.save")}
                </button>
              )}
              {!plugin.enabled && isDesktop && (
                <button className="btn primary" type="button" onClick={() => void submit(true)} disabled={busy || testing || dryRunning}>
                  {busy && <Spinner />}
                  {t("plugins.params.saveAndEnable")}
                </button>
              )}
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}
