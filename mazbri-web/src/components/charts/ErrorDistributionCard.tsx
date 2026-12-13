import { useCallback, useMemo } from "react";
import type { EChartsCoreOption } from "echarts/core";
import { AlertCircle, CheckCircle2 } from "lucide-react";
import { Button } from "@/components/ui";
import { useT } from "@/locales";
import type { ErrorCellRow } from "@/types/api/olap";
import { escapeHtml } from "@/utils/html";
import { ChartCard } from "./ChartCard";
import { EChartBox, type ChartThemeTokens } from "./EChartBox";

export interface ErrorDistributionItem {
  error_code: string;
  count: number;
}

export function aggregateErrorCells(
  rows: readonly ErrorCellRow[],
): ErrorDistributionItem[] {
  const byCode = new Map<string, number>();
  for (const row of rows) {
    const code = (row.error_code || "").trim() || "UNKNOWN";
    const count = Number(row.count) || 0;
    if (count <= 0) continue;
    byCode.set(code, (byCode.get(code) ?? 0) + count);
  }
  return Array.from(byCode.entries())
    .map(([error_code, count]) => ({ error_code, count }))
    .sort((a, b) => b.count - a.count);
}

export interface ErrorDistributionCardProps {
  rows: readonly ErrorDistributionItem[];
  loading?: boolean;
  failed?: boolean;
  onRetry?: () => void;
  title?: string;
  info?: string;
  emptyText?: string;
  height?: number;
  compactTestId?: string;
  chartTestId?: string;
}

export function ErrorDistributionCard({
  rows,
  loading = false,
  failed = false,
  onRetry,
  title,
  info,
  emptyText,
  height = 196,
  compactTestId,
  chartTestId,
}: ErrorDistributionCardProps) {
  const { t } = useT();

  const totalErrorCount = useMemo(
    () => rows.reduce((acc, row) => acc + (Number(row.count) || 0), 0),
    [rows],
  );

  const topErrors = useMemo(
    () =>
      rows.slice(0, 10).map((row) => {
        const count = Number(row.count) || 0;
        const pct = totalErrorCount > 0 ? (count / totalErrorCount) * 100 : 0;
        return {
          ...row,
          count,
          pct,
          share: `${pct.toFixed(1)}%`,
        };
      }),
    [rows, totalErrorCount],
  );

  const errorChartHeight = useMemo(
    () => Math.min(240, Math.max(140, topErrors.length * 36 + 52)),
    [topErrors.length],
  );

  const buildErrorChartOption = useCallback(
    (tokens: ChartThemeTokens): EChartsCoreOption => {
      const reversed = [...topErrors].reverse();
      const categories = reversed.map((r) => r.error_code);
      const data = reversed.map((r) => ({
        value: r.count,
        share: r.share,
      }));
      const maxVal = Math.max(1, ...reversed.map((r) => r.count));

      return {
        grid: {
          left: 8,
          right: 72,
          top: 10,
          bottom: 16,
          containLabel: true,
        },
        tooltip: {
          trigger: "axis",
          axisPointer: { type: "shadow" },
          formatter: (params: unknown) => {
            const list = Array.isArray(params) ? params : [params];
            const first = list[0] as
              | { name?: string; value?: number; data?: { share?: string } }
              | undefined;
            if (!first) return "";
            const val = Number(first.value ?? 0).toLocaleString();
            const share = first.data?.share ?? "";
            return `<div style="font-weight:600;margin-bottom:4px;">${escapeHtml(first.name ?? "")}</div><div>${escapeHtml(t("tenant.overview360.count"))}: <b>${escapeHtml(val)}</b> (${escapeHtml(share)})</div>`;
          },
        },
        xAxis: {
          type: "value",
          min: 0,
          max: Math.ceil(maxVal * 1.15),
          minInterval: 1,
          axisLabel: { color: tokens.textColor, fontSize: 11 },
          splitLine: { lineStyle: { color: tokens.splitLineColor } },
        },
        yAxis: {
          type: "category",
          data: categories,
          axisLine: { lineStyle: { color: tokens.axisLineColor } },
          axisLabel: {
            color: tokens.textColor,
            fontSize: 11,
            width: 140,
            overflow: "truncate",
          },
        },
        series: [
          {
            type: "bar",
            data,
            barMaxWidth: 16,
            itemStyle: {
              borderRadius: [0, 4, 4, 0],
              color: tokens.primaryColor,
            },
            label: {
              show: true,
              position: "right",
              color: tokens.textColor,
              fontSize: 11,
              formatter: (p: unknown) => {
                const item = p as {
                  value?: number;
                  data?: { share?: string };
                };
                return `${Number(item.value ?? 0).toLocaleString()} (${item.data?.share ?? ""})`;
              },
            },
          },
        ],
      };
    },
    [topErrors, t],
  );

  return (
    <ChartCard
      icon={<AlertCircle className="h-4 w-4" />}
      title={title ?? t("tenant.overview360.errors24h")}
      info={info ?? t("tenant.overview360.errors24hHint")}
      loading={loading}
      empty={!failed && topErrors.length === 0}
      height={height}
      emptyIcon={
        <span className="inline-flex h-8 w-8 items-center justify-center rounded-full bg-[var(--status-ok-bg)] text-[var(--status-ok-fg)]">
          <CheckCircle2 className="h-4 w-4" />
        </span>
      }
      emptyText={emptyText ?? t("tenant.overview360.noErrors24h")}
      className="flex-1 flex flex-col"
      bodyClassName="flex-1 flex flex-col justify-center px-4 pb-4 pt-1.5"
    >
      {failed ? (
        <div className="flex min-h-[160px] flex-col items-center justify-center gap-2 text-xs text-muted-foreground">
          <span>{t("common.feedback.loadFailed")}</span>
          {onRetry && (
            <Button
              type="button"
              variant="outline"
              size="xs"
              onClick={onRetry}
            >
              {t("common.actions.retry")}
            </Button>
          )}
        </div>
      ) : topErrors.length <= 3 ? (
        <div className="space-y-3 py-1" data-testid={compactTestId}>
          {topErrors.map((row) => (
            <div
              key={row.error_code}
              className="space-y-1.5 rounded-md border border-border-subtle/70 px-3 py-2.5"
            >
              <div className="flex items-center justify-between gap-3 text-xs">
                <span className="font-mono-tech font-medium text-foreground truncate">
                  {row.error_code}
                </span>
                <div className="flex items-center gap-2.5 shrink-0 font-mono-tech tabular-nums">
                  <span className="font-semibold text-foreground">
                    {row.count.toLocaleString()}
                  </span>
                  <span className="text-muted-foreground min-w-[44px] text-right">
                    {row.share}
                  </span>
                </div>
              </div>
              <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                <div
                  className="h-full rounded-full bg-primary transition-[width] duration-200 ease-out"
                  style={{
                    width: `${Math.max(4, Math.min(100, row.pct))}%`,
                  }}
                />
              </div>
            </div>
          ))}
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-4 xl:grid-cols-12 items-start">
          <div className="xl:col-span-7">
            <EChartBox
              option={buildErrorChartOption}
              height={errorChartHeight}
              testId={chartTestId}
            />
          </div>

          <div className="xl:col-span-5 overflow-x-auto no-scrollbar">
            <table className="w-full border-collapse text-xs text-foreground">
              <thead>
                <tr className="border-b border-border-subtle/60 text-muted-foreground">
                  <th className="h-8 pr-2 text-left font-medium whitespace-nowrap">
                    {t("tenant.overview360.errorCode")}
                  </th>
                  <th className="h-8 px-2 text-right font-medium whitespace-nowrap">
                    {t("tenant.overview360.count")}
                  </th>
                  <th className="h-8 pl-2 text-right font-medium whitespace-nowrap">
                    {t("ops.common.share")}
                  </th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border-subtle/50">
                {topErrors.map((row) => (
                  <tr
                    key={row.error_code}
                    className="transition-colors hover:bg-hover-bg/60"
                  >
                    <td className="py-1.5 pr-2 font-mono-tech text-foreground">
                      {row.error_code}
                    </td>
                    <td className="px-2 py-1.5 text-right font-mono-tech tabular-nums">
                      {row.count.toLocaleString()}
                    </td>
                    <td className="py-1.5 pl-2 text-right font-mono-tech tabular-nums text-muted-foreground">
                      {row.share}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      )}
    </ChartCard>
  );
}
