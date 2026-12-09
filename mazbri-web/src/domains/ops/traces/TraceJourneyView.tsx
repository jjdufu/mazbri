import { useState } from "react";
import {
  ChevronDown,
  ChevronRight,
  ExternalLink,
  SlidersHorizontal,
} from "lucide-react";
import { Badge, Button, cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  classifySpanBucket,
  extractSpanSummary,
  getBucketColorMap,
  type AttributionBucketKey,
  type JourneyItem,
  type JourneyStepItem,
} from "./trace-journey";
import { formatTraceMs } from "./waterfall-layout";

export interface TraceJourneyViewProps {
  items: readonly JourneyItem[];
  selectedId: string;
  isDark: boolean;
  activeBucket: AttributionBucketKey | null;
  serviceColor: (service: string) => string;
  onInspectSpan: (spanId: string) => void;
  onOpenLinked: (traceId: string, spanId: string) => void;
}

export function TraceJourneyView({
  items,
  selectedId,
  isDark,
  activeBucket,
  serviceColor,
  onInspectSpan,
  onOpenLinked,
}: TraceJourneyViewProps) {
  const { t } = useT();
  const [expandedSteps, setExpandedSteps] = useState<Set<string>>(
    () => new Set(),
  );
  const bucketColors = getBucketColorMap(isDark);

  const toggleExpand = (stepId: string) => {
    setExpandedSteps((prev) => {
      const next = new Set(prev);
      if (next.has(stepId)) next.delete(stepId);
      else next.add(stepId);
      return next;
    });
  };

  const resolveTitle = (step: JourneyStepItem): string => {
    const base = step.titleKey
      ? t(`ops.traces.detail.journey.${step.titleKey}`)
      : (step.customTitle ?? step.serviceName);
    const withOrder = step.attemptOrder ? `${base} #${step.attemptOrder}` : base;
    return step.titleSuffix ? `${withOrder} · ${step.titleSuffix}` : withOrder;
  };

  let stepNumber = 0;

  return (
    <ol className="relative m-0 list-none p-0 divide-y divide-border-subtle/70">
      {items.map((item, idx) => {
        const isLast = idx === items.length - 1;

        if (item.type === "async") {
          stepNumber += 1;
          return (
            <li key={item.id} className="relative flex items-start gap-3 py-3">
              <div className="relative flex flex-col items-center pt-0.5 shrink-0">
                <span className="inline-flex h-5 w-5 items-center justify-center rounded-full border border-dashed border-border bg-muted/60 text-[11px] font-mono-tech text-muted-foreground">
                  {stepNumber}
                </span>
              </div>

              <div className="min-w-0 flex-1 flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2 min-w-0">
                  <span className="text-[13px] font-medium text-foreground">
                    {item.serviceName === "mazbri-gateway"
                      ? t("ops.traces.detail.journey.asyncPostResponse")
                      : t("ops.traces.detail.journey.asyncBilling")}
                  </span>
                  <span className="text-xs text-muted-foreground">
                    {t("ops.traces.detail.journey.asyncCount", {
                      count: item.links.length,
                    })}
                  </span>
                </div>

                <div className="flex flex-wrap items-center gap-1.5">
                  {item.links.map((link) => (
                    <Button
                      key={`${link.trace_id}-${link.span_id}`}
                      type="button"
                      variant="ghost"
                      size="xs"
                      onClick={() => onOpenLinked(link.trace_id, link.span_id)}
                      className="font-mono-tech gap-1 text-muted-foreground hover:text-foreground"
                    >
                      <span>{link.span_name}</span>
                      <ExternalLink className="h-3 w-3" />
                    </Button>
                  ))}
                </div>
              </div>
            </li>
          );
        }

        stepNumber += 1;
        const step = item;
        const canExpand = step.spans.length > 1;
        const spanMatchesBucket = (sp: (typeof step.spans)[number]) => {
          if (!activeBucket) return true;
          const transitNs =
            Math.max(0, sp.transit_req_ns ?? 0) +
            Math.max(0, sp.transit_resp_ns ?? 0);
          const spBucket: AttributionBucketKey =
            transitNs > 0 && transitNs >= Math.max(0, sp.self_duration_ns) * 0.5
              ? "transit"
              : classifySpanBucket(sp);
          return spBucket === activeBucket;
        };
        const stepMatchesBucket =
          !activeBucket ||
          step.bucket === activeBucket ||
          step.spans.some(spanMatchesBucket);
        const isExpanded =
          expandedSteps.has(step.id) ||
          (activeBucket !== null &&
            canExpand &&
            step.spans.some(spanMatchesBucket));
        const accentColor = step.error
          ? "var(--danger-fg)"
          : bucketColors[step.bucket];
        const statusNum = step.httpStatus ? Number(step.httpStatus) : NaN;
        const statusBad =
          step.error || (Number.isFinite(statusNum) && statusNum >= 400);
        const transitReq = Math.max(0, step.transitReqNs ?? 0);
        const transitResp = Math.max(0, step.transitRespNs ?? 0);
        const hasTransit =
          step.transitReqNs !== null &&
          step.transitReqNs !== undefined &&
          step.transitRespNs !== null &&
          step.transitRespNs !== undefined &&
          transitReq + transitResp > 0;

        return (
          <li
            key={step.id}
            className={cn(
              "relative py-2.5 transition-opacity",
              !stepMatchesBucket && "opacity-35",
            )}
          >
            {!isLast && (
              <span
                aria-hidden="true"
                className="pointer-events-none absolute left-[9.5px] top-8 bottom-0 border-l border-border-subtle"
              />
            )}

            <div className="flex items-start gap-3">
              <div className="relative z-10 pt-0.5 shrink-0">
                <span
                  className="inline-flex h-5 w-5 items-center justify-center rounded-full text-[11px] font-mono-tech font-semibold"
                  style={{
                    backgroundColor: `color-mix(in srgb, ${accentColor} 16%, transparent)`,
                    color: accentColor,
                  }}
                >
                  {stepNumber}
                </span>
              </div>

              <div className="min-w-0 flex-1 space-y-1.5">
                <div
                  onClick={() =>
                    canExpand
                      ? toggleExpand(step.id)
                      : onInspectSpan(step.primarySpanId)
                  }
                  className="group flex flex-wrap items-center justify-between gap-2 rounded-md px-1.5 py-0.5 -mx-1.5 cursor-pointer hover:bg-row-hover transition-colors"
                >
                  <div className="flex flex-wrap items-center gap-2 min-w-0">
                    <span
                      className={cn(
                        "text-[13px] font-medium truncate",
                        step.error ? "text-danger-fg" : "text-foreground",
                      )}
                    >
                      {resolveTitle(step)}
                    </span>

                    {step.subtitle && (
                      <span className="text-xs font-mono-tech text-muted-foreground truncate max-w-[360px]">
                        {step.subtitle}
                      </span>
                    )}

                    {step.topHotspot &&
                      !(hasTransit && step.topHotspot.bucket === "transit") && (
                        <span
                          className="inline-flex items-center gap-1 rounded-sm px-1.5 py-0.5 text-[11px] font-mono-tech tabular-nums"
                          style={{
                            backgroundColor: `color-mix(in srgb, ${bucketColors[step.topHotspot.bucket]} 14%, transparent)`,
                            color: bucketColors[step.topHotspot.bucket],
                          }}
                        >
                          <span>{step.topHotspot.name}</span>
                          <span>
                            {formatTraceMs(step.topHotspot.durationNs)}
                          </span>
                        </span>
                      )}

                    {hasTransit && (
                      <span
                        className="inline-flex items-center gap-1 rounded-sm px-1.5 py-0.5 text-[11px] font-mono-tech tabular-nums"
                        style={{
                          backgroundColor: `color-mix(in srgb, ${bucketColors.transit} 14%, transparent)`,
                          color: bucketColors.transit,
                        }}
                      >
                        <span>{t("ops.traces.detail.buckets.transit")}</span>
                        <span>
                          → {formatTraceMs(transitReq)} / ←{" "}
                          {formatTraceMs(transitResp)}
                        </span>
                      </span>
                    )}

                    {step.httpStatus && (
                      <Badge variant={statusBad ? "danger" : "success"}>
                        HTTP {step.httpStatus}
                      </Badge>
                    )}

                    {step.error && !step.httpStatus && (
                      <Badge variant="danger">
                        {t("ops.traces.detail.error")}
                      </Badge>
                    )}

                    {step.errorMessage && (
                      <span className="text-xs text-danger-fg truncate max-w-[260px]">
                        {step.errorMessage}
                      </span>
                    )}
                  </div>

                  <div className="flex items-center gap-3 shrink-0">
                    <div className="flex items-baseline gap-2 font-mono-tech tabular-nums">
                      <span
                        className={cn(
                          "text-xs",
                          step.sharePct >= 50
                            ? "font-semibold text-foreground"
                            : "text-foreground/90",
                        )}
                      >
                        {formatTraceMs(step.durationNs)}
                      </span>
                      {step.totalAttemptNs !== undefined && (
                        <span className="text-[11px] text-muted-foreground">
                          {t("ops.traces.detail.upstreamTotal", {
                            duration: formatTraceMs(step.totalAttemptNs),
                          })}
                        </span>
                      )}
                      <span className="w-11 text-right text-[11px] text-muted-foreground">
                        {step.sharePct.toFixed(1)}%
                      </span>
                    </div>

                    <button
                      type="button"
                      title={t("ops.traces.detail.inspect")}
                      aria-label={t("ops.traces.detail.inspect")}
                      onClick={(e) => {
                        e.stopPropagation();
                        onInspectSpan(step.primarySpanId);
                      }}
                      className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground opacity-65 group-hover:opacity-100 hover:bg-control-hover hover:text-foreground cursor-pointer transition-all"
                    >
                      <SlidersHorizontal className="h-3.5 w-3.5" />
                    </button>

                    {canExpand ? (
                      <span className="inline-flex h-6 w-5 items-center justify-center text-muted-foreground">
                        {isExpanded ? (
                          <ChevronDown className="h-3.5 w-3.5" />
                        ) : (
                          <ChevronRight className="h-3.5 w-3.5" />
                        )}
                      </span>
                    ) : (
                      <span className="w-5" />
                    )}
                  </div>
                </div>

                {isExpanded && canExpand && (
                  <div className="rounded-md border border-border-subtle bg-muted/30 divide-y divide-border-subtle/60 px-2 py-1">
                    {step.spans.map((sp) => {
                      const spSelected = selectedId === sp.span_id;
                      const sum = extractSpanSummary(sp);
                      return (
                        <button
                          key={sp.span_id}
                          type="button"
                          onClick={() => onInspectSpan(sp.span_id)}
                          className={cn(
                            "flex w-full items-center justify-between gap-2 rounded-sm px-2 py-1 text-left text-xs transition-colors cursor-pointer",
                            spSelected
                              ? "bg-primary-soft/80 text-foreground"
                              : "hover:bg-hover-bg/65",
                          )}
                        >
                          <div className="flex items-center gap-2 min-w-0">
                            <span
                              className="h-1.5 w-1.5 rounded-full shrink-0"
                              style={{
                                backgroundColor: sp.error
                                  ? "var(--danger-fg)"
                                  : serviceColor(sp.service_name),
                              }}
                            />
                            <span
                              className={cn(
                                "truncate font-mono-tech",
                                sp.error
                                  ? "text-danger-fg font-medium"
                                  : "text-foreground",
                              )}
                            >
                              {sp.span_name}
                            </span>
                            {sum.inlineTag && (
                              <span className="truncate text-[11px] text-muted-foreground">
                                {sum.inlineTag}
                              </span>
                            )}
                          </div>
                          <div className="flex items-center gap-2 shrink-0 font-mono-tech tabular-nums text-[11px]">
                            <span className="text-foreground">
                              {formatTraceMs(sp.duration_ns)}
                            </span>
                            {sp.child_count > 0 && (
                              <span className="text-muted-foreground">
                                {t("ops.traces.detail.selfShort")}{" "}
                                {formatTraceMs(sp.self_duration_ns)}
                              </span>
                            )}
                          </div>
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>
            </div>
          </li>
        );
      })}
    </ol>
  );
}
