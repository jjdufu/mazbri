import React from "react";
import { Badge, EmptyState, Switch, cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  getBucketColorMap,
  type AttributionBucketKey,
  type SpanRankRow,
} from "./trace-journey";
import { formatTraceMs } from "./waterfall-layout";

export interface TraceRankingViewProps {
  rows: readonly SpanRankRow[];
  selectedId: string;
  isDark: boolean;
  excludeUpstream: boolean;
  activeBucket: AttributionBucketKey | null;
  serviceColor: (service: string) => string;
  onExcludeUpstreamChange: (next: boolean) => void;
  onSelectSpan: (spanId: string) => void;
}

export function TraceRankingView({
  rows,
  selectedId,
  isDark,
  excludeUpstream,
  activeBucket,
  serviceColor,
  onExcludeUpstreamChange,
  onSelectSpan,
}: TraceRankingViewProps) {
  const { t } = useT();
  const bucketColors = getBucketColorMap(isDark);

  const visibleRows = activeBucket
    ? rows.filter((r) => r.bucket === activeBucket)
    : rows;

  return (
    <div className="space-y-2.5">
      <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
        <span className="text-muted-foreground font-mono-tech tabular-nums">
          {visibleRows.length} {t("ops.traces.columns.spans")}
        </span>
        <label className="inline-flex items-center gap-2 cursor-pointer text-xs text-muted-foreground">
          <Switch
            checked={excludeUpstream}
            onCheckedChange={onExcludeUpstreamChange}
          />
          <span>{t("ops.traces.detail.ranking.excludeUpstream")}</span>
        </label>
      </div>

      {visibleRows.length === 0 ? (
        <EmptyState title={t("ops.charts.empty")} />
      ) : (
        <div className="overflow-x-auto rounded-lg border border-border">
          <table className="w-full border-collapse text-xs">
            <thead>
              <tr className="border-b border-border bg-muted/50 text-left text-[11px] text-muted-foreground">
                <th className="px-3 py-2 font-medium">
                  {t("ops.traces.detail.ranking.operation")}
                </th>
                <th className="px-2.5 py-2 font-medium">
                  {t("ops.traces.form.service")}
                </th>
                <th className="px-2.5 py-2 font-medium text-right">
                  {t("ops.traces.detail.selfDuration")}
                </th>
                <th className="px-2.5 py-2 font-medium text-right">
                  {t("ops.traces.columns.duration")}
                </th>
                <th className="px-3 py-2 font-medium w-[140px]">
                  {t("ops.traces.detail.ranking.share")}
                </th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border-subtle/70">
              {visibleRows.map((row) => {
                const selected = selectedId === row.span.span_id;
                const accent = row.span.error
                  ? "var(--danger-fg)"
                  : bucketColors[row.bucket];
                const barWidth =
                  row.shareOfScopePct > 0
                    ? Math.max(3, row.shareOfScopePct)
                    : 0;
                return (
                  <tr
                    key={row.span.span_id}
                    onClick={() => onSelectSpan(row.span.span_id)}
                    className={cn(
                      "cursor-pointer transition-colors",
                      selected
                        ? "bg-primary-soft/65"
                        : "hover:bg-row-hover",
                    )}
                  >
                    <td className="px-3 py-2 max-w-[260px]">
                      <div className="flex items-center gap-1.5 min-w-0">
                        <span
                          className="h-2 w-2 rounded-full shrink-0"
                          style={{ backgroundColor: accent }}
                        />
                        <span
                          title={row.span.span_name}
                          className={cn(
                            "truncate font-mono-tech",
                            row.span.error
                              ? "text-danger-fg font-medium"
                              : "text-foreground",
                          )}
                        >
                          {row.span.span_name}
                        </span>
                        {row.span.error && (
                          <Badge variant="danger">
                            {t("ops.traces.detail.error")}
                          </Badge>
                        )}
                      </div>
                      {row.inlineTag && (
                        <div className="pl-3.5 text-[11px] font-mono-tech text-muted-foreground truncate">
                          {row.inlineTag}
                        </div>
                      )}
                    </td>
                    <td className="px-2.5 py-2 whitespace-nowrap">
                      <span className="inline-flex items-center gap-1.5 text-muted-foreground">
                        <span
                          className="h-1.5 w-1.5 rounded-full shrink-0"
                          style={{
                            backgroundColor: serviceColor(
                              row.span.service_name,
                            ),
                          }}
                        />
                        <span>{row.span.service_name}</span>
                      </span>
                    </td>
                    <td className="px-2.5 py-2 text-right font-mono-tech tabular-nums font-semibold text-foreground whitespace-nowrap">
                      {formatTraceMs(row.effectiveSelfNs)}
                    </td>
                    <td className="px-2.5 py-2 text-right font-mono-tech tabular-nums text-muted-foreground whitespace-nowrap">
                      {formatTraceMs(row.durationNs)}
                    </td>
                    <td className="px-3 py-2">
                      <div className="flex items-center gap-2">
                        <div className="h-1.5 flex-1 overflow-hidden rounded-full bg-muted">
                          <div
                            className="h-full rounded-full"
                            style={{
                              width: `${barWidth}%`,
                              backgroundColor: accent,
                            }}
                          />
                        </div>
                        <span className="w-10 text-right font-mono-tech tabular-nums text-[11px] text-muted-foreground">
                          {row.shareOfScopePct.toFixed(1)}%
                        </span>
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
