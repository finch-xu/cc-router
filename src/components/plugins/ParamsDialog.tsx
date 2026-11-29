import { useEffect, useMemo, useRef, useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { RefreshCw } from "lucide-react";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Spinner } from "@/components/Spinner";
import { api } from "@/api/tauri";
import { useT } from "@/i18n";
import { errorText } from "@/lib/errorText";
import { MODEL_RENDER_LIMIT, searchModels } from "@/lib/modelSearch";
import { localized, type LocalizedText } from "@/plugins/manifest";
import { runtime } from "@/runtime";
import { SUBSCRIPTIONS_KEY, useSubscriptions } from "@/hooks/useSubscriptions";
import type { InstalledPlugin, ModelInfo, NotifierDeliveryRecord, RuleParamDecl, RulesDryRunResult, SearchTestResult, SubscriptionDto } from "@/types";

/** Radix SelectItem 不允许 value=""; 可清空下拉用此 sentinel 代表空值 */
const NONE_VALUE = "__none__";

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
                      (() => {
                        const current = typeof value === "string" ? value : "";
                        const allowClear = !required;
                        return (
                          <Select
                            value={current || (allowClear ? NONE_VALUE : "")}
                            onValueChange={(v) => setDraft((prev) => ({ ...prev, [decl.id]: v === NONE_VALUE ? "" : v }))}
                          >
                            <SelectTrigger id={`pg-param-${decl.id}`}>
                              <SelectValue placeholder={t("plugins.params.choose")} />
                            </SelectTrigger>
                            <SelectContent>
                              {allowClear && <SelectItem value={NONE_VALUE}>{t("plugins.params.choose")}</SelectItem>}
                              {VIRTUAL_MODEL_OPTIONS.map((o) => (
                                <SelectItem key={o.value} value={o.value}>
                                  {o.label}
                                </SelectItem>
                              ))}
                            </SelectContent>
                          </Select>
                        );
                      })()
                    ) : decl.type === "enum" ? (
                      (() => {
                        const current = typeof value === "string" ? value : "";
                        const allowClear = !required;
                        return (
                          <Select
                            value={current || (allowClear ? NONE_VALUE : "")}
                            onValueChange={(v) => setDraft((prev) => ({ ...prev, [decl.id]: v === NONE_VALUE ? "" : v }))}
                          >
                            <SelectTrigger id={`pg-param-${decl.id}`}>
                              <SelectValue placeholder={t("plugins.params.choose")} />
                            </SelectTrigger>
                            <SelectContent>
                              {allowClear && <SelectItem value={NONE_VALUE}>{t("plugins.params.choose")}</SelectItem>}
                              {decl.values.map((v) => (
                                <SelectItem key={v} value={v}>
                                  {localized(decl.value_labels?.[v], locale) || v}
                                </SelectItem>
                              ))}
                            </SelectContent>
                          </Select>
                        );
                      })()
                    ) : decl.type === "subscription" ? (
                      (() => {
                        const choices = subscriptionChoices(decl, subscriptions.data ?? []);
                        const current = typeof value === "string" ? value : "";
                        const missing = current !== "" && !choices.some((c) => c.id === current);
                        const allowClear = !!decl.optional;
                        const empty = choices.length === 0 && !missing;
                        return (
                          <>
                            <Select
                              value={current || (allowClear ? NONE_VALUE : "")}
                              disabled={empty}
                              onValueChange={(v) => setDraft((prev) => ({ ...prev, [decl.id]: v === NONE_VALUE ? "" : v }))}
                            >
                              <SelectTrigger id={`pg-param-${decl.id}`}>
                                <SelectValue placeholder={t("plugins.params.choose")} />
                              </SelectTrigger>
                              <SelectContent>
                                {allowClear && <SelectItem value={NONE_VALUE}>{t("plugins.params.choose")}</SelectItem>}
                                {missing && <SelectItem value={current}>{t("plugins.params.subscriptionGone")}</SelectItem>}
                                {choices.map((c) => (
                                  <SelectItem key={c.id} value={c.id}>
                                    {c.display_name}
                                    {c.enabled ? "" : ` (${t("subscriptions.st.off")})`}
                                  </SelectItem>
                                ))}
                              </SelectContent>
                            </Select>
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
                    ) : decl.type === "string" && decl.model_subscription_param ? (
                      (() => {
                        const subId = draft[decl.model_subscription_param];
                        const linkedSub =
                          typeof subId === "string" ? (subscriptions.data ?? []).find((s) => s.id === subId) : undefined;
                        return (
                          <SearchModelField
                            id={`pg-param-${decl.id}`}
                            value={typeof value === "string" ? value : ""}
                            defaultValue={decl.default}
                            subscription={linkedSub}
                            onChange={(next) => setDraft((prev) => ({ ...prev, [decl.id]: next }))}
                          />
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

/** 收集联网搜索模型字段的下拉候选: 订阅已拉取列表 → 示例模型 → 订阅槽位已配模型 → 插件默认模型 */
function collectSubscriptionModels(sub: SubscriptionDto | undefined, defaultValue?: string): ModelInfo[] {
  const byId = new Map<string, ModelInfo>();
  for (const m of sub?.model_cache?.models ?? []) {
    if (m.id && !byId.has(m.id)) byId.set(m.id, m);
  }
  for (const id of sub?.model_discovery.example_models ?? []) {
    if (id && !byId.has(id)) byId.set(id, { id });
  }
  if (sub) {
    for (const id of [sub.model_slots.fable, sub.model_slots.opus, sub.model_slots.sonnet, sub.model_slots.haiku, sub.model_slots.fallback]) {
      if (id && !byId.has(id)) byId.set(id, { id });
    }
  }
  if (defaultValue && !byId.has(defaultValue)) {
    byId.set(defaultValue, { id: defaultValue });
  }
  return [...byId.values()];
}

/**
 * 联网搜索插件的模型字段: 左侧输入框支持随时手写, 右侧下拉从所选订阅的模型列表中搜索点选,
 * 订阅支持 model_discovery 时附带刷新按钮。
 */
function SearchModelField({
  id,
  value,
  defaultValue,
  subscription,
  onChange,
}: {
  id: string;
  value: string;
  defaultValue?: string;
  subscription: SubscriptionDto | undefined;
  onChange: (next: string) => void;
}) {
  const { t } = useT();
  const client = useQueryClient();
  const discovery = useMutation({
    mutationFn: api.refreshModelList,
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: SUBSCRIPTIONS_KEY });
    },
  });
  const resetDiscovery = discovery.reset;
  useEffect(() => {
    resetDiscovery();
  }, [subscription?.id, resetDiscovery]);

  const models = useMemo(() => collectSubscriptionModels(subscription, defaultValue), [subscription, defaultValue]);
  const inList = useMemo(() => models.some((m) => m.id === value), [models, value]);
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const searchInputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!open || !query) return;
    const timer = setTimeout(() => searchInputRef.current?.focus(), 0);
    return () => clearTimeout(timer);
  }, [open, query]);

  const { shown, total } = searchModels(models, query.trim(), inList ? value : "");

  return (
    <>
      <div className="pg-model-row">
        <input
          id={id}
          type="text"
          className="input mono"
          value={value}
          placeholder={defaultValue ?? t("modelSlot.modelIdPh")}
          onChange={(e) => onChange(e.target.value)}
        />
        <Select
          value={inList ? value : ""}
          disabled={models.length === 0}
          onValueChange={(v) => {
            if (v) onChange(v);
          }}
          onOpenChange={(next) => {
            setOpen(next);
            if (next) {
              setQuery("");
              setTimeout(() => searchInputRef.current?.focus(), 0);
            }
          }}
        >
          <SelectTrigger
            className="w-auto shrink-0"
            aria-label={t("plugins.params.pickModel")}
            title={models.length === 0 ? (subscription ? t("modelSlot.searchNoResult") : t("customModels.selectSubscription")) : undefined}
          >
            <span>{t("plugins.params.pickModel")}</span>
          </SelectTrigger>
          <SelectContent
            align="end"
            className="w-[320px] max-w-[85vw]"
            header={
              <input
                ref={searchInputRef}
                className="input"
                style={{ fontSize: 12, padding: "6px 10px" }}
                placeholder={t("modelSlot.searchPlaceholder")}
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key !== "Escape") e.stopPropagation();
                }}
              />
            }
          >
            {shown.map((m) => (
              <SelectItem key={m.id} value={m.id} className="font-mono">
                {m.display_name || m.id}
              </SelectItem>
            ))}
            {total > MODEL_RENDER_LIMIT && (
              <div style={{ padding: "8px 10px", fontSize: 12, color: "var(--ink-4)" }}>
                {t("modelSlot.moreResults", { count: total - MODEL_RENDER_LIMIT })}
              </div>
            )}
            {shown.length === 0 && (
              <div style={{ padding: "8px 10px", fontSize: 12, color: "var(--ink-4)" }}>
                {t("modelSlot.searchNoResult")}
              </div>
            )}
          </SelectContent>
        </Select>
        {subscription?.model_discovery.enabled && (
          <button
            type="button"
            className="btn sm pg-model-refresh"
            title={t("customModels.discover")}
            aria-label={t("customModels.discover")}
            disabled={discovery.isPending}
            onClick={() => discovery.mutate(subscription.id)}
          >
            <RefreshCw size={13} className={discovery.isPending ? "spin" : undefined} aria-hidden />
          </button>
        )}
      </div>
      {(discovery.isError || discovery.data?.kind === "manual_fallback") && (
        <div className="pg-param-hint" role="status">
          {t("customModels.discoveryFallback")}
        </div>
      )}
    </>
  );
}
