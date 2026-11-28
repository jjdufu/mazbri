import React from "react";
import { cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  getBucketColorMap,
  type AttributionBucketKey,
  type LatencyBreakdown,
} from "./trace-journey";
import { formatTraceMs } from "./waterfall-layout";

export interface TraceAttributionBarProps {
  breakdown: LatencyBreakdown;
  isDark: boolean;
  /** "summary" shows clean 2-way Platform vs Upstream comparison; "detailed" shows interactive 5-bucket breakdown. */
  mode: "summary" | "detailed";
  activeBucket: AttributionBucketKey | null;
  onToggleBucket: (bucket: AttributionBucketKey | null) => void;
}

export function TraceAttributionBar({
  breakdown,
  isDark,
  mode,
  activeBucket,
  onToggleBucket,
}: TraceAttributionBarProps) {
  const { t } = useT();
  const colors = getBucketColorMap(isDark);

  if (!breakdown.buckets.length) return null;

  if (mode === "summary") {
    const hasUpstream = breakdown.upstreamNs > 0;
    const upVisual = hasUpstream
      ? Math.max(4, Math.min(96, breakdown.upstreamPct))
      : 0;
    const platVisual = hasUpstream ? 100 - upVisual : 100;

    return (
      <div className="space-y-2">
        <div
          role="img"
          aria-label={t("ops.traces.detail.attribution")}
          className="flex h-2 w-full overflow-hidden rounded-full bg-muted gap-0.5"
        >
          {platVisual > 0 && (
            <div
              title={`${t("ops.traces.detail.platformOverhead")} · ${formatTraceMs(breakdown.platformNs)} (${breakdown.platformPct.toFixed(1)}%)`}
              style={{
                width: `${platVisual}%`,
                backgroundColor: colors.gateway,
              }}
              className="h-full first:rounded-l-full last:rounded-r-full transition-all"
            />
          )}
          {upVisual > 0 && (
            <div
              title={`${t("ops.traces.detail.upstreamWire")} · ${formatTraceMs(breakdown.upstreamNs)} (${breakdown.upstreamPct.toFixed(1)}%)`}
              style={{
                width: `${upVisual}%`,
                backgroundColor: colors.upstream,
              }}
              className="h-full first:rounded-l-full last:rounded-r-full transition-all"
            />
          )}
        </div>

        <div className="flex flex-wrap items-center gap-x-5 gap-y-1 text-xs">
          <span className="inline-flex items-center gap-1.5 text-muted-foreground">
            <span
              className="h-2 w-2 rounded-full shrink-0"
              style={{ backgroundColor: colors.gateway }}
            />
            <span>{t("ops.traces.detail.platformOverhead")}</span>
            <span className="font-mono-tech tabular-nums font-medium text-foreground">
              {formatTraceMs(breakdown.platformNs)}
            </span>
            <span className="font-mono-tech tabular-nums text-[11px]">
              {breakdown.platformPct.toFixed(1)}%
            </span>
          </span>

          {hasUpstream && (
            <span className="inline-flex items-center gap-1.5 text-muted-foreground">
              <span
                className="h-2 w-2 rounded-full shrink-0"
                style={{ backgroundColor: colors.upstream }}
              />
              <span>{t("ops.traces.detail.upstreamWire")}</span>
              <span className="font-mono-tech tabular-nums font-medium text-foreground">
                {formatTraceMs(breakdown.upstreamNs)}
              </span>
              <span className="font-mono-tech tabular-nums text-[11px]">
                {breakdown.upstreamPct.toFixed(1)}%
              </span>
            </span>
          )}
        </div>
      </div>
    );
  }

  const bucketLabel = (key: AttributionBucketKey) =>
    t(`ops.traces.detail.buckets.${key}`);

  return (
    <div className="space-y-2">
      <div
        role="group"
        aria-label={t("ops.traces.detail.attribution")}
        className="flex h-2 w-full overflow-hidden rounded-full bg-muted gap-0.5"
      >
        {breakdown.buckets.map((bucket) => {
          const active = activeBucket === bucket.key;
          const dimmed = activeBucket !== null && !active;
          const label = bucketLabel(bucket.key);
          return (
            <button
              key={bucket.key}
              type="button"
              title={`${label} · ${formatTraceMs(bucket.ns)} (${bucket.sharePct.toFixed(1)}%)`}
              onClick={() => onToggleBucket(active ? null : bucket.key)}
              style={{
                width: `${bucket.visualPct}%`,
                backgroundColor: colors[bucket.key],
              }}
              aria-pressed={active}
              aria-label={`${label} ${formatTraceMs(bucket.ns)}`}
              className={cn(
                "h-full border-0 p-0 cursor-pointer transition-opacity first:rounded-l-full last:rounded-r-full focus-visible:outline-none",
                dimmed
                  ? "opacity-30 hover:opacity-70"
                  : "opacity-95 hover:opacity-100",
              )}
            />
          );
        })}
      </div>

      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
        {breakdown.buckets.map((bucket) => {
          const active = activeBucket === bucket.key;
          const dimmed = activeBucket !== null && !active;
          return (
            <button
              key={bucket.key}
              type="button"
              onClick={() => onToggleBucket(active ? null : bucket.key)}
              aria-pressed={active}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-md px-1.5 py-0.5 text-left transition-colors cursor-pointer",
                active
                  ? "bg-primary-soft text-foreground font-medium"
                  : "text-muted-foreground hover:bg-hover-bg/65 hover:text-foreground",
                dimmed && "opacity-55",
              )}
            >
              <span
                className="h-2 w-2 rounded-full shrink-0"
                style={{ backgroundColor: colors[bucket.key] }}
              />
              <span>{bucketLabel(bucket.key)}</span>
              <span className="font-mono-tech tabular-nums text-foreground">
                {formatTraceMs(bucket.ns)}
              </span>
              <span className="font-mono-tech tabular-nums text-[11px] text-muted-foreground">
                {bucket.sharePct.toFixed(1)}%
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
