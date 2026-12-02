import React, { useMemo } from "react";
import {
  Badge,
  DataTablePage,
  Switch,
  cn,
  type DataTableColumn,
} from "@/components/ui";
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

  const visibleRows = useMemo(
    () =>
      activeBucket ? rows.filter((r) => r.bucket === activeBucket) : rows,
    [rows, activeBucket],
  );

  const columns = useMemo<DataTableColumn<SpanRankRow>[]>(
    () => [
      {
        id: "operation",
        header: t("ops.traces.detail.ranking.operation"),
        sortValue: (r) => r.span.span_name,
        textValue: (r) => r.span.span_name,
        cell: (row) => {
          const accent = row.span.error
            ? "var(--danger-fg)"
            : bucketColors[row.bucket];
          return (
            <div className="max-w-[260px]">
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
                  <Badge variant="danger">{t("ops.traces.detail.error")}</Badge>
                )}
              </div>
              {row.inlineTag && (
                <div className="pl-3.5 text-[11px] font-mono-tech text-muted-foreground truncate">
                  {row.inlineTag}
                </div>
              )}
            </div>
          );
        },
      },
      {
        id: "service",
        header: t("ops.traces.form.service"),
        sortValue: (r) => r.span.service_name,
        textValue: (r) => r.span.service_name,
        cell: (row) => (
          <span className="inline-flex items-center gap-1.5 text-muted-foreground whitespace-nowrap">
            <span
              className="h-1.5 w-1.5 rounded-full shrink-0"
              style={{
                backgroundColor: serviceColor(row.span.service_name),
              }}
            />
            <span>{row.span.service_name}</span>
          </span>
        ),
      },
      {
        id: "self_duration",
        header: t("ops.traces.detail.selfDuration"),
        align: "right",
        sortValue: (r) => r.effectiveSelfNs,
        textValue: (r) => formatTraceMs(r.effectiveSelfNs),
        cell: (row) => (
          <span className="font-mono-tech tabular-nums font-semibold text-foreground whitespace-nowrap">
            {formatTraceMs(row.effectiveSelfNs)}
          </span>
        ),
      },
      {
        id: "duration",
        header: t("ops.traces.columns.duration"),
        align: "right",
        sortValue: (r) => r.durationNs,
        textValue: (r) => formatTraceMs(r.durationNs),
        cell: (row) => (
          <span className="font-mono-tech tabular-nums text-muted-foreground whitespace-nowrap">
            {formatTraceMs(row.durationNs)}
          </span>
        ),
      },
      {
        id: "share",
        header: t("ops.traces.detail.ranking.share"),
        width: 140,
        sortValue: (r) => r.shareOfScopePct,
        textValue: (r) => `${r.shareOfScopePct.toFixed(1)}%`,
        cell: (row) => {
          const accent = row.span.error
            ? "var(--danger-fg)"
            : bucketColors[row.bucket];
          const barWidth =
            row.shareOfScopePct > 0 ? Math.max(3, row.shareOfScopePct) : 0;
          return (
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
          );
        },
      },
    ],
    [bucketColors, serviceColor, t],
  );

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

      <DataTablePage<SpanRankRow>
        framed
        columns={columns}
        data={visibleRows}
        getRowId={(r) => r.span.span_id}
        emptyText={t("ops.charts.empty")}
        onRowClick={(row) => onSelectSpan(row.span.span_id)}
        rowClassName={(row) =>
          selectedId === row.span.span_id ? "bg-primary-soft/65" : ""
        }
      />
    </div>
  );
}
