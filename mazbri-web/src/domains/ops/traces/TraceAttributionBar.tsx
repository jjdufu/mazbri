import { useState, type CSSProperties } from "react";
import { cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  getBucketColorMap,
  type AttributionBucketKey,
  type LatencyBreakdown,
} from "./trace-journey";
import { formatTraceMs } from "./waterfall-layout";

type HoverSegmentKey = "platform" | AttributionBucketKey;

function buildSegmentStyle(
  widthPct: number,
  color: string,
  highlighted: boolean,
): CSSProperties {
  return {
    width: `${widthPct}%`,
    backgroundColor: color,
    transform: highlighted ? "scaleY(1.45)" : undefined,
    filter: highlighted ? "brightness(1.12)" : undefined,
    boxShadow: highlighted
      ? `0 0 0 1px color-mix(in srgb, ${color} 72%, white), 0 0 10px color-mix(in srgb, ${color} 60%, transparent)`
      : undefined,
    zIndex: highlighted ? 10 : undefined,
  };
}

export interface TraceAttributionBarProps {
  breakdown: LatencyBreakdown;
  isDark: boolean;
  activeBucket: AttributionBucketKey | null;
  onToggleBucket: (bucket: AttributionBucketKey | null) => void;
}

export function TraceAttributionBar({
  breakdown,
  isDark,
  activeBucket,
  onToggleBucket,
}: TraceAttributionBarProps) {
  const { t } = useT();
  const [hovered, setHovered] = useState<HoverSegmentKey | null>(null);
  const colors = getBucketColorMap(isDark);

  if (!breakdown.buckets.length) return null;

  const hasUpstream = breakdown.upstreamNs > 0;
  const upVisual = hasUpstream
    ? Math.max(4, Math.min(96, breakdown.upstreamPct))
    : 0;
  const platVisual = hasUpstream ? 100 - upVisual : 100;
  const bucketLabel = (key: AttributionBucketKey) =>
    t(`ops.traces.detail.buckets.${key}`);
  const platformHighlighted = hovered === "platform";
  const upstreamHighlighted =
    hovered === "upstream" || activeBucket === "upstream";

  return (
    <div className="space-y-3">
      {/* Row 1: Total latency split (Platform Overhead vs Upstream Wire) */}
      <div className="space-y-1.5">
        <div
          role="group"
          aria-label={t("ops.traces.detail.attribution")}
          className="relative flex h-2.5 w-full items-center gap-0.5 rounded-full bg-muted overflow-visible"
        >
          {platVisual > 0 && (
            <button
              type="button"
              title={`${t("ops.traces.detail.platformOverhead")} · ${formatTraceMs(breakdown.platformNs)} (${breakdown.platformPct.toFixed(1)}%)`}
              onMouseEnter={() => setHovered("platform")}
              onMouseLeave={() =>
                setHovered((cur) => (cur === "platform" ? null : cur))
              }
              onClick={() => onToggleBucket(null)}
              style={buildSegmentStyle(
                platVisual,
                colors.gateway,
                platformHighlighted,
              )}
              className="relative h-full border-0 p-0 cursor-pointer rounded-[2px] first:rounded-l-full last:rounded-r-full transition-all duration-150 ease-out focus-visible:outline-none"
            />
          )}
          {upVisual > 0 && (
            <button
              type="button"
              title={`${t("ops.traces.detail.upstreamWire")} · ${formatTraceMs(breakdown.upstreamNs)} (${breakdown.upstreamPct.toFixed(1)}%)`}
              onMouseEnter={() => setHovered("upstream")}
              onMouseLeave={() =>
                setHovered((cur) => (cur === "upstream" ? null : cur))
              }
              onClick={() =>
                onToggleBucket(activeBucket === "upstream" ? null : "upstream")
              }
              aria-pressed={activeBucket === "upstream"}
              style={buildSegmentStyle(
                upVisual,
                colors.upstream,
                upstreamHighlighted,
              )}
              className={cn(
                "relative h-full border-0 p-0 cursor-pointer rounded-[2px] first:rounded-l-full last:rounded-r-full transition-all duration-150 ease-out focus-visible:outline-none",
                activeBucket !== null &&
                  activeBucket !== "upstream" &&
                  hovered !== "upstream"
                  ? "opacity-35"
                  : "opacity-95",
              )}
            />
          )}
        </div>

        <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs">
          <button
            type="button"
            onMouseEnter={() => setHovered("platform")}
            onMouseLeave={() =>
              setHovered((cur) => (cur === "platform" ? null : cur))
            }
            onClick={() => onToggleBucket(null)}
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md px-1.5 py-0.5 text-left transition-colors cursor-pointer",
              platformHighlighted
                ? "bg-hover-bg/80 text-foreground"
                : "text-muted-foreground hover:bg-hover-bg/65 hover:text-foreground",
            )}
          >
            <span
              className="h-2 w-2 rounded-full shrink-0"
              style={{ backgroundColor: colors.gateway }}
            />
            <span>{t("ops.traces.detail.platformOverhead")}</span>
            <span className="font-mono-tech tabular-nums font-semibold text-foreground">
              {formatTraceMs(breakdown.platformNs)}
            </span>
            <span className="font-mono-tech tabular-nums text-[11px]">
              {breakdown.platformPct.toFixed(1)}%
            </span>
          </button>

          {hasUpstream && (
            <button
              type="button"
              onMouseEnter={() => setHovered("upstream")}
              onMouseLeave={() =>
                setHovered((cur) => (cur === "upstream" ? null : cur))
              }
              onClick={() =>
                onToggleBucket(activeBucket === "upstream" ? null : "upstream")
              }
              aria-pressed={activeBucket === "upstream"}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-md px-1.5 py-0.5 text-left transition-colors cursor-pointer",
                activeBucket === "upstream"
                  ? "bg-primary-soft text-foreground font-medium"
                  : hovered === "upstream"
                    ? "bg-hover-bg/80 text-foreground"
                    : "text-muted-foreground hover:bg-hover-bg/65 hover:text-foreground",
                activeBucket !== null &&
                  activeBucket !== "upstream" &&
                  hovered !== "upstream" &&
                  "opacity-55",
              )}
            >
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
            </button>
          )}
        </div>
      </div>

      {/* Row 2: 100% normalized Platform Overhead breakdown (flush full-width aligned with Row 1) */}
      {breakdown.platformBuckets.length > 0 && (
        <div className="space-y-1.5 border-t border-border-subtle/70 pt-2.5">
          <div className="flex items-center justify-between gap-2 text-[11px] text-muted-foreground">
            <span className="font-medium text-foreground/85">
              {t("ops.traces.detail.platformBreakdown")}
            </span>
            <span className="font-mono-tech tabular-nums">
              {formatTraceMs(breakdown.platformNs)} (100%)
            </span>
          </div>

          <div
            role="group"
            aria-label={t("ops.traces.detail.platformBreakdown")}
            className="relative flex h-2.5 w-full items-center gap-0.5 rounded-full bg-muted overflow-visible"
          >
            {breakdown.platformBuckets.map((bucket) => {
              const active = activeBucket === bucket.key;
              const isHovered = hovered === bucket.key;
              const highlighted = isHovered || active;
              const dimmed =
                activeBucket !== null && !active && !isHovered;
              const label = bucketLabel(bucket.key);
              return (
                <button
                  key={bucket.key}
                  type="button"
                  title={`${label} · ${formatTraceMs(bucket.ns)} (${bucket.sharePct.toFixed(1)}%)`}
                  onMouseEnter={() => setHovered(bucket.key)}
                  onMouseLeave={() =>
                    setHovered((cur) => (cur === bucket.key ? null : cur))
                  }
                  onClick={() => onToggleBucket(active ? null : bucket.key)}
                  style={buildSegmentStyle(
                    bucket.visualPct,
                    colors[bucket.key],
                    highlighted,
                  )}
                  aria-pressed={active}
                  aria-label={`${label} ${formatTraceMs(bucket.ns)}`}
                  className={cn(
                    "relative h-full border-0 p-0 cursor-pointer rounded-[2px] first:rounded-l-full last:rounded-r-full transition-all duration-150 ease-out focus-visible:outline-none",
                    dimmed ? "opacity-30" : "opacity-95",
                  )}
                />
              );
            })}
          </div>

          <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 text-xs">
            {breakdown.platformBuckets.map((bucket) => {
              const active = activeBucket === bucket.key;
              const isHovered = hovered === bucket.key;
              const dimmed =
                activeBucket !== null && !active && !isHovered;
              return (
                <button
                  key={bucket.key}
                  type="button"
                  onMouseEnter={() => setHovered(bucket.key)}
                  onMouseLeave={() =>
                    setHovered((cur) => (cur === bucket.key ? null : cur))
                  }
                  onClick={() => onToggleBucket(active ? null : bucket.key)}
                  aria-pressed={active}
                  className={cn(
                    "inline-flex items-center gap-1.5 rounded-md px-1.5 py-0.5 text-left transition-colors cursor-pointer",
                    active
                      ? "bg-primary-soft text-foreground font-medium"
                      : isHovered
                        ? "bg-hover-bg/80 text-foreground"
                        : "text-muted-foreground hover:bg-hover-bg/65 hover:text-foreground",
                    dimmed && "opacity-55",
                  )}
                >
                  <span
                    className="h-2 w-2 rounded-full shrink-0"
                    style={{ backgroundColor: colors[bucket.key] }}
                  />
                  <span>{bucketLabel(bucket.key)}</span>
                  <span className="font-mono-tech tabular-nums font-medium text-foreground">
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
      )}
    </div>
  );
}
