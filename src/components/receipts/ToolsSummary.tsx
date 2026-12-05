/**
 * 小票上的工具调用区块 (spec 2026-12-04 §PR4): 调用总数 / 用到工具的请求数 (按订阅汇总, 跟随过滤)
 * + 调用最多的工具 (整段时间内全部请求; 过滤订阅 / 厂商时为空, 不显示)。经典小票与内置主题共用,
 * 颜色字体继承外层。没有任何工具调用时不渲染。
 */
import { useContext, type CSSProperties } from "react";
import type { ReceiptDto } from "@/types";
import { fmtNum } from "@/lib/format";
import { SlipFormatContext } from "./themes/shared";

export interface ToolsLabels {
  title: string;
  requests: string;
  other: string;
}

export const THEME_TOOLS_LABELS: ToolsLabels = {
  title: "TOOL CALLS",
  requests: "REQUESTS USING TOOLS",
  other: "OTHER TOOLS",
};

export function toolTotalsOf(dto: ReceiptDto): { calls: number; requests: number } {
  return dto.tools.by_subscription.reduce(
    (acc, s) => ({ calls: acc.calls + s.call_count, requests: acc.requests + s.request_count }),
    { calls: 0, requests: 0 },
  );
}

export function ToolsSummary({
  dto,
  show,
  labels,
  muted,
  style,
}: {
  dto: ReceiptDto;
  show: boolean;
  labels: ToolsLabels;
  muted: string;
  style?: CSSProperties;
}) {
  if (!show) return null;
  const { calls, requests } = toolTotalsOf(dto);
  if (calls === 0) return null;
  const row: CSSProperties = { display: "flex", justifyContent: "space-between", gap: 8, minWidth: 0 };
  const ellipsis: CSSProperties = { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", minWidth: 0 };
  const top = dto.tools.top;

  return (
    <div style={{ fontVariantNumeric: "tabular-nums", ...style }} data-receipt-tools="">
      <div style={{ ...row, fontWeight: 700 }}>
        <span>{labels.title}</span>
        <span>{fmtNum(calls)}</span>
      </div>
      <div style={{ ...row, fontSize: 10, color: muted }}>
        <span>{labels.requests}</span>
        <span>{fmtNum(requests)}</span>
      </div>
      {top.length > 0 && (
        <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", columnGap: 12, marginTop: 4, fontSize: 10 }}>
          {top.map((t) => (
            <div key={t.name} style={row}>
              <span style={ellipsis}>{t.name}</span>
              <span style={{ flexShrink: 0 }}>×{fmtNum(t.count)}</span>
            </div>
          ))}
          {dto.tools.other_count > 0 && (
            <div style={{ ...row, color: muted }}>
              <span style={ellipsis}>{labels.other}</span>
              <span style={{ flexShrink: 0 }}>×{fmtNum(dto.tools.other_count)}</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** 内置主题用: 开关从 SlipFormatContext 读, 文案固定英文 */
export function ThemeTools({ dto, muted, style }: { dto: ReceiptDto; muted: string; style?: CSSProperties }) {
  const { showTools } = useContext(SlipFormatContext);
  return <ToolsSummary dto={dto} show={showTools} labels={THEME_TOOLS_LABELS} muted={muted} style={{ marginTop: 8, ...style }} />;
}
