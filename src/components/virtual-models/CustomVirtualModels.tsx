/**
 * 自定义虚拟模型 (设计稿: design/virtual-models-v1.html)
 *
 * 列表是卡片: 一张卡回答「客户端写什么 → 按什么顺序去哪 → 现在好不好」。
 * 编辑器是左表单 + 右侧实时预览, 线路平铺、拖动排序。
 */
import { useId, useMemo, useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import {
  DndContext,
  KeyboardSensor,
  PointerSensor,
  closestCenter,
  useSensor,
  useSensors,
  type DragEndEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  arrayMove,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { useNavigate } from "react-router";
import {
  ArrowLeft,
  ArrowRight,
  Check,
  Copy,
  ExternalLink,
  Globe,
  Plug,
  Power,
  GripVertical,
  Info,
  Laptop,
  ListOrdered,
  Pencil,
  Pin,
  Plus,
  RefreshCw,
  Route,
  Search,
  Shuffle,
  Trash2,
} from "lucide-react";
import { ModelSelect } from "@/components/ModelSlotPicker";
import { ProviderLogo } from "@/components/ProviderLogo";
import { stateLabel } from "@/components/StatusBadge";
import { statusOf, type StatusKind } from "@/components/subscriptions/subscriptionView";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api } from "@/api/tauri";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { useRouteFlashState } from "@/hooks/useRouteFlash";
import { useBreakdown } from "@/hooks/useStatistics";
import { usePluginVirtualModels } from "@/hooks/usePlugins";
import { errorText } from "@/lib/errorText";
import { localized } from "@/plugins/manifest";
import { SUBSCRIPTIONS_KEY, SUBSCRIPTION_DETAIL_KEY } from "@/hooks/useSubscriptions";
import { CUSTOM_VIRTUAL_MODELS_KEY, useCustomVirtualModels } from "@/hooks/useVirtualModels";
import { useT, type TFunction } from "@/i18n";
import { MODE_LABEL_KEY, VM_ORDER } from "@/lib/virtualModels";
import { runtime } from "@/runtime";
import type {
  BreakdownDto,
  CustomVirtualModelDto,
  PluginVirtualModelDto,
  CustomVirtualModelInput,
  CustomVirtualModelName,
  CustomVirtualModelTarget,
  RoutingMode,
  SubscriptionDto,
} from "@/types";
import "./custom-models.css";

const NAME_PREFIX = "model-";
const NAME_RE = /^model-[a-z0-9]+(?:-[a-z0-9]+)*$/;
const MODES: RoutingMode[] = ["sequential", "round_robin", "sticky"];
const MODE_ICON: Record<RoutingMode, typeof ListOrdered> = {
  sequential: ListOrdered,
  round_robin: Shuffle,
  sticky: Pin,
};

/** 编辑中的线路: 带一个稳定 key 供拖动排序 (订阅 id 可能为空或被改) */
interface Draft extends CustomVirtualModelTarget {
  key: string;
}
let draftSeq = 0;
const draftOf = (target?: CustomVirtualModelTarget): Draft => ({
  key: `t${++draftSeq}`,
  subscription_id: target?.subscription_id ?? "",
  upstream_model_id: target?.upstream_model_id ?? "",
});

export function CustomVirtualModels({ subscriptions }: { subscriptions: SubscriptionDto[] }) {
  const { t } = useT();
  const query = useCustomVirtualModels();
  const queryClient = useQueryClient();
  const today = useBreakdown("today", "virtual_model");
  const [editor, setEditor] = useState<"new" | CustomVirtualModelDto | null>(null);
  const [remove, setRemove] = useState<CustomVirtualModelDto | null>(null);
  const [search, setSearch] = useState("");
  const [origin, setOrigin] = useState<"all" | "mine" | "plugin">("all");
  const [copyFeedback, setCopyFeedback] = useState("");
  const pluginModels = usePluginVirtualModels();
  const eligible = subscriptions.filter((sub) => sub.endpoint_protocol !== "systemone");
  const byId = useMemo(() => new Map(subscriptions.map((sub) => [sub.id, sub])), [subscriptions]);
  const stats = useMemo(() => new Map((today.data ?? []).map((row) => [row.key, row])), [today.data]);
  function refresh() {
    void queryClient.invalidateQueries({ queryKey: CUSTOM_VIRTUAL_MODELS_KEY });
    void queryClient.invalidateQueries({ queryKey: SUBSCRIPTIONS_KEY });
    void queryClient.invalidateQueries({ queryKey: SUBSCRIPTION_DETAIL_KEY });
  }
  const deletion = useMutation({
    mutationFn: api.deleteCustomVirtualModel,
    onSuccess: () => { setRemove(null); refresh(); },
  });
  async function copy(name: string) {
    try {
      await runtime.copyText(name);
      setCopyFeedback(t("customModels.copied", { name }));
    } catch {
      setCopyFeedback(t("customModels.manualCopy", { name }));
    }
  }

  if (editor) return (
    <ModelEditor model={editor === "new" ? undefined : editor} subscriptions={eligible}
      knownNames={(query.data ?? []).map((model) => model.name)}
      onClose={() => setEditor(null)} onSaved={() => { setEditor(null); refresh(); }} />
  );

  const needle = search.trim().toLowerCase();
  const models = origin === "plugin" ? [] : (query.data ?? []).filter((model) => !needle || model.name.includes(needle) ||
    model.targets.some((target) => target.upstream_model_id.toLowerCase().includes(needle) ||
      (byId.get(target.subscription_id)?.display_name ?? "").toLowerCase().includes(needle)));
  const allPluginModels = pluginModels.data ?? [];
  const plugins = origin === "mine" ? [] : allPluginModels.filter((p) => !needle || p.name.includes(needle) ||
    (p.model ?? "").toLowerCase().includes(needle) ||
    (byId.get(p.key_subscription_id ?? "")?.display_name ?? "").toLowerCase().includes(needle));
  const canCreate = eligible.length > 0 && !query.isPending && !query.isError;
  const noMatch = query.data && models.length === 0 && plugins.length === 0 && (needle || origin !== "all");

  return (
    <section className="cvm-page">
      <div className="cvm-toolbar">
        <label className="cvm-search">
          <Search size={14} aria-hidden />
          <input value={search} placeholder={t("customModels.search")} aria-label={t("customModels.search")}
            onChange={(event) => setSearch(event.target.value)} />
        </label>
        {allPluginModels.length > 0 && (
          <div className="cvm-chips" role="tablist" aria-label={t("customModels.filter")}>
            {(["all", "mine", "plugin"] as const).map((key) => (
              <button key={key} type="button" role="tab" aria-selected={origin === key}
                className={`cvm-chip${origin === key ? " on" : ""}`} onClick={() => setOrigin(key)}>
                {key === "plugin" && <Plug size={12} aria-hidden />}
                {t(`customModels.origin.${key}`)}
                <b>{key === "all" ? (query.data?.length ?? 0) + allPluginModels.length
                  : key === "mine" ? query.data?.length ?? 0 : allPluginModels.length}</b>
              </button>
            ))}
          </div>
        )}
        <button type="button" className="btn primary" onClick={() => setEditor("new")} disabled={!canCreate}>
          <Plus size={15} aria-hidden />{t("customModels.new")}
        </button>
      </div>

      <div className="cvm-usage">
        <Info size={15} aria-hidden />
        <span>{t("customModels.usageLead")} <code>model-coder</code></span>
      </div>

      {eligible.length === 0 && <p className="field-hint">{t("customModels.noSubscriptions")}</p>}
      {query.isPending && <p className="field-hint">{t("common.loading")}</p>}
      {query.isError && <p role="alert">{t("customModels.loadError")}</p>}
      {noMatch && <p className="field-hint">{t("customModels.noMatch")}</p>}

      {query.data && (
        <div className="cvm-grid">
          {models.map((model) => (
            <ModelCard key={model.name} model={model} byId={byId} stats={stats.get(model.name)}
              onCopy={() => void copy(model.name)} onEdit={() => setEditor(model)}
              onDelete={() => { deletion.reset(); setRemove(model); }} />
          ))}
          {plugins.map((plugin) => (
            <PluginModelCard key={plugin.name} plugin={plugin} byId={byId} stats={stats.get(plugin.name)}
              onCopy={() => void copy(plugin.name)} />
          ))}
          {!needle && origin !== "plugin" && (
            <button type="button" className="cvm-new" onClick={() => setEditor("new")} disabled={!canCreate}>
              <span className="plus"><Plus size={18} aria-hidden /></span>
              <span className="t">{t("customModels.new")}</span>
              <small>{t(query.data.length ? "customModels.newHint" : "customModels.empty")}</small>
            </button>
          )}
        </div>
      )}
      {copyFeedback && <p role="status" className="field-hint">{copyFeedback}</p>}

      <Dialog open={remove !== null} onOpenChange={(open) => {
        if (!open && !deletion.isPending) setRemove(null);
      }}>
        <DialogContent className="cc-dialog">
          <DialogHeader><DialogTitle>{remove?.name}</DialogTitle></DialogHeader>
          <p>{t("customModels.deleteHint")}</p>
          {deletion.isError && <p role="alert">{t("customModels.deleteError")}</p>}
          <DialogFooter>
            <button type="button" className="btn" onClick={() => setRemove(null)} disabled={deletion.isPending}>
              {t("common.cancel")}
            </button>
            <button type="button" className="btn danger" disabled={deletion.isPending}
              onClick={() => { if (remove) deletion.mutate(remove.name); }}>{t("common.delete")}</button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </section>
  );
}

function ModelCard({ model, byId, stats, onCopy, onEdit, onDelete }: {
  model: CustomVirtualModelDto;
  byId: Map<string, SubscriptionDto>;
  stats?: BreakdownDto;
  onCopy: () => void;
  onEdit: () => void;
  onDelete: () => void;
}) {
  const { t } = useT();
  const now = Date.now();
  const kinds = model.targets.map((target) => {
    const sub = byId.get(target.subscription_id);
    return sub ? statusOf(sub, now) : null;
  });
  const ok = kinds.filter((kind) => kind === "ok").length;
  const total = model.targets.length;
  const tone = total === 0 || ok === 0 ? "err" : ok < total ? "warn" : "ok";
  const ModeIcon = MODE_ICON[model.mode];
  return (
    <article className="card cvm-card">
      <div className="cvm-head">
        <span className="cvm-name">{model.name}</span>
        <button type="button" className="cvm-icon" onClick={onCopy} title={t("common.copy")} aria-label={t("common.copy")}>
          <Copy size={14} aria-hidden />
        </button>
        <span className={`cvm-avail ${tone}`}>
          <span className="cvm-dot" />
          {total ? t("customModels.available", { n: ok, total }) : t("customModels.noTargets")}
        </span>
      </div>
      <div className="cvm-meta">
        <span className="cvm-tag"><ModeIcon size={11} aria-hidden />{t(MODE_LABEL_KEY[model.mode])}</span>
        {t(`customModels.modeHint.${model.mode}`)}
      </div>
      {total > 0 && (
        <ol className="cvm-chain">
          {model.targets.map((target, index) => (
            <Hop key={index} vm={model.name} index={index} mode={model.mode}
              target={target} sub={byId.get(target.subscription_id)} kind={kinds[index]} now={now} />
          ))}
        </ol>
      )}
      <div className="cvm-foot">
        {stats && stats.request_count > 0 ? (
          <>
            <span>{t("customModels.today", { n: stats.request_count.toLocaleString() })}</span>
            <span>{t("customModels.successRate", { pct: successPct(stats) })}</span>
          </>
        ) : <span>{t("customModels.noTraffic")}</span>}
        <span className="acts">
          <button type="button" className="btn sm" onClick={onEdit}><Pencil size={13} aria-hidden />{t("customModels.editShort")}</button>
          <button type="button" className="cvm-icon danger" onClick={onDelete} title={t("common.delete")} aria-label={t("common.delete")}>
            <Trash2 size={14} aria-hidden />
          </button>
        </span>
      </div>
    </article>
  );
}

/** 联网搜索插件提供的虚拟模型: 不能编辑 / 删除, 只能去插件设置或启停插件。 */
function PluginModelCard({ plugin, byId, stats, onCopy }: {
  plugin: PluginVirtualModelDto;
  byId: Map<string, SubscriptionDto>;
  stats?: BreakdownDto;
  onCopy: () => void;
}) {
  const { t, locale } = useT();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const toggle = useMutation({
    mutationFn: () => (plugin.enabled ? api.disablePlugin(plugin.plugin_id) : api.enablePlugin(plugin.plugin_id)),
    onSettled: () => { void queryClient.invalidateQueries({ queryKey: ["plugin-virtual-models"] }); },
  });
  const sub = plugin.key_subscription_id ? byId.get(plugin.key_subscription_id) : undefined;
  const needsSetup = plugin.missing_params.length > 0;
  const status = !plugin.enabled ? "off" : needsSetup || plugin.problem ? "warn" : plugin.active ? "ok" : "idle";
  const canEnable = runtime.kind === "desktop";
  const openSettings = () => navigate(`/plugins?settings=${encodeURIComponent(plugin.plugin_id)}`);
  return (
    <article className={`card cvm-card from-plugin${plugin.enabled ? "" : " off"}`}>
      <div className="cvm-head">
        <span className="cvm-name">{plugin.name}</span>
        <span className="cvm-plugin-tag"><Plug size={11} aria-hidden />{t("customModels.plugin.tag")}</span>
        <button type="button" className="cvm-icon" onClick={onCopy} title={t("common.copy")} aria-label={t("common.copy")}>
          <Copy size={14} aria-hidden />
        </button>
        <span className={`cvm-avail ${status === "ok" ? "ok" : status === "warn" ? "warn" : "idle"}`}>
          <span className="cvm-dot" />
          {t(`customModels.plugin.status.${status}`)}
        </span>
      </div>
      <div className="cvm-source">
        <Globe size={13} aria-hidden />
        <span>{t("customModels.plugin.source", {
          name: localized(plugin.plugin_name, locale) || plugin.plugin_id,
          version: plugin.version,
          author: plugin.author ?? "—",
        })}</span>
      </div>
      <dl className="cvm-kv">
        <dt>{t("customModels.plugin.backend")}</dt>
        <dd>
          <span className="cvm-mode-pills">
            <span className={plugin.backend === "api" ? "on" : ""}>{t("customModels.plugin.backendApi")}</span>
            <span className={plugin.backend === "model" ? "on" : ""}>{t("customModels.plugin.backendModel")}</span>
          </span>
        </dd>
        <dt>{t("customModels.plugin.key")}</dt>
        <dd>
          {sub && <ProviderLogo iconId={sub.provider_icon} size={18} iconSize={12} />}
          <span>{sub?.display_name ?? (plugin.key_subscription_id ? t("customModels.missingSubscription") : t("customModels.plugin.notChosen"))}</span>
        </dd>
        {plugin.backend === "api" && plugin.count != null && (
          <>
            <dt>{t("customModels.plugin.count")}</dt>
            <dd>{t("customModels.plugin.countValue", { n: plugin.count })}</dd>
          </>
        )}
        {plugin.backend === "model" && (
          <>
            <dt>{t("customModels.upstream")}</dt>
            <dd className="mono">{plugin.model ?? "—"}</dd>
            {plugin.thinking != null && (
              <>
                <dt>{t("customModels.plugin.thinking")}</dt>
                <dd>{t(plugin.thinking ? "customModels.plugin.thinkingOn" : "customModels.plugin.thinkingOff")}</dd>
              </>
            )}
          </>
        )}
      </dl>
      {(needsSetup || plugin.problem || plugin.name_conflict) && (
        <p className="cvm-warn">
          {needsSetup ? t("customModels.plugin.needsSetup") : plugin.problem ?? t("customModels.plugin.nameConflict")}
        </p>
      )}
      <p className="cvm-only"><Globe size={13} aria-hidden />{t(plugin.enabled && !plugin.active && !needsSetup && !plugin.problem
        ? "customModels.plugin.shadowed" : "customModels.plugin.only")}</p>
      {toggle.isError && <p role="alert" className="cvm-warn">{errorText(toggle.error)}</p>}
      <div className="cvm-foot">
        {stats && stats.request_count > 0
          ? <span>{t("customModels.plugin.today", { n: stats.request_count.toLocaleString() })}</span>
          : <span>{t(plugin.enabled ? "customModels.noTraffic" : "customModels.plugin.notEnabled")}</span>}
        <span className="acts">
          <button type="button" className="btn sm" onClick={openSettings}><ExternalLink size={13} aria-hidden />{t("customModels.plugin.settings")}</button>
          {plugin.enabled ? (
            <button type="button" className="cvm-icon" title={t("plugins.btn.disable")} aria-label={t("plugins.btn.disable")}
              disabled={toggle.isPending} onClick={() => toggle.mutate()}>
              <Power size={14} aria-hidden />
            </button>
          ) : canEnable && (
            <button type="button" className="btn sm primary" disabled={toggle.isPending}
              onClick={() => (needsSetup ? openSettings() : toggle.mutate())}>
              <Power size={13} aria-hidden />{t("plugins.btn.enable")}
            </button>
          )}
        </span>
      </div>
    </article>
  );
}

function successPct(row: BreakdownDto): string {
  if (!row.request_count) return "—";
  const pct = (row.success_count / row.request_count) * 100;
  return `${pct >= 99.95 ? 100 : pct.toFixed(1)}%`;
}

function Hop({ vm, index, mode, target, sub, kind, now }: {
  vm: CustomVirtualModelName;
  index: number;
  mode: RoutingMode;
  target: CustomVirtualModelTarget;
  sub?: SubscriptionDto;
  kind: StatusKind | null;
  now: number;
}) {
  const { t } = useT();
  const flash = useRouteFlashState(vm, target.subscription_id, target.upstream_model_id);
  const down = kind !== "ok";
  return (
    <li className={`cvm-hop${index === 0 ? " first" : ""}${down ? " down" : ""}${flash ? ` route-flash-${flash.kind}` : ""}`}>
      <span className="idx">{index + 1}</span>
      {sub ? <ProviderLogo iconId={sub.provider_icon} size={18} iconSize={12} /> : <span className="cvm-logo-gap" />}
      <span className="sub">{sub?.display_name ?? t("customModels.missingSubscription")}</span>
      <ArrowRight className="arr" size={13} aria-hidden />
      <span className="model">{target.upstream_model_id}</span>
      <HopStatus kind={kind} sub={sub} first={index === 0} mode={mode} now={now} t={t} />
    </li>
  );
}

function HopStatus({ kind, sub, first, mode, now, t }: {
  kind: StatusKind | null;
  sub?: SubscriptionDto;
  first: boolean;
  mode: RoutingMode;
  now: number;
  t: TFunction;
}) {
  if (!sub || !kind) return <span className="st err"><span className="cvm-dot" />{t("customModels.missingSubscription")}</span>;
  switch (kind) {
    case "ok": {
      const label = mode !== "sequential" ? t("subscriptions.st.ok")
        : first ? t("customModels.hop.first") : t("customModels.hop.backup");
      return <span className="st ok"><span className="cvm-dot" />{label}</span>;
    }
    case "cool": {
      const left = Math.max(1, Math.ceil(((sub.cooldown_until ?? now) - now) / 60_000));
      return <span className="st warn"><span className="cvm-dot" />{t("customModels.hop.cooling", { m: left })}</span>;
    }
    case "warn":
      return <span className="st warn"><span className="cvm-dot" />{stateLabel(sub.state, t)}</span>;
    case "auth":
      return <span className="st err"><span className="cvm-dot" />{stateLabel(sub.state, t)}</span>;
    case "full":
      return <span className="st warn"><span className="cvm-dot" />{t("subscriptions.st.full")}</span>;
    case "key":
      return <span className="st err"><span className="cvm-dot" />{t("subscriptions.missingKey")}</span>;
    case "off":
      return <span className="st off"><span className="cvm-dot" />{t("subscriptions.st.off")}</span>;
  }
}

function ModelEditor({ model, subscriptions, knownNames, onClose, onSaved }: {
  model?: CustomVirtualModelDto;
  subscriptions: SubscriptionDto[];
  knownNames: string[];
  onClose: () => void;
  onSaved: () => void;
}) {
  const { t } = useT();
  const [suffix, setSuffix] = useState<string>(model ? model.name.slice(NAME_PREFIX.length) : "");
  const [mode, setMode] = useState<RoutingMode>(model?.mode ?? "sequential");
  const [targets, setTargets] = useState<Draft[]>(() =>
    model?.targets.length ? model.targets.map(draftOf) : [draftOf()]);
  const name = NAME_PREFIX + suffix;
  const usedNames: readonly string[] = [...VM_ORDER, ...knownNames];
  const duplicate = !model && usedNames.includes(name);
  const nameValid = NAME_RE.test(name);
  // 同一订阅可以出现多次 (各配不同的上游模型), 但 (订阅, 模型) 不能重复。
  const repeated = repeatedTargetKeys(targets);
  const targetsReady = targets.every((target) => target.subscription_id && target.upstream_model_id.trim()) &&
    repeated.size === 0;
  const ready = nameValid && !duplicate && targetsReady;
  const save = useMutation({
    mutationFn: (input: CustomVirtualModelInput) => model
      ? api.updateCustomVirtualModel(model.name, input)
      : api.createCustomVirtualModel({ name: name as CustomVirtualModelName, ...input }),
    onSuccess: onSaved,
  });
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  function update(key: string, patch: Partial<CustomVirtualModelTarget>) {
    setTargets((current) => current.map((row) => row.key === key ? { ...row, ...patch } : row));
  }
  function onDragEnd({ active, over }: DragEndEvent) {
    if (!over || active.id === over.id) return;
    setTargets((current) => {
      const from = current.findIndex((row) => row.key === active.id);
      const to = current.findIndex((row) => row.key === over.id);
      return from < 0 || to < 0 ? current : arrayMove(current, from, to);
    });
  }
  const nameId = useId();
  const busy = save.isPending;
  return (
    <form className="cvm-editor" onSubmit={(event) => {
      event.preventDefault();
      if (ready && !busy) save.mutate({ mode, targets: targets.map(({ subscription_id, upstream_model_id }) => ({ subscription_id, upstream_model_id: upstream_model_id.trim() })) });
    }}>
      <div className="cvm-ed-head">
        <button type="button" className="btn ghost sm" onClick={onClose} disabled={busy}>
          <ArrowLeft size={14} aria-hidden />{t("customModels.title")}
        </button>
        <h2>{t(model ? "customModels.edit" : "customModels.new")}</h2>
      </div>
      <div className="cvm-ed-grid">
        <div className="card cvm-ed-card">
          <section className="cvm-ed-sec">
            <label htmlFor={nameId}><h3>{t("customModels.clientName")}</h3></label>
            <p className="hint">{t(model ? "customModels.fixedName" : "customModels.nameHint")}</p>
            <div className={`cvm-name-input${model ? " locked" : ""}`}>
              <span className="pre">{NAME_PREFIX}</span>
              <input id={nameId} value={suffix} maxLength={64 - NAME_PREFIX.length} readOnly={!!model}
                disabled={busy} spellCheck={false} autoComplete="off" placeholder="coder"
                onChange={(event) => setSuffix(event.target.value.toLowerCase())} />
              {!model && suffix && (duplicate
                ? <span className="state err" role="alert">{t("customModels.duplicate")}</span>
                : nameValid
                  ? <span className="state ok"><Check size={14} aria-hidden />{t("customModels.nameOk")}</span>
                  : <span className="state err">{t("customModels.nameInvalid")}</span>)}
            </div>
          </section>

          <section className="cvm-ed-sec">
            <h3>{t("virtualModels.mode.label")}</h3>
            <p className="hint">{t("customModels.modeSectionHint")}</p>
            <div className="cvm-modes" role="radiogroup" aria-label={t("virtualModels.mode.label")}>
              {MODES.map((item) => {
                const Icon = MODE_ICON[item];
                return (
                  <button key={item} type="button" role="radio" aria-checked={mode === item}
                    className={`cvm-mode${mode === item ? " on" : ""}`} disabled={busy} onClick={() => setMode(item)}>
                    <b><Icon size={15} aria-hidden />{t(MODE_LABEL_KEY[item])}</b>
                    <small>{t(`customModels.modeDesc.${item}`)}</small>
                  </button>
                );
              })}
            </div>
          </section>

          <section className="cvm-ed-sec">
            <h3>{t("customModels.targets")}</h3>
            <p className="hint">{t("customModels.targetsHint")}</p>
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={onDragEnd}>
              <SortableContext items={targets.map((row) => row.key)} strategy={verticalListSortingStrategy}>
                <ol className="cvm-targets">
                  {targets.map((target, index) => (
                    <TargetRow key={target.key} index={index} target={target} subscriptions={subscriptions}
                      repeated={repeated.has(target.key)} disabled={busy} canRemove={targets.length > 1}
                      onChange={(patch) => update(target.key, patch)}
                      onRemove={() => setTargets((current) => current.filter((row) => row.key !== target.key))} />
                  ))}
                </ol>
              </SortableContext>
            </DndContext>
            <button type="button" className="cvm-add" disabled={busy || subscriptions.length === 0}
              onClick={() => setTargets((current) => [...current, draftOf()])}>
              <Plus size={15} aria-hidden />{t("customModels.addTarget")}
            </button>
          </section>

          {save.isError && <p role="alert" className="cvm-err">{t("customModels.saveError")}</p>}
          <div className="cvm-ed-foot">
            <button type="button" className="btn" disabled={busy} onClick={onClose}>{t("common.cancel")}</button>
            <button type="submit" className="btn primary" disabled={!ready || busy}>{t("common.save")}</button>
          </div>
        </div>

        <Preview name={nameValid ? name : NAME_PREFIX + (suffix || "…")} mode={mode} targets={targets}
          subscriptions={subscriptions} />
      </div>
    </form>
  );
}

function Preview({ name, mode, targets, subscriptions }: {
  name: string;
  mode: RoutingMode;
  targets: Draft[];
  subscriptions: SubscriptionDto[];
}) {
  const { t } = useT();
  const [copied, setCopied] = useState(false);
  const rows = targets.filter((target) => target.subscription_id);
  const snippet = `"model": "${name}"`;
  return (
    <aside className="card cvm-preview" aria-label={t("customModels.preview")}>
      <h3><Route size={15} aria-hidden />{t("customModels.preview")}</h3>
      <div className="cvm-flow">
        <div className="node"><Laptop size={15} aria-hidden />{t("customModels.client")}</div>
        <div className="link" />
        <div className="node vm"><span>{name}</span><small>{t(MODE_LABEL_KEY[mode])}</small></div>
        <div className="link" />
        <div className="fan">
          {rows.length === 0 && <div className="node empty">{t("customModels.previewEmpty")}</div>}
          {rows.map((target, index) => {
            const sub = subscriptions.find((item) => item.id === target.subscription_id);
            return (
              <div key={target.key} className={`node${index > 0 && mode === "sequential" ? " later" : ""}`}>
                {sub && <ProviderLogo iconId={sub.provider_icon} size={18} iconSize={12} />}
                <span className="sub">
                  {index > 0 && mode === "sequential" && <small>{t("customModels.onFailure")} </small>}
                  {sub?.display_name}
                </span>
                <span className="model">{target.upstream_model_id || "—"}</span>
              </div>
            );
          })}
        </div>
      </div>
      <div className="cvm-snippet">
        <code>{snippet}</code>
        <button type="button" title={t("common.copy")} aria-label={t("common.copy")} onClick={async () => {
          try { await runtime.copyText(snippet); setCopied(true); setTimeout(() => setCopied(false), 1500); } catch { /* 手动复制 */ }
        }}>{copied ? <Check size={14} aria-hidden /> : <Copy size={14} aria-hidden />}</button>
      </div>
    </aside>
  );
}

/** 与前面某一行 (订阅, 上游模型) 完全相同的行的 key; 第一次出现的那行不算。 */
function repeatedTargetKeys(targets: Draft[]): Set<string> {
  const seen = new Set<string>();
  const repeated = new Set<string>();
  for (const target of targets) {
    const model = target.upstream_model_id.trim();
    if (!target.subscription_id || !model) continue;
    const id = `${target.subscription_id}\n${model}`;
    if (seen.has(id)) repeated.add(target.key);
    seen.add(id);
  }
  return repeated;
}

function TargetRow({ index, target, subscriptions, repeated, disabled, canRemove, onChange, onRemove }: {
  index: number;
  target: Draft;
  subscriptions: SubscriptionDto[];
  repeated: boolean;
  disabled: boolean;
  canRemove: boolean;
  onChange: (patch: Partial<CustomVirtualModelTarget>) => void;
  onRemove: () => void;
}) {
  const { t } = useT();
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id: target.key, disabled });
  const client = useQueryClient();
  const discovery = useMutation({
    mutationFn: api.refreshModelList,
    onSuccess: () => { void client.invalidateQueries({ queryKey: SUBSCRIPTIONS_KEY }); },
  });
  const sub = subscriptions.find((item) => item.id === target.subscription_id);
  const models = new Map((sub?.model_cache?.models ?? []).map((model) => [model.id, model]));
  for (const id of sub?.model_discovery.example_models ?? []) {
    if (id && !models.has(id)) models.set(id, { id });
  }
  return (
    <li ref={setNodeRef} className={`cvm-trow${isDragging ? " dragging" : ""}`}
      style={{ transform: CSS.Transform.toString(transform), transition }}>
      <button type="button" className="grip" aria-label={t("customModels.dragHandle")} disabled={disabled}
        {...attributes} {...listeners}>
        <GripVertical size={14} aria-hidden />
      </button>
      <span className={`idx${index === 0 ? " first" : ""}`}>{index + 1}</span>
      <Select value={target.subscription_id} disabled={disabled}
        onValueChange={(value) => { discovery.reset(); onChange({ subscription_id: value, upstream_model_id: "" }); }}>
        <SelectTrigger aria-label={t("customModels.subscription")}>
          <SelectValue placeholder={t("customModels.selectSubscription")} />
        </SelectTrigger>
        <SelectContent>
          {subscriptions.map((item) => (
            <SelectItem key={item.id} value={item.id}>
              {item.display_name}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      <div className="model">
        <ModelSelect
          key={target.subscription_id}
          current={target.upstream_model_id}
          models={[...models.values()]}
          showHistorical={!!target.upstream_model_id && !models.has(target.upstream_model_id)}
          disabled={disabled || !sub}
          maxCustomLength={160}
          ariaLabel={t("customModels.upstream")}
          onSelect={(value) => onChange({ upstream_model_id: value })}
          t={t}
        />
        {(discovery.isError || discovery.data?.kind === "manual_fallback") && (
          <p className="field-hint" role="status">{t("customModels.discoveryFallback")}</p>
        )}
        {repeated && <p className="field-hint cvm-row-err" role="alert">{t("customModels.repeatedTarget")}</p>}
      </div>
      <span className="acts">
        {sub?.model_discovery.enabled && (
          <button type="button" className="cvm-icon" title={t("customModels.discover")} aria-label={t("customModels.discover")}
            disabled={disabled || discovery.isPending} onClick={() => discovery.mutate(sub.id)}>
            <RefreshCw size={14} className={discovery.isPending ? "spin" : undefined} aria-hidden />
          </button>
        )}
        <button type="button" className="cvm-icon danger" title={t("customModels.removeTarget")}
          aria-label={t("customModels.removeTarget")} disabled={disabled || !canRemove} onClick={onRemove}>
          <Trash2 size={14} aria-hidden />
        </button>
      </span>
    </li>
  );
}
