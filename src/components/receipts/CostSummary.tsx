/**
 * 小票上的费用区块 (计价插件, 设计 2026-12-04 §PR3): 实际花费 / 包月等价按量费用分开、
 * 可选的单价表 (每百万 token)、价格来源。经典小票与 7 款内置主题共用; 颜色与字体继承外层,
 * 只有次要文字用调用方给的 muted 色。没有启用的计价插件 (`dto.cost_totals` 缺省) 时不渲染。
 */
import { useContext, type CSSProperties } from "react";
import type { ReceiptDto, UnitPrice } from "@/types";
import { equivalentParts, formatUnitPrice, spendParts } from "@/lib/cost";
import { SlipFormatContext } from "./themes/shared";

export interface CostLabels {
  spend: string;
  equivalent: string;
  equivalentNote: string;
  priceList: string;
  priceUnit: string;
  cache: string;
  source: (plugins: string) => string;
}

/** 内置主题小票的文案: 主题是逐款设计的固定排版, 费用区块统一用英文 */
export const THEME_COST_LABELS: CostLabels = {
  spend: "EST. COST",
  equivalent: "EQUIV. COST",
  equivalentNote: "FLAT-RATE PLAN · NOT ACTUAL SPEND",
  priceList: "UNIT PRICE",
  priceUnit: "IN / OUT PER 1M TOKENS",
  cache: "CACHE R / W",
  source: (p) => `PRICES BY ${p}`,
};

interface PriceRow {
  key: string;
  model: string;
  price: UnitPrice;
}

/** 按 (厂商, 模型) 去重的单价表, 按模型名排序 */
export function priceRowsOf(dto: ReceiptDto): PriceRow[] {
  const map = new Map<string, PriceRow>();
  for (const it of dto.items) {
    for (const s of it.sub_items) {
      if (!s.price) continue;
      const key = `${s.provider_id}|${s.real_model_name}`;
      if (!map.has(key)) map.set(key, { key, model: s.real_model_name, price: s.price });
    }
  }
  return [...map.values()].sort((a, b) => a.model.localeCompare(b.model));
}

/** 用到的计价插件 (「plugin-id 1.2.0」, 多个用逗号连) */
export function pricingSourcesOf(dto: ReceiptDto): string {
  const set = new Set<string>();
  for (const it of dto.items) {
    for (const s of it.sub_items) {
      const src = s.cost?.source ?? s.price?.source;
      if (src) set.add(`${src.plugin_id} ${src.version}`);
    }
  }
  return [...set].join(", ");
}

export function CostSummary({
  dto,
  showCost,
  showUnitPrice,
  labels,
  muted,
  style,
}: {
  dto: ReceiptDto;
  showCost: boolean;
  showUnitPrice: boolean;
  labels: CostLabels;
  muted: string;
  style?: CSSProperties;
}) {
  const totals = dto.cost_totals;
  if (!totals) return null;
  const prices = showUnitPrice ? priceRowsOf(dto) : [];
  if (!showCost && prices.length === 0) return null;
  const spend = spendParts(totals).join(" + ");
  const equivalent = equivalentParts(totals).join(" + ");
  const sources = pricingSourcesOf(dto);
  const row: CSSProperties = { display: "flex", justifyContent: "space-between", gap: 8, minWidth: 0 };
  const ellipsis: CSSProperties = { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", minWidth: 0 };

  return (
    <div style={{ fontVariantNumeric: "tabular-nums", ...style }} data-receipt-cost="">
      {showCost && (
        <>
          <div style={{ ...row, fontWeight: 700 }}>
            <span>{labels.spend}</span>
            <span>{spend || "—"}</span>
          </div>
          {equivalent && (
            <>
              <div style={row}>
                <span>{labels.equivalent}</span>
                <span>≈{equivalent}</span>
              </div>
              <div style={{ fontSize: 9, color: muted }}>{labels.equivalentNote}</div>
            </>
          )}
        </>
      )}
      {prices.length > 0 && (
        <div style={{ marginTop: showCost ? 6 : 0 }}>
          <div style={{ ...row, fontSize: 10, color: muted }}>
            <span>{labels.priceList}</span>
            <span>{labels.priceUnit}</span>
          </div>
          {prices.map((p) => {
            const f = formatUnitPrice(p.price);
            return (
              <div key={p.key} style={{ fontSize: 10 }}>
                <div style={row}>
                  <span style={ellipsis}>{p.model}</span>
                  <span style={{ flexShrink: 0 }}>{f.io}</span>
                </div>
                {f.cache && (
                  <div style={{ ...row, color: muted }}>
                    <span style={{ paddingLeft: 8 }}>{labels.cache}</span>
                    <span style={{ flexShrink: 0 }}>{f.cache}</span>
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
      {sources && <div style={{ fontSize: 9, color: muted, marginTop: 4, ...ellipsis }}>{labels.source(sources)}</div>}
    </div>
  );
}

/** 内置主题用: 显示开关从 SlipFormatContext 读, 文案固定英文 */
export function ThemeCost({ dto, muted, style }: { dto: ReceiptDto; muted: string; style?: CSSProperties }) {
  const { showCost, showUnitPrice } = useContext(SlipFormatContext);
  return (
    <CostSummary
      dto={dto}
      showCost={showCost}
      showUnitPrice={showUnitPrice}
      labels={THEME_COST_LABELS}
      muted={muted}
      style={{ marginTop: 8, ...style }}
    />
  );
}
