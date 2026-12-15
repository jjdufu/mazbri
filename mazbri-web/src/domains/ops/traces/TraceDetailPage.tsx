import React, { useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useParams, useSearchParams } from "react-router";
import {
  AlertTriangle,
  ArrowLeft,
  ChevronDown,
  ChevronRight,
  Loader2,
} from "lucide-react";
import {
  Badge,
  Button,
  Card,
  CopyableText,
  DataTablePage,
  DetailKeyValueGrid,
  Drawer,
  EmptyState,
  IconButton,
  SegmentedControl,
  StatusBadge,
  Tabs,
  cn,
  type DataTableColumn,
  type EntityDetailMetaItem,
} from "@/components/ui";
import { getChartThemeTokens } from "@/components/charts/chartTokens";
import { fetchCallStages } from "@/api/call-monitor";
import { fetchTrace, fetchTraceBilling } from "@/api/traces";
import { useT } from "@/locales";
import { useThemeStore } from "@/stores/theme";
import type {
  CallStageAccessRow,
  CallStageEntry,
} from "@/types/api/call-monitor";
import type {
  LinkedSpan,
  TraceBillingRow,
  TraceDetail,
  TraceSpan,
  TraceSpanEvent,
  TraceSpanLink,
} from "@/types/api/traces";
import {
  formatCodeFilePath,
  formatDateTime,
  formatMoney,
} from "@/utils/format";
import { HttpError } from "@/utils/http/error";
import {
  buildCallsRoute,
  buildTraceRoute,
  buildTraceSearchRoute,
} from "@/utils/ops/opsRoutes";
import { showErrorToast } from "@/utils/ui/message-guard";
import { toLocationHref } from "../shared/opsHelpers";
import { StageBreakdown } from "../traffic/StageBreakdown";
import { formatUsAsMs } from "../traffic/stage-breakdown";
import { TraceAttributionBar } from "./TraceAttributionBar";
import { TraceJourneyView } from "./TraceJourneyView";
import { TraceRankingView } from "./TraceRankingView";
import {
  buildTraceJourney,
  classifySpanBucket,
  computeLatencyBreakdown,
  computeSpanRanking,
  extractSpanSummary,
  extractTraceBusinessMeta,
  getBucketColorMap,
  splitSpanAttributes,
  type AttributionBucketKey,
} from "./trace-journey";
import {
  WATERFALL_ROW_HEIGHT,
  WATERFALL_VIEWPORT_HEIGHT,
  computeSelfSegments,
  computeTreeConnectors,
  computeWaterfallWindow,
  createWaterfallProjector,
  findFoldableUpstream,
  formatTraceMs,
  resolveWaterfallDurPlacement,
  type WaterfallScaleMode,
} from "./waterfall-layout";

const SELF_BADGE_THRESHOLD_NS = 50_000;

type TraceViewMode = "journey" | "ranking" | "waterfall";

function parseInitialViewMode(raw: string | null): TraceViewMode {
  if (raw === "waterfall" || raw === "ranking" || raw === "journey") {
    return raw;
  }
  return "journey";
}

function KeyValueList({ value }: { value: Record<string, unknown> }) {
  const entries = Object.entries(value ?? {}).sort(([a], [b]) =>
    a.localeCompare(b),
  );
  if (!entries.length) {
    return <div className="text-xs text-muted-foreground">—</div>;
  }
  return (
    <dl className="grid grid-cols-[max-content_minmax(0,1fr)] gap-x-3 gap-y-1 text-xs">
      {entries.map(([k, v]) => {
        const raw = typeof v === "string" ? v : JSON.stringify(v);
        const display =
          k === "code.file.path" && typeof v === "string"
            ? formatCodeFilePath(v)
            : raw;
        return (
          <React.Fragment key={k}>
            <dt className="text-muted-foreground font-mono-tech">{k}</dt>
            <dd
              title={display !== raw ? raw : undefined}
              className="m-0 break-all font-mono-tech text-foreground"
            >
              {display}
            </dd>
          </React.Fragment>
        );
      })}
    </dl>
  );
}

function isErrorEvent(ev: TraceSpanEvent): boolean {
  const lower = (ev.name ?? "").toLowerCase();
  return lower.includes("exception") || lower.includes("error");
}

function defaultSelection(d: TraceDetail, wantedSpan: string): string {
  if (wantedSpan && d.spans.some((s) => s.span_id === wantedSpan)) {
    return wantedSpan;
  }
  const firstError = d.spans.find((s) => s.error);
  if (firstError) return firstError.span_id;
  const longest = (list: TraceSpan[]) =>
    list.reduce<TraceSpan | null>(
      (best, s) => (!best || s.duration_ns > best.duration_ns ? s : best),
      null,
    );
  const critical = d.spans.filter((s) => s.critical && s.depth > 0);
  const client = longest(
    critical.filter((s) => s.span_kind === "SPAN_KIND_CLIENT"),
  );
  return (
    client?.span_id ?? longest(critical)?.span_id ?? d.spans[0]?.span_id ?? ""
  );
}

export function TraceDetailPage() {
  const { t } = useT();
  const isDark = useThemeStore((s) => s.isDark);
  const navigate = useNavigate();
  const params = useParams<{ traceId: string }>();
  const [searchParams, setSearchParams] = useSearchParams();

  const traceId = (params.traceId ?? "").toLowerCase();
  const [loading, setLoading] = useState(false);
  const [missing, setMissing] = useState(false);
  const [detail, setDetail] = useState<TraceDetail | null>(null);
  const [selectedId, setSelectedId] = useState("");
  const [inspectorOpen, setInspectorOpen] = useState(() =>
    Boolean(searchParams.get("span")),
  );
  const [showTechAttrs, setShowTechAttrs] = useState(false);
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set());
  const [viewMode, setViewMode] = useState<TraceViewMode>(() =>
    parseInitialViewMode(searchParams.get("view")),
  );
  const [scaleMode, setScaleMode] = useState<WaterfallScaleMode>("linear");
  const [activeBucket, setActiveBucket] =
    useState<AttributionBucketKey | null>(null);
  const [excludeUpstream, setExcludeUpstream] = useState(true);
  const [panelTab, setPanelTab] = useState<"attributes" | "events" | "links">(
    "attributes",
  );
  const [bottomTab, setBottomTab] = useState<"logs" | "billing">("logs");

  const [callsLoading, setCallsLoading] = useState(false);
  const [calls, setCalls] = useState<CallStageAccessRow[]>([]);
  const [stages, setStages] = useState<CallStageEntry[]>([]);
  const [billingLoading, setBillingLoading] = useState(false);
  const [billing, setBilling] = useState<TraceBillingRow[]>([]);
  const [billingError, setBillingError] = useState("");
  const [waterfallScrollTop, setWaterfallScrollTop] = useState(0);
  const waterfallScrollerRef = useRef<HTMLDivElement | null>(null);

  const seqRef = useRef(0);

  const startHint = useMemo<{ start?: number; end?: number }>(() => {
    const rawStart = Number(searchParams.get("start"));
    const rawEnd = Number(searchParams.get("end"));
    if (!Number.isFinite(rawStart) || rawStart <= 0) return {};
    const start = Math.max(1, Math.floor(rawStart) - 900);
    const end =
      Number.isFinite(rawEnd) && rawEnd > start
        ? Math.floor(rawEnd)
        : Math.floor(rawStart) + 3 * 3600;
    return { start, end };
  }, [searchParams]);

  useEffect(() => {
    if (!/^[0-9a-f]{32}$/.test(traceId)) {
      showErrorToast(t("ops.traces.invalidId"));
      return;
    }

    const mine = ++seqRef.current;
    const ctrl = new AbortController();
    const wantedSpan = searchParams.get("span") ?? "";
    const fallbackReq = searchParams.get("request_id") ?? "";

    setMissing(false);
    setDetail(null);
    setCollapsed(new Set());
    setActiveBucket(null);
    setExcludeUpstream(true);
    setInspectorOpen(Boolean(wantedSpan));
    setShowTechAttrs(false);
    setScaleMode("linear");
    setLoading(true);
    setCallsLoading(true);
    setCalls([]);
    setStages([]);
    setBilling([]);
    setBillingError("");
    setWaterfallScrollTop(0);

    const tracePromise: Promise<TraceDetail | null> = fetchTrace(
      traceId,
      startHint,
      ctrl.signal,
    )
      .then((res) => {
        if (mine !== seqRef.current || ctrl.signal.aborted) return null;
        setDetail(res);
        setSelectedId(defaultSelection(res, wantedSpan));
        const hasFoldable = Boolean(
          findFoldableUpstream(res.start_ns, res.end_ns, res.spans),
        );
        setScaleMode(hasFoldable ? "fold-upstream" : "linear");
        return res;
      })
      .catch((error: unknown) => {
        if (mine !== seqRef.current || ctrl.signal.aborted) return null;
        if (error instanceof HttpError && error.code === 404) {
          setMissing(true);
        } else {
          showErrorToast(t("ops.traces.loadFailed"));
        }
        return null;
      })
      .finally(() => {
        if (mine === seqRef.current) setLoading(false);
      });

    (async () => {
      try {
        let res = await fetchCallStages({ trace_id: traceId }, ctrl.signal);
        if (!res.calls.length && fallbackReq) {
          res = await fetchCallStages({ request_id: fallbackReq }, ctrl.signal);
        }
        if (mine !== seqRef.current || ctrl.signal.aborted) return;
        const rows = res.calls ?? [];
        setCalls(rows);
        setStages(res.stages ?? []);
        const ids = [...new Set(rows.map((c) => c.request_id).filter(Boolean))];
        if (ids.length > 0) {
          const uuidRe =
            /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
          const tenantIds = [
            ...new Set(
              rows
                .map((c) => (c.tenant_id ?? "").trim())
                .filter((id) => uuidRe.test(id)),
            ),
          ].slice(0, 50);

          if (rows.length > 0 && tenantIds.length === 0) {
            setBilling([]);
            return;
          }

          const callTs = rows
            .map((c) => Date.parse(c.timestamp))
            .filter((ms) => Number.isFinite(ms) && ms > 0)
            .map((ms) => Math.floor(ms / 1000));

          let winStart: number | undefined;
          let winEnd: number | undefined;
          if (callTs.length > 0) {
            const minTs = Math.min(...callTs);
            const maxTs = Math.max(...callTs);
            winStart = Math.max(1, minTs - 120);
            winEnd = Math.min(maxTs + 120, winStart + 7200);
          } else {
            const traceDetail = await tracePromise;
            if (mine !== seqRef.current || ctrl.signal.aborted) return;
            if (traceDetail && traceDetail.start_ns > 0) {
              const startSec = Math.floor(traceDetail.start_ns / 1e9);
              const endSec =
                traceDetail.end_ns >= traceDetail.start_ns
                  ? Math.ceil(traceDetail.end_ns / 1e9)
                  : startSec;
              winStart = Math.max(1, startSec - 120);
              winEnd = Math.min(endSec + 120, winStart + 7200);
            } else if (
              startHint.start !== undefined &&
              startHint.end !== undefined
            ) {
              winStart = startHint.start;
              winEnd = Math.min(startHint.end, startHint.start + 7200);
            }
          }

          setBillingLoading(true);
          try {
            const billRows = await fetchTraceBilling(
              ids.slice(0, 50),
              ctrl.signal,
              {
                tenantIds,
                start: winStart,
                end: winEnd,
              },
            );
            if (mine === seqRef.current && !ctrl.signal.aborted) {
              setBilling(billRows ?? []);
            }
          } catch (err: unknown) {
            if (mine === seqRef.current && !ctrl.signal.aborted) {
              setBillingError(
                err instanceof HttpError && err.code === 403
                  ? t("ops.traces.billing.forbidden")
                  : t("ops.traces.billing.loadFailed"),
              );
            }
          } finally {
            if (mine === seqRef.current) setBillingLoading(false);
          }
        }
      } catch {
        if (mine === seqRef.current) {
          setCalls([]);
          setStages([]);
        }
      } finally {
        if (mine === seqRef.current) setCallsLoading(false);
      }
    })();

    return () => ctrl.abort();
  }, [traceId]);

  const palette = useMemo(
    () => getChartThemeTokens(isDark).palette,
    [isDark],
  );
  const bucketColors = useMemo(() => getBucketColorMap(isDark), [isDark]);

  const serviceIndex = useMemo(() => {
    const map = new Map<string, number>();
    (detail?.services ?? []).forEach((s, i) => map.set(s, i));
    return map;
  }, [detail?.services]);

  const serviceColor = (service: string): string => {
    const idx = serviceIndex.get(service);
    if (idx !== undefined) return palette[idx % palette.length]!;
    let hash = 0;
    for (const ch of service) hash = (hash * 31 + ch.charCodeAt(0)) >>> 0;
    return palette[hash % palette.length]!;
  };

  const bizMeta = useMemo(
    () => (detail ? extractTraceBusinessMeta(detail) : null),
    [detail],
  );

  const breakdown = useMemo(
    () => (detail ? computeLatencyBreakdown(detail) : null),
    [detail],
  );

  const journeyItems = useMemo(
    () => (detail ? buildTraceJourney(detail) : []),
    [detail],
  );

  const rankingRows = useMemo(
    () => (detail ? computeSpanRanking(detail, excludeUpstream) : []),
    [detail, excludeUpstream],
  );

  const errorCount = useMemo(
    () => detail?.spans.filter((s) => s.error).length ?? 0,
    [detail?.spans],
  );

  const childrenByParent = useMemo(() => {
    const map = new Map<string, TraceSpan[]>();
    for (const span of detail?.spans ?? []) {
      if (!span.parent_span_id) continue;
      const list = map.get(span.parent_span_id);
      if (list) list.push(span);
      else map.set(span.parent_span_id, [span]);
    }
    return map;
  }, [detail?.spans]);

  const foldableUpstream = useMemo(() => {
    if (!detail) return null;
    return findFoldableUpstream(detail.start_ns, detail.end_ns, detail.spans);
  }, [detail]);

  const projector = useMemo(() => {
    if (!detail) return createWaterfallProjector(0, 1, "linear", null);
    return createWaterfallProjector(
      detail.start_ns,
      detail.end_ns,
      scaleMode,
      foldableUpstream,
    );
  }, [detail, scaleMode, foldableUpstream]);

  const visibleRows = useMemo(() => {
    if (!detail) return [];
    const visibleSpans: TraceSpan[] = [];
    let hideBelow: number | null = null;
    for (const span of detail.spans) {
      if (hideBelow !== null) {
        if (span.depth > hideBelow) continue;
        hideBelow = null;
      }
      visibleSpans.push(span);
      if (collapsed.has(span.span_id)) hideBelow = span.depth;
    }

    const indents = computeTreeConnectors(visibleSpans.map((s) => s.depth));
    const selfPrefix = t("ops.traces.detail.selfShort");

    return visibleSpans.map((span, idx) => {
      const startPct = projector.project(span.start_ns);
      const endPct = projector.project(span.end_ns);
      const safeLeft = Math.max(0, Math.min(100, startPct));
      const safeWidth = Math.min(
        Math.max(0.3, endPct - startPct),
        100 - safeLeft,
      );
      const isContainer = span.child_count > 0 && !collapsed.has(span.span_id);
      const directChildren = isContainer
        ? (childrenByParent.get(span.span_id) ?? [])
        : [];
      const selfSegments = isContainer
        ? computeSelfSegments(span, directChildren, projector.project)
        : [];
      const baseDur = formatTraceMs(span.duration_ns);
      const durLabel =
        span.child_count > 0 && span.self_duration_ns >= SELF_BADGE_THRESHOLD_NS
          ? `${baseDur} · ${selfPrefix} ${formatTraceMs(span.self_duration_ns)}`
          : baseDur;
      const summary = extractSpanSummary(span);
      const bucket =
        span.transit_req_ns !== null || span.transit_resp_ns !== null
          ? ("transit" as const)
          : classifySpanBucket(span);

      return {
        span,
        indent: indents[idx]!,
        left: safeLeft,
        width: safeWidth,
        isContainer,
        selfSegments,
        durLabel,
        durPlacement: resolveWaterfallDurPlacement(safeLeft, safeWidth),
        inlineTag: summary.inlineTag,
        bucket,
      };
    });
  }, [detail, collapsed, projector, childrenByParent, t]);

  const selected = useMemo(
    () => detail?.spans.find((s) => s.span_id === selectedId) ?? null,
    [detail?.spans, selectedId],
  );

  const splitAttrs = useMemo(
    () => splitSpanAttributes(selected?.attributes),
    [selected?.attributes],
  );

  const spanEvents = useMemo<TraceSpanEvent[]>(() => {
    const ev = selected?.events;
    return Array.isArray(ev) ? (ev as TraceSpanEvent[]) : [];
  }, [selected?.events]);

  const spanLinks = useMemo<TraceSpanLink[]>(() => {
    const links = selected?.links;
    if (!Array.isArray(links)) return [];
    return (links as TraceSpanLink[]).filter((l) => l && l.trace_id && l.span_id);
  }, [selected?.links]);

  const spanLinkedFrom = useMemo<LinkedSpan[]>(
    () =>
      (detail?.linked_from ?? []).filter(
        (l) => l.linked_span_id === selectedId,
      ),
    [detail?.linked_from, selectedId],
  );

  const inspectSpan = (id: string) => {
    setSelectedId(id);
    setInspectorOpen(true);
    setShowTechAttrs(false);
    setPanelTab("attributes");
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        next.set("span", id);
        return next;
      },
      { replace: true },
    );
  };

  const closeInspector = () => {
    setInspectorOpen(false);
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        next.delete("span");
        return next;
      },
      { replace: true },
    );
  };

  const openLinked = (targetTraceId: string, spanId: string) => {
    if (targetTraceId === traceId) {
      inspectSpan(spanId);
      return;
    }
    void navigate(
      toLocationHref(
        buildTraceRoute(targetTraceId, {
          span: spanId,
          start: startHint.start,
          end: startHint.end,
        }),
      ),
    );
  };

  const primaryFallbackCall = useMemo(
    () =>
      calls.find((c) => c.target === "gateway") ??
      calls[0] ??
      null,
    [calls],
  );

  const metaItems = useMemo<EntityDetailMetaItem[]>(() => {
    if (!detail) {
      if (!missing || !primaryFallbackCall) return [];
      const fallbackItems: EntityDetailMetaItem[] = [
        {
          label: t("ops.traces.detail.startedAt"),
          value: (
            <span className="font-mono-tech tabular-nums">
              {formatDateTime(primaryFallbackCall.timestamp)}
            </span>
          ),
        },
      ];
      if (primaryFallbackCall.tenant_code) {
        fallbackItems.push({
          label: t("ops.traces.form.tenant"),
          value: (
            <span className="font-mono-tech">
              {primaryFallbackCall.tenant_code}
            </span>
          ),
        });
      }
      if (primaryFallbackCall.supplier_code) {
        fallbackItems.push({
          label: t("ops.calls.stages.columns.supplier"),
          value: (
            <span className="font-mono-tech">
              {primaryFallbackCall.supplier_code}
            </span>
          ),
        });
      }
      fallbackItems.push({
        label: t("ops.traces.columns.duration"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {formatUsAsMs(primaryFallbackCall.duration_us)}
          </span>
        ),
      });
      return fallbackItems;
    }
    const items: EntityDetailMetaItem[] = [
      {
        label: t("ops.traces.detail.startedAt"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {formatDateTime(Math.floor(detail.start_ns / 1e6))}
          </span>
        ),
      },
    ];
    if (bizMeta?.tenantCode) {
      items.push({
        label: t("ops.traces.form.tenant"),
        value: (
          <span className="font-mono-tech">{bizMeta.tenantCode}</span>
        ),
      });
    }
    if (bizMeta?.productId) {
      items.push({
        label: t("ops.traces.form.product"),
        value: (
          <span className="font-mono-tech">{bizMeta.productId}</span>
        ),
      });
    }
    if (bizMeta?.supplierCode) {
      items.push({
        label: t("ops.calls.stages.columns.supplier"),
        value: (
          <span className="font-mono-tech">{bizMeta.supplierCode}</span>
        ),
      });
    }
    if (errorCount > 0) {
      items.push({
        label: t("ops.traces.columns.errors"),
        value: (
          <span className="font-mono-tech tabular-nums text-danger-fg font-semibold">
            {errorCount}
          </span>
        ),
      });
    }
    return items;
  }, [detail, missing, primaryFallbackCall, bizMeta, errorCount, t]);

  const businessEndpoint = useMemo(() => {
    const gatewayCall = calls.find((c) => c.target === "gateway") ?? calls[0];
    if (gatewayCall?.path && gatewayCall.path !== "/api/v1/gateway") {
      return gatewayCall.path;
    }
    return "";
  }, [calls]);

  const handleViewModeChange = (next: TraceViewMode) => {
    setViewMode(next);
    setSearchParams(
      (prev) => {
        const updated = new URLSearchParams(prev);
        if (next === "journey") updated.delete("view");
        else updated.set("view", next);
        return updated;
      },
      { replace: true },
    );
  };

  const viewTabs = useMemo(
    () => [
      { key: "journey" as const, label: t("ops.traces.detail.views.journey") },
      { key: "ranking" as const, label: t("ops.traces.detail.views.ranking") },
      {
        key: "waterfall" as const,
        label: t("ops.traces.detail.views.waterfall"),
      },
    ],
    [t],
  );

  const logColumns = useMemo<DataTableColumn<CallStageAccessRow>[]>(
    () => [
      {
        id: "timestamp",
        header: t("ops.calls.stages.columns.time"),
        width: 150,
        maxWidth: 170,
        mono: true,
        cell: (r) => formatDateTime(r.timestamp),
      },
      {
        id: "target",
        header: t("ops.calls.stages.columns.source"),
        minWidth: 84,
        accessorKey: "target",
      },
      {
        id: "request_id",
        header: t("ops.traces.columns.requestId"),
        width: 164,
        maxWidth: 184,
        mono: true,
        cell: (r) => (
          <CopyableText
            value={r.request_id}
            mono
            middleEllipsis
            onTextClick={(e) => {
              e.stopPropagation();
              void navigate(
                toLocationHref(
                  buildCallsRoute({
                    tab: "customer",
                    filters: { request_id: r.request_id },
                  }),
                ),
              );
            }}
          />
        ),
      },
      {
        id: "channel_code",
        header: `${t("ops.calls.stages.columns.channel")} / ${t("ops.calls.stages.columns.supplier")}`,
        minWidth: 124,
        textValue: (r) =>
          [r.channel_code, r.supplier_code].filter(Boolean).join(" "),
        cell: (r) => (
          <div className="min-w-0 leading-tight">
            {r.channel_code ? (
              <CopyableText value={r.channel_code} mono truncate />
            ) : (
              <span className="text-muted-foreground">—</span>
            )}
            {r.supplier_code && (
              <div className="mt-0.5 truncate font-mono-tech text-[11px] text-muted-foreground">
                {r.supplier_code}
              </div>
            )}
          </div>
        ),
      },
      {
        id: "status_code",
        header: t("ops.calls.stages.columns.status"),
        width: 80,
        maxWidth: 92,
        align: "right",
        mono: true,
        accessorKey: "status_code",
      },
      {
        id: "duration_us",
        header: t("ops.calls.stages.columns.duration"),
        width: 100,
        maxWidth: 116,
        align: "right",
        mono: true,
        sortable: true,
        sortValue: (r) => r.duration_us,
        cell: (r) => formatUsAsMs(r.duration_us),
      },
      {
        id: "upstream_service_time_us",
        header: t("ops.traces.detail.upstreamDuration"),
        width: 128,
        maxWidth: 144,
        align: "right",
        mono: true,
        sortable: true,
        sortValue: (r) => r.upstream_service_time_us,
        cell: (r) => (
          <span className="whitespace-nowrap">
            {formatUsAsMs(r.upstream_service_time_us)}
          </span>
        ),
      },
      {
        id: "internal_us",
        header: t("ops.traces.detail.platformDuration"),
        width: 128,
        maxWidth: 144,
        align: "right",
        mono: true,
        sortable: true,
        sortValue: (r) => r.internal_us,
        cell: (r) => {
          const inner = formatUsAsMs(r.internal_us);
          const dep =
            r.dependency_wait_us !== undefined
              ? formatUsAsMs(r.dependency_wait_us)
              : null;
          return (
            <span
              className="whitespace-nowrap"
              title={
                dep
                  ? `${t("ops.traces.detail.platformDuration")}: ${inner} · ${t("ops.traces.detail.dependencyDuration")}: ${dep}`
                  : undefined
              }
            >
              {inner}
            </span>
          );
        },
      },
      {
        id: "error_code",
        header: t("ops.calls.stages.columns.errorCode"),
        minWidth: 88,
        accessorKey: "error_code",
      },
    ],
    [t, navigate],
  );

  const billingColumns = useMemo<DataTableColumn<TraceBillingRow>[]>(
    () => [
      {
        id: "request_id",
        header: t("ops.traces.columns.requestId"),
        width: 164,
        maxWidth: 184,
        mono: true,
        cell: (r) => <CopyableText value={r.request_id} mono middleEllipsis />,
      },
      {
        id: "outbox_status",
        header: t("ops.traces.detail.outbox"),
        width: 96,
        accessorKey: "outbox_status",
      },
      {
        id: "retry_count",
        header: t("ops.traces.billing.retries"),
        width: 72,
        align: "right",
        mono: true,
        accessorKey: "retry_count",
      },
      {
        id: "product_id",
        header: t("ops.traces.form.product"),
        minWidth: 108,
        cell: (r) =>
          r.product_id ? (
            <CopyableText value={r.product_id} mono truncate />
          ) : (
            "—"
          ),
      },
      {
        id: "billable_units",
        header: t("ops.traces.billing.units"),
        width: 78,
        align: "right",
        mono: true,
        accessorKey: "billable_units",
      },
      {
        id: "billable_amount",
        header: t("ops.traces.billing.amount"),
        width: 104,
        align: "right",
        mono: true,
        cell: (r) => formatMoney(r.billable_amount),
      },
      {
        id: "charge_status",
        header: t("ops.traces.billing.charge"),
        width: 92,
        accessorKey: "charge_status",
      },
      {
        id: "processed_at",
        header: t("ops.traces.billing.processedAt"),
        width: 148,
        mono: true,
        cell: (r) => (r.processed_at ? formatDateTime(r.processed_at) : "—"),
      },
      {
        id: "error_message",
        header: t("ops.traces.billing.error"),
        minWidth: 136,
        accessorKey: "error_message",
      },
    ],
    [t],
  );

  const hasFallbackRecords = calls.length > 0 || stages.length > 0;
  const expiredFallback = missing && !detail && hasFallbackRecords;
  const bothEmpty = missing && !detail && !callsLoading && !hasFallbackRecords;

  const httpStatusNum = bizMeta?.httpStatus
    ? Number(bizMeta.httpStatus)
    : expiredFallback && primaryFallbackCall
      ? primaryFallbackCall.status_code
      : NaN;
  const statusDisplay = bizMeta?.httpStatus
    ? bizMeta.httpStatus
    : expiredFallback && primaryFallbackCall?.status_code
      ? String(primaryFallbackCall.status_code)
      : "";
  const headerBadge = (
    <>
      {expiredFallback && (
        <Badge variant="warning">
          {t("ops.traces.fallback.expiredBadge")}
        </Badge>
      )}
      {statusDisplay && (
        <Badge
          variant={
            Number.isFinite(httpStatusNum) && httpStatusNum >= 400
              ? "danger"
              : "outline"
          }
          className="font-mono-tech"
        >
          HTTP {statusDisplay}
        </Badge>
      )}
    </>
  );

  const hasTechSection =
    Boolean(selected?.span_id) ||
    Object.keys(splitAttrs.technical).length > 0 ||
    Object.keys(selected?.resource ?? {}).length > 0;

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-4 min-w-0">
      {/* Unified borderless sub-header: back + trace subtitle on left, right-aligned inline tabs */}
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 pb-1 shrink-0">
        <div className="flex flex-wrap items-center gap-2 min-w-0">
          <IconButton
            size="sm"
            onClick={() =>
              void navigate(toLocationHref(buildTraceSearchRoute()))
            }
            aria-label={t("ops.traces.detail.back")}
            title={t("ops.traces.detail.back")}
            className="h-7 w-7 shrink-0 border border-control-border bg-control-bg hover:bg-control-hover hover:border-border-hover"
          >
            <ArrowLeft className="h-3.5 w-3.5" />
          </IconButton>
          {traceId && (
            <div className="inline-flex items-center gap-1.5 text-xs min-w-0 leading-none">
              <span className="text-muted-foreground shrink-0">
                {t("ops.traces.columns.traceId")}
              </span>
              <CopyableText value={traceId} mono className="text-foreground" />
            </div>
          )}
        </div>

        {detail && (
          <Tabs
            variant="inline"
            align="right"
            items={viewTabs}
            value={viewMode}
            onChange={handleViewModeChange}
          />
        )}
      </div>

      <div className="flex flex-col flex-1 min-h-0 overflow-y-auto gap-5 min-w-0">
      {(loading || (missing && callsLoading)) && !detail ? (
        <Card className="shrink-0 flex items-center justify-center gap-2 py-16 text-xs text-muted-foreground">
          <Loader2 className="h-4 w-4 animate-spin text-primary" />
          <span>{t("layout.loading")}</span>
        </Card>
      ) : bothEmpty ? (
        <Card className="shrink-0 py-16">
          <EmptyState
            title={t("ops.traces.fallback.title")}
            action={
              <span className="text-xs text-muted-foreground">
                {t("ops.traces.fallback.description")}
              </span>
            }
          />
        </Card>
      ) : expiredFallback ? (
        <Card className="shrink-0 p-4 space-y-3">
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle pb-2.5">
            <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 min-w-0">
              <h3 className="text-xs font-semibold text-foreground">
                {t("ops.traces.fallback.stageFallbackTitle")}
              </h3>
              {headerBadge}
            </div>
            <span className="inline-flex items-center gap-1.5 text-xs text-warning-fg">
              <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
              <span>{t("ops.traces.fallback.expiredBadge")}</span>
            </span>
          </div>
          {metaItems.length > 0 && (
            <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs">
              {metaItems.map((item, idx) => (
                <div key={idx} className="inline-flex items-center gap-1.5">
                  <span className="text-muted-foreground">{item.label}</span>
                  <span className="font-medium text-foreground">
                    {item.value}
                  </span>
                </div>
              ))}
            </div>
          )}
          <StageBreakdown
            traceId={traceId}
            requestId={primaryFallbackCall?.request_id}
            timestamp={primaryFallbackCall?.timestamp}
            totalDurationUs={primaryFallbackCall?.duration_us}
            stages={stages}
            calls={calls}
          />
        </Card>
      ) : detail ? (
        <Card className="shrink-0 p-4 space-y-4 overflow-x-auto no-scrollbar">
          <div className="space-y-3 border-b border-border-subtle pb-3.5">
            {/* Compact Trace Identity & Meta strip */}
            <div className="space-y-1.5">
              <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1.5 text-xs">
                <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 min-w-0">
                  {businessEndpoint && (
                    <span className="font-mono-tech font-semibold text-foreground truncate">
                      {businessEndpoint}
                    </span>
                  )}
                  <StatusBadge status={errorCount > 0 ? "ERROR" : "OK"} />
                  {headerBadge}
                </div>
                <span className="inline-flex items-center gap-1.5 shrink-0 text-muted-foreground">
                  <span>{t("ops.traces.columns.duration")}</span>
                  <span className="font-mono-tech tabular-nums font-semibold text-foreground">
                    {detail.duration_ms.toFixed(2)} ms
                  </span>
                </span>
              </div>
              {metaItems.length > 0 && (
                <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs">
                  {metaItems.map((item, idx) => (
                    <div key={idx} className="inline-flex items-center gap-1.5">
                      <span className="text-muted-foreground">
                        {item.label}
                      </span>
                      <span className="font-medium text-foreground">
                        {item.value}
                      </span>
                    </div>
                  ))}
                </div>
              )}
            </div>

            {breakdown && (
              <TraceAttributionBar
                breakdown={breakdown}
                isDark={isDark}
                activeBucket={activeBucket}
                onToggleBucket={setActiveBucket}
              />
            )}
          </div>

          {viewMode === "journey" && (
            <TraceJourneyView
              items={journeyItems}
              selectedId={selectedId}
              isDark={isDark}
              activeBucket={activeBucket}
              serviceColor={serviceColor}
              onInspectSpan={inspectSpan}
              onOpenLinked={openLinked}
            />
          )}

          {viewMode === "ranking" && (
            <TraceRankingView
              rows={rankingRows}
              selectedId={selectedId}
              isDark={isDark}
              excludeUpstream={excludeUpstream}
              activeBucket={activeBucket}
              serviceColor={serviceColor}
              onExcludeUpstreamChange={setExcludeUpstream}
              onSelectSpan={inspectSpan}
            />
          )}

          {viewMode === "waterfall" && (
            <div className="space-y-2.5">
              <div className="flex flex-wrap items-center gap-3 text-xs text-muted-foreground">
                {(breakdown?.buckets ?? []).map((b) => (
                  <span key={b.key} className="inline-flex items-center gap-1.5">
                    <span
                      className="h-2.5 w-2.5 rounded-sm shrink-0"
                      style={{ backgroundColor: bucketColors[b.key] }}
                    />
                    <span>{t(`ops.traces.detail.buckets.${b.key}`)}</span>
                  </span>
                ))}
                <span className="inline-flex items-center gap-1.5">
                  <span className="h-2.5 w-2.5 rounded-sm border-2 border-warning-fg shrink-0" />
                  <span>{t("ops.traces.detail.criticalPath")}</span>
                </span>
                <span className="inline-flex items-center gap-1.5">
                  <span className="h-2.5 w-2.5 rounded-sm bg-danger-fg shrink-0" />
                  <span>{t("ops.traces.detail.error")}</span>
                </span>
                <span className="font-mono-tech tabular-nums text-[11px]">
                  {detail.spans.length} {t("ops.traces.columns.spans")}
                </span>

                <div className="ml-auto flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    variant="ghost"
                    size="xs"
                    onClick={() => setCollapsed(new Set())}
                  >
                    {t("ops.traces.detail.expandAll")}
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="xs"
                    onClick={() =>
                      setCollapsed(
                        new Set(
                          detail.spans
                            .filter((s) => s.depth >= 1 && s.child_count > 0)
                            .map((s) => s.span_id),
                        ),
                      )
                    }
                  >
                    {t("ops.traces.detail.collapseAll")}
                  </Button>
                  {foldableUpstream && (
                    <SegmentedControl
                      value={scaleMode}
                      onChange={setScaleMode}
                      items={[
                        {
                          key: "fold-upstream",
                          label: t("ops.traces.detail.scaleFoldUpstream"),
                        },
                        {
                          key: "linear",
                          label: t("ops.traces.detail.scaleLinear"),
                        },
                      ]}
                    />
                  )}
                </div>
              </div>

              {/* Axis header */}
              <div className="grid grid-cols-[clamp(260px,36%,420px)_minmax(280px,1fr)] items-center">
                <div />
                <div className="relative h-5 border-b border-border text-[11px] font-mono-tech tabular-nums text-muted-foreground">
                  {projector.ticks.map((tick, idx) => (
                    <span
                      key={`${tick.percent}-${idx}`}
                      style={
                        idx === projector.ticks.length - 1
                          ? { right: 0 }
                          : { left: `${tick.percent}%` }
                      }
                      className={cn(
                        "absolute whitespace-nowrap",
                        idx > 0 &&
                          idx < projector.ticks.length - 1 &&
                          "-translate-x-1/2",
                      )}
                    >
                      {tick.label}
                    </span>
                  ))}
                </div>
              </div>
              {projector.breakZone && foldableUpstream && (
                <div className="grid grid-cols-[clamp(260px,36%,420px)_minmax(280px,1fr)] items-center -mt-2">
                  <div />
                  <div className="relative h-4">
                    <span
                      style={{
                        left: `${projector.breakZone.left}%`,
                        width: `${projector.breakZone.width}%`,
                      }}
                      className="pointer-events-none absolute inset-y-0 flex items-center justify-center truncate bg-muted/80 px-1 text-[10px] font-mono-tech tabular-nums text-muted-foreground border-x border-b border-dashed border-border"
                    >
                      {t("ops.traces.detail.foldedUpstream", {
                        duration: formatTraceMs(
                          foldableUpstream.endNs - foldableUpstream.startNs,
                        ),
                      })}
                    </span>
                  </div>
                </div>
              )}

              {/* Span rows (viewport-virtualized when > 300 spans) */}
              {(() => {
                const win = computeWaterfallWindow(
                  visibleRows.length,
                  waterfallScrollTop,
                  WATERFALL_VIEWPORT_HEIGHT,
                );
                const renderedRows = win.virtualized
                  ? visibleRows.slice(win.startIndex, win.endIndex)
                  : visibleRows;
                const renderRow = (row: (typeof visibleRows)[number]) => {
                  const isSelected =
                    inspectorOpen && selectedId === row.span.span_id;
                  const dimmed =
                    activeBucket !== null && activeBucket !== row.bucket;
                  const barColor = row.span.error
                    ? "var(--danger-fg)"
                    : bucketColors[row.bucket];
                  return (
                    <div
                      key={row.span.span_id}
                      onClick={() => inspectSpan(row.span.span_id)}
                      style={
                        win.virtualized
                          ? { height: WATERFALL_ROW_HEIGHT }
                          : undefined
                      }
                      className={cn(
                        "grid grid-cols-[clamp(260px,36%,420px)_minmax(280px,1fr)] items-center min-h-[26px] text-xs cursor-pointer border-l-3 transition-colors",
                        row.span.critical
                          ? "border-l-warning-fg"
                          : "border-l-transparent",
                        isSelected
                          ? "bg-primary-soft/65"
                          : "hover:bg-hover-bg/65",
                        dimmed && "opacity-35",
                      )}
                    >
                      <div className="flex items-center gap-1 h-6 pl-1 pr-2 overflow-hidden whitespace-nowrap">
                        <span className="inline-flex items-stretch h-6 shrink-0">
                          {row.indent.guides.map((g, gi) => (
                            <span
                              key={gi}
                              className="relative inline-block w-3.5 h-6"
                            >
                              {g === "pipe" && (
                                <span className="absolute inset-y-0 left-1.5 border-l border-border" />
                              )}
                            </span>
                          ))}
                          {row.indent.connector !== "none" && (
                            <span className="relative inline-block w-3.5 h-6">
                              <span
                                className={cn(
                                  "absolute top-0 left-1.5 border-l border-border",
                                  row.indent.connector === "tee"
                                    ? "h-6"
                                    : "h-3",
                                )}
                              />
                              <span className="absolute top-3 left-1.5 w-2 border-t border-border" />
                            </span>
                          )}
                        </span>

                        {row.span.child_count > 0 ? (
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              setCollapsed((prev) => {
                                const next = new Set(prev);
                                if (next.has(row.span.span_id)) {
                                  next.delete(row.span.span_id);
                                } else {
                                  next.add(row.span.span_id);
                                }
                                return next;
                              });
                            }}
                            className="w-3.5 text-center text-muted-foreground hover:text-foreground cursor-pointer shrink-0"
                          >
                            {collapsed.has(row.span.span_id) ? "▸" : "▾"}
                          </button>
                        ) : (
                          <span className="w-3.5 text-center text-muted-foreground/45 shrink-0">
                            ·
                          </span>
                        )}

                        <span
                          className="h-2 w-2 rounded-full shrink-0"
                          style={{
                            backgroundColor: serviceColor(
                              row.span.service_name,
                            ),
                          }}
                        />
                        <span className="text-muted-foreground shrink-0">
                          {row.span.service_name}
                        </span>
                        <span
                          title={
                            row.inlineTag
                              ? `${row.span.span_name} · ${row.inlineTag}`
                              : row.span.span_name
                          }
                          className={cn(
                            "truncate font-mono-tech",
                            row.span.error
                              ? "text-danger-fg font-medium"
                              : "text-foreground",
                          )}
                        >
                          {row.span.span_name}
                        </span>
                        {row.inlineTag && (
                          <span className="hidden sm:inline-block truncate rounded-sm bg-muted/70 px-1 text-[10px] font-mono-tech text-muted-foreground max-w-[160px] shrink-0">
                            {row.inlineTag}
                          </span>
                        )}
                      </div>

                      <div className="relative h-[22px] overflow-hidden rounded-sm bg-muted/60">
                        {projector.breakZone && (
                          <span
                            style={{
                              left: `${projector.breakZone.left}%`,
                              width: `${projector.breakZone.width}%`,
                            }}
                            className="pointer-events-none absolute inset-y-0 border-x border-dashed border-border bg-muted/80"
                          />
                        )}

                        <span
                          style={{
                            left: `${row.left}%`,
                            width: `${row.width}%`,
                            backgroundColor: row.isContainer
                              ? "transparent"
                              : barColor,
                            borderColor: barColor,
                          }}
                          className={cn(
                            "absolute top-[5px] block h-3 rounded-sm",
                            row.isContainer ? "border" : "opacity-90",
                            row.span.critical && "ring-1 ring-warning-fg",
                          )}
                        />

                        {row.selfSegments.map((seg, si) => (
                          <span
                            key={si}
                            style={{
                              left: `${seg.left}%`,
                              width: `${seg.width}%`,
                              backgroundColor: barColor,
                            }}
                            className="pointer-events-none absolute top-[5px] block h-3 rounded-xs opacity-90"
                          />
                        ))}

                        <span
                          style={row.durPlacement.style}
                          className={cn(
                            "absolute top-[3px] z-10 rounded-xs px-1 text-[11px] leading-4 font-mono-tech tabular-nums whitespace-nowrap text-foreground bg-card/90",
                            row.durPlacement.mode === "inside-bar" &&
                              "border border-border-subtle",
                          )}
                        >
                          {row.durLabel}
                        </span>
                      </div>
                    </div>
                  );
                };

                if (!win.virtualized) {
                  return (
                    <div className="divide-y divide-border-subtle/50">
                      {renderedRows.map(renderRow)}
                    </div>
                  );
                }

                return (
                  <div
                    ref={waterfallScrollerRef}
                    data-testid="waterfall-virtual-scroller"
                    style={{ maxHeight: WATERFALL_VIEWPORT_HEIGHT }}
                    onScroll={(e) =>
                      setWaterfallScrollTop(e.currentTarget.scrollTop)
                    }
                    className="overflow-y-auto overscroll-contain"
                  >
                    <div
                      style={{
                        height: win.totalHeight,
                        position: "relative",
                      }}
                    >
                      <div
                        style={{
                          transform: `translateY(${win.offsetY}px)`,
                        }}
                        className="divide-y divide-border-subtle/50"
                      >
                        {renderedRows.map(renderRow)}
                      </div>
                    </div>
                  </div>
                );
              })()}
            </div>
          )}
        </Card>
      ) : null}

      {/* Related Logs & Billing */}
      <Card className="shrink-0 overflow-hidden">
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle px-4 pt-2">
          <h3 className="text-xs font-semibold text-foreground pb-1.5">
            {t("ops.traces.detail.relatedRecords")}
          </h3>
          <Tabs
            variant="inline"
            className="border-b-0"
            value={bottomTab}
            onChange={setBottomTab}
            items={[
              {
                key: "logs",
                label: t("ops.traces.detail.logs"),
                count: calls.length,
              },
              {
                key: "billing",
                label: t("ops.traces.detail.billing"),
                count: billing.length,
              },
            ]}
          />
        </div>

        {bottomTab === "logs" ? (
          <DataTablePage
            embedded
            columns={logColumns}
            data={calls}
            getRowId={(r, i) => `${r.request_id}-${i}`}
            loading={callsLoading}
            className="[&>div]:border-0 [&>div]:rounded-none"
          />
        ) : billingError ? (
          <div className="p-4 text-xs text-muted-foreground">
            {billingError}
          </div>
        ) : (
          <DataTablePage
            embedded
            columns={billingColumns}
            data={billing}
            getRowId={(r, i) => `${r.request_id}-${r.event_id}-${i}`}
            loading={billingLoading}
            className="[&>div]:border-0 [&>div]:rounded-none"
          />
        )}
      </Card>

      {/* On-demand Span Inspector Drawer */}
      <Drawer
        open={inspectorOpen && Boolean(selected)}
        onClose={closeInspector}
        size="md"
        title={
          selected ? (
            <span className="font-mono-tech break-all">
              {selected.span_name}
            </span>
          ) : (
            t("ops.traces.detail.inspect")
          )
        }
        subtitle={
          selected ? (
            <div className="flex flex-wrap items-center gap-1.5 pt-1">
              <span className="inline-flex items-center gap-1.5 rounded-md border border-border bg-muted/50 px-2 py-0.5 text-[11px] font-medium text-foreground">
                <span
                  className="h-2 w-2 rounded-full"
                  style={{
                    backgroundColor: serviceColor(selected.service_name),
                  }}
                />
                {selected.service_name}
              </span>
              {selected.error && (
                <Badge variant="danger">{selected.status_code}</Badge>
              )}
              {selected.critical && (
                <Badge variant="warning">
                  {t("ops.traces.detail.criticalPath")}
                </Badge>
              )}
            </div>
          ) : undefined
        }
      >
        {selected && detail && (
          <div className="space-y-4">
            <DetailKeyValueGrid
              variant="rows"
              items={[
                {
                  key: "duration",
                  label: t("ops.traces.columns.duration"),
                  mono: true,
                  valueClassName: "tabular-nums",
                  value: formatTraceMs(selected.duration_ns),
                },
                selected.child_count > 0
                  ? {
                      key: "selfDuration",
                      label: t("ops.traces.detail.selfDuration"),
                      mono: true,
                      valueClassName: "tabular-nums",
                      value: formatTraceMs(selected.self_duration_ns),
                    }
                  : null,
                selected.transit_req_ns !== null
                  ? {
                      key: "transitReq",
                      label: t("ops.traces.detail.transitReq"),
                      mono: true,
                      valueClassName: "tabular-nums",
                      value: formatTraceMs(selected.transit_req_ns),
                    }
                  : null,
                selected.transit_resp_ns !== null
                  ? {
                      key: "transitResp",
                      label: t("ops.traces.detail.transitResp"),
                      mono: true,
                      valueClassName: "tabular-nums",
                      value: formatTraceMs(selected.transit_resp_ns),
                    }
                  : null,
                {
                  key: "offset",
                  label: t("ops.traces.detail.offset"),
                  mono: true,
                  valueClassName: "tabular-nums",
                  value: formatTraceMs(selected.start_ns - detail.start_ns),
                },
                selected.status_message
                  ? {
                      key: "status",
                      label: t("ops.traces.detail.status"),
                      value: selected.status_message,
                    }
                  : null,
              ]}
            />

            <Tabs
              variant="inline"
              value={panelTab}
              onChange={setPanelTab}
              items={[
                {
                  key: "attributes",
                  label: t("ops.traces.detail.attributes"),
                },
                {
                  key: "events",
                  label: t("ops.traces.detail.events"),
                  count: spanEvents.length,
                },
                {
                  key: "links",
                  label: t("ops.traces.detail.links"),
                  count: spanLinks.length + spanLinkedFrom.length,
                },
              ]}
            />

            {panelTab === "attributes" && (
              <div className="space-y-3">
                <div className="space-y-1.5">
                  <h4 className="text-xs font-semibold text-foreground">
                    {t("ops.traces.detail.businessAttrs")}
                  </h4>
                  <KeyValueList value={splitAttrs.business} />
                </div>

                {hasTechSection && (
                  <div className="border-t border-border-subtle pt-2.5 space-y-2">
                    <button
                      type="button"
                      onClick={() => setShowTechAttrs((v) => !v)}
                      aria-expanded={showTechAttrs}
                      className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground hover:text-foreground cursor-pointer"
                    >
                      {showTechAttrs ? (
                        <ChevronDown className="h-3.5 w-3.5" />
                      ) : (
                        <ChevronRight className="h-3.5 w-3.5" />
                      )}
                      <span>{t("ops.traces.detail.technicalAttrs")}</span>
                    </button>

                    {showTechAttrs && (
                      <div className="space-y-3 pl-1">
                        <DetailKeyValueGrid
                          variant="rows"
                          items={[
                            {
                              key: "spanId",
                              label: t("ops.traces.detail.spanId"),
                              value: <CopyableText value={selected.span_id} mono />,
                            },
                            {
                              key: "parentSpan",
                              label: t("ops.traces.detail.parentSpan"),
                              value: selected.parent_span_id ? (
                                <CopyableText
                                  value={selected.parent_span_id}
                                  mono
                                />
                              ) : (
                                "—"
                              ),
                            },
                            {
                              key: "kind",
                              label: "Kind",
                              mono: true,
                              value: selected.span_kind,
                            },
                          ]}
                        />
                        {Object.keys(splitAttrs.technical).length > 0 && (
                          <KeyValueList value={splitAttrs.technical} />
                        )}
                        {Object.keys(selected.resource ?? {}).length > 0 && (
                          <div className="border-t border-border-subtle pt-2 space-y-1.5">
                            <h5 className="text-xs font-semibold text-foreground">
                              {t("ops.traces.detail.resource")}
                            </h5>
                            <KeyValueList value={selected.resource} />
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                )}
              </div>
            )}

            {panelTab === "events" && (
              <div className="space-y-2">
                {spanEvents.length === 0 ? (
                  <EmptyState title={t("ops.charts.empty")} />
                ) : (
                  spanEvents.map((ev, i) => (
                    <div
                      key={i}
                      className={cn(
                        "rounded-md border border-border p-2.5 space-y-1.5 text-xs",
                        isErrorEvent(ev) && "border-l-3 border-l-danger-fg",
                      )}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-semibold text-foreground">
                          {ev.name || t("ops.traces.detail.event")}
                        </span>
                        <span className="font-mono-tech text-[11px] text-muted-foreground">
                          {typeof ev.time === "number"
                            ? `+${formatTraceMs(ev.time - detail.start_ns)}`
                            : (ev.time ?? "")}
                        </span>
                      </div>
                      <KeyValueList value={ev.attributes ?? {}} />
                    </div>
                  ))
                )}
              </div>
            )}

            {panelTab === "links" && (
              <div className="space-y-2 text-xs">
                {spanLinks.length === 0 && spanLinkedFrom.length === 0 ? (
                  <EmptyState title={t("ops.charts.empty")} />
                ) : (
                  <>
                    {spanLinks.map((link) => (
                      <div
                        key={`${link.trace_id}-${link.span_id}`}
                        className="flex flex-wrap items-center gap-1.5"
                      >
                        <span className="text-muted-foreground">
                          {t("ops.traces.detail.linksTo")}
                        </span>
                        <Button
                          type="button"
                          variant="link"
                          size="xs"
                          className="px-1 font-mono-tech"
                          onClick={() =>
                            openLinked(link.trace_id, link.span_id)
                          }
                        >
                          {link.trace_id} / {link.span_id}
                        </Button>
                      </div>
                    ))}
                    {spanLinkedFrom.map((link) => (
                      <div
                        key={`${link.trace_id}-${link.span_id}`}
                        className="flex flex-wrap items-center gap-1.5"
                      >
                        <span className="text-muted-foreground">
                          {t("ops.traces.detail.linkedFrom")}
                        </span>
                        <Button
                          type="button"
                          variant="link"
                          size="xs"
                          className="px-1"
                          onClick={() =>
                            openLinked(link.trace_id, link.span_id)
                          }
                        >
                          {link.service_name} · {link.span_name}
                        </Button>
                      </div>
                    ))}
                  </>
                )}
              </div>
            )}
          </div>
        )}
      </Drawer>
      </div>
    </div>
  );
}
