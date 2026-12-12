import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useSearchParams } from "react-router";
import type { EChartsCoreOption } from "echarts/core";
import {
  ChevronDown,
  ChevronRight,
  Download,
  Loader2,
  RotateCcw,
} from "lucide-react";
import {
  ChartCard,
  EChartBox,
  OPS_CHART_GRID,
  formatChartAxisTime,
  type ChartThemeTokens,
} from "@/components/charts";
import {
  DEFAULT_PAGE_SIZE,
  ActionChip,
  Badge,
  Button,
  Card,
  CopyableText,
  TableCellAutoCopy,
  DetailKeyValueGrid,
  DetailSection,
  Drawer,
  EmptyState,
  Pagination,
  Popover,
  SortableHeaderLabel,
  Tooltip,
  cn,
  compareSortableValues,
  nextSortState,
  type TableSortState,
} from "@/components/ui";
import {
  fetchCallHistogram,
  fetchCustomerCallLogs,
  fetchUpstreamCallLogs,
} from "@/api/call-monitor";
import {
  CALL_MONITOR_UNIVERSE_SIZE,
  callMonitorCatalogFor,
} from "@/list-catalog";
import { $t, useT } from "@/locales";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import type {
  CallHistogramQuery,
  CallHistogramResponse,
  CallMonitorItem,
  CallMonitorMode,
  CallMonitorQuery,
  CallMonitorResponse,
} from "@/types/api/call-monitor";
import type { ListFilter, QuickFilterDef } from "@/types/list-query";
import { downloadBinary, packageTarArchive } from "@/utils/archive";
import {
  EMPTY_PLACEHOLDER,
  formatDateTime,
  formatIntervalHuman,
} from "@/utils/format";
import {
  parseRequestIdLookup,
  requestIdFromFilters,
} from "@/utils/list-query/request-id";
import { buildListQueryParams } from "@/utils/list-query/serialize";
import { resolveCallChannel } from "@/utils/ops/call-channel";
import { timestampFiltersToUnix } from "@/utils/ops/call-filters";
import { CALLS_FILTER_KEYS } from "@/utils/ops/calls-link";
import {
  resolveRange,
  sameRange,
  type TimeRangeValue,
} from "@/utils/ops/time-range";
import {
  buildTraceRoute,
  canDrillToTrace,
  isTraceExpired,
  unixSecondsOf,
} from "@/utils/ops/trace-link";
import { formatUrlDisplay, sanitizeSensitiveValue } from "@/utils/sensitive";
import {
  MAX_TABLE_BROWSE_TOTAL,
  clampPageToSafeRange,
  resolveSafePageCount,
} from "@/utils/table/paginationLimits";
import { showErrorToast, showWarningToast } from "@/utils/ui/message-guard";
import { StructuredFilterBar } from "../shared/StructuredFilterBar";
import { toLocationHref, useOpsRole } from "../shared/opsHelpers";
import { StageBreakdown } from "./StageBreakdown";
import { formatStageShare, formatUsAsMs } from "./stage-breakdown";

const NUMERIC_QUERY_KEYS = new Set(["status_code", "duration_us_gte"]);
const TIME_ZONE = "Asia/Shanghai";

const DETAIL_COPYABLE_KEYS = new Set([
  "request_id",
  "trace_id",
  "span_id",
  "parent_span_id",
  "tenant_id",
  "tenant_code",
  "product_id",
  "supplier_id",
  "supplier_code",
  "channel_id",
  "channel_code",
  "client_ip",
  "xff",
]);

const DETAIL_EXPORT_EXCLUDED_KEYS = new Set([
  "service",
  "host",
  "instance_id",
  "log_file",
  "upstream_host",
  "upstream_status_code",
  "level",
  "cache_hit",
]);

const TIMESTAMP_PARTS_FORMATTER = new Intl.DateTimeFormat("sv-SE", {
  year: "numeric",
  month: "2-digit",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
  timeZone: TIME_ZONE,
});

function formatTimestampWithMillis(value: string | number | null): string {
  if (!value) return EMPTY_PLACEHOLDER;
  const raw = String(value);
  const date =
    typeof value === "number"
      ? new Date(value > 1_000_000_000_000_000 ? value / 1_000_000 : value)
      : new Date(value);
  if (Number.isNaN(date.getTime())) return raw;
  const parts = TIMESTAMP_PARTS_FORMATTER.formatToParts(date);
  const lookup = Object.fromEntries(parts.map((p) => [p.type, p.value]));
  const milliDigits = String(date.getMilliseconds()).padStart(3, "0");
  return `${lookup.year}-${lookup.month}-${lookup.day} ${lookup.hour || "00"}:${lookup.minute || "00"}:${lookup.second || "00"}.${milliDigits}`;
}

function statusBadgeVariant(
  code: number,
): "success" | "danger" | "warning" | "neutral" {
  if (code >= 200 && code < 300) return "success";
  if (code >= 400) return "danger";
  if (code >= 300) return "warning";
  return "neutral";
}

function traceIdFromFilters(list: readonly ListFilter[]): string | null {
  const hit = list.find((f) => f.field === "trace_id" && f.op === "eq");
  if (!hit || typeof hit.value !== "string") return null;
  const v = hit.value.trim();
  return v || null;
}

function hasTimestampFilter(list: readonly ListFilter[]): boolean {
  return list.some((f) => f.field === "timestamp");
}

function buildDetailPayload(
  detail: Record<string, unknown> | null | undefined,
): Record<string, unknown> {
  if (!detail || typeof detail !== "object" || Array.isArray(detail)) {
    return {};
  }
  const filtered = Object.fromEntries(
    Object.entries(detail).filter(
      ([key, value]) =>
        !DETAIL_EXPORT_EXCLUDED_KEYS.has(key) &&
        value !== undefined &&
        value !== "",
    ),
  );
  return sanitizeSensitiveValue(filtered) as Record<string, unknown>;
}

function formatDetailValue(value: unknown): string {
  if (value === null || value === undefined) return EMPTY_PLACEHOLDER;
  if (typeof value === "string") return formatUrlDisplay(value);
  if (typeof value === "number" || typeof value === "boolean") {
    return String(value);
  }
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

function buildSafeFileName(value: string): string {
  return value.replace(/[^a-zA-Z0-9._-]+/g, "_");
}

function bucketLabel(
  ts: number,
  bucketSeconds: number,
  spanSecs: number,
): string {
  const ms = ts * 1000;
  if (bucketSeconds >= 86400) {
    return formatDateTime(ms).slice(5, 10);
  }
  if (bucketSeconds < 60) {
    return formatDateTime(ms).slice(11, 19);
  }
  return formatChartAxisTime(
    ms,
    Math.max(spanSecs, bucketSeconds >= 3600 ? 86401 : 0) * 1000,
  );
}

export interface CallMonitorPanelProps {
  mode: CallMonitorMode;
  timeRange: TimeRangeValue;
  onTimeRangeChange: (next: TimeRangeValue) => void;
  reloadTick: number;
  silentTick?: number;
}

export function CallMonitorPanel({
  mode,
  timeRange,
  onTimeRangeChange,
  reloadTick,
  silentTick = 0,
}: CallMonitorPanelProps) {
  const { t, locale } = useT();
  const navigate = useNavigate();
  const [searchParams] = useSearchParams();
  const { isAdmin } = useOpsRole();

  const listCatalog = useMemo(() => callMonitorCatalogFor(mode), [mode]);
  const quickFilters = useMemo<QuickFilterDef[]>(
    () => listCatalog.quick_filters ?? [],
    [listCatalog],
  );

  const initialSeedFilters = useMemo<ListFilter[]>(() => {
    const out: ListFilter[] = [];
    for (const key of CALLS_FILTER_KEYS) {
      const value = searchParams.get(key)?.trim() ?? "";
      if (!value) continue;
      if (NUMERIC_QUERY_KEYS.has(key)) {
        const n = Number(value);
        if (!Number.isFinite(n)) continue;
        if (key === "duration_us_gte") {
          out.push({ field: "duration_us", op: "gte", value: n });
        } else {
          out.push({ field: key, op: "eq", value: n });
        }
        continue;
      }
      out.push({ field: key, op: "eq", value });
    }
    return out;
  }, []);

  const [q, setQ] = useState("");
  const [filters, setFilters] = useState<ListFilter[]>(initialSeedFilters);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [total, setTotal] = useState(0);
  const [totalPages, setTotalPages] = useState(0);
  const [lastQueryMode, setLastQueryMode] = useState("latest");
  const [lastUniverseSize, setLastUniverseSize] = useState(
    CALL_MONITOR_UNIVERSE_SIZE,
  );

  const [loading, setLoading] = useState(false);
  const [tableData, setTableData] = useState<CallMonitorItem[]>([]);
  const [sortState, setSortState] = useState<TableSortState | null>(null);
  const [expandedKeys, setExpandedKeys] = useState<Set<string>>(
    () => new Set(),
  );
  const [currentDetail, setCurrentDetail] = useState<CallMonitorItem | null>(
    null,
  );
  const [exportOpen, setExportOpen] = useState(false);
  const [exporting, setExporting] = useState(false);

  const [histogram, setHistogram] = useState<CallHistogramResponse | null>(null);
  const [histogramLoading, setHistogramLoading] = useState(false);
  const [previousRange, setPreviousRange] = useState<TimeRangeValue | null>(
    null,
  );

  const lastBrushRef = useRef<TimeRangeValue | null>(null);
  const autoOpenedSeedRef = useRef(false);
  const filterDropdownOpenRef = useRef(false);
  const lastSilentTickRef = useRef(silentTick);
  const loadingRef = useRef(false);
  const histogramLoadingRef = useRef(false);
  loadingRef.current = loading;
  histogramLoadingRef.current = histogramLoading;
  const logReq = useAbortableRequest();
  const histReq = useAbortableRequest();
  const tableScrollRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (lastBrushRef.current && sameRange(timeRange, lastBrushRef.current)) {
      return;
    }
    lastBrushRef.current = null;
    setPreviousRange(null);
  }, [timeRange]);

  const fetchLogs = useCallback(
    (query: CallMonitorQuery, signal?: AbortSignal): Promise<CallMonitorResponse> =>
      mode === "upstream"
        ? fetchUpstreamCallLogs(query, signal)
        : fetchCustomerCallLogs(query, signal),
    [mode],
  );

  const buildQuery = useCallback(
    (
      reqPage: number,
      reqPageSize: number,
      reqQ: string,
      reqFilters: readonly ListFilter[],
      rangeOverride?: TimeRangeValue,
    ): CallMonitorQuery => {
      const effectiveRange = rangeOverride ?? timeRange;
      const mapped = timestampFiltersToUnix([...reqFilters]);
      const selectiveSerial =
        parseRequestIdLookup(reqQ) ?? requestIdFromFilters([...reqFilters]);
      if (selectiveSerial) {
        const params = buildListQueryParams({
          q: reqQ,
          filters: mapped,
          encodeMode: "json",
          extra: {
            page: reqPage,
            page_size: reqPageSize,
            serial_no: selectiveSerial,
          },
        }) as CallMonitorQuery;
        delete params.q;
        delete params.start_time;
        delete params.end_time;
        return params;
      }

      const selectiveTrace = traceIdFromFilters(reqFilters);
      if (selectiveTrace) {
        const params = buildListQueryParams({
          q: reqQ,
          filters: mapped,
          encodeMode: "json",
          extra: {
            page: reqPage,
            page_size: reqPageSize,
            trace_id: selectiveTrace,
          },
        }) as CallMonitorQuery;
        delete params.start_time;
        delete params.end_time;
        return params;
      }

      const timeWindowParams = !hasTimestampFilter(reqFilters)
        ? { start_time: effectiveRange.start, end_time: effectiveRange.end }
        : {};

      return buildListQueryParams({
        q: reqQ,
        filters: mapped,
        encodeMode: "json",
        extra: {
          page: reqPage,
          page_size: reqPageSize,
          ...timeWindowParams,
        },
      }) as CallMonitorQuery;
    },
    [timeRange],
  );

  const buildHistogramQuery = useCallback(
    (
      reqQ: string,
      reqFilters: readonly ListFilter[],
      rangeOverride?: TimeRangeValue,
    ): CallHistogramQuery => {
      const effectiveRange = rangeOverride ?? timeRange;
      const mapped = timestampFiltersToUnix([...reqFilters]);
      const params = buildListQueryParams({
        q: reqQ,
        filters: mapped,
        encodeMode: "json",
      }) as CallMonitorQuery;
      delete params.page;
      delete params.page_size;
      return {
        ...params,
        start_time: effectiveRange.start,
        end_time: effectiveRange.end,
      };
    },
    [timeRange],
  );

  const loadAll = useCallback(
    async (
      reqPage: number,
      reqPageSize: number,
      reqQ: string,
      reqFilters: readonly ListFilter[],
      opts?: { silent?: boolean; rangeOverride?: TimeRangeValue },
    ) => {
      const silent = Boolean(opts?.silent);
      const rangeOverride = opts?.rangeOverride;
      const logHandle = logReq.begin();
      const histHandle = histReq.begin();

      if (!silent) {
        setLoading(true);
        setHistogramLoading(true);
      }

      const histPromise = fetchCallHistogram(
        mode,
        buildHistogramQuery(reqQ, reqFilters, rangeOverride),
        histHandle.signal,
      )
        .then((res) => {
          if (!histHandle.isCurrent()) return;
          setHistogram(res);
        })
        .catch((error) => {
          if (silent || !histHandle.isCurrent() || isRequestCancelled(error)) return;
          showErrorToast($t("ops.calls.histogram.loadFailed"));
        })
        .finally(() => {
          if (histHandle.isCurrent()) setHistogramLoading(false);
        });

      const logsPromise = fetchLogs(
        buildQuery(reqPage, reqPageSize, reqQ, reqFilters, rangeOverride),
        logHandle.signal,
      )
        .then(async (response) => {
          if (!logHandle.isCurrent()) return;
          const rows = response.data || [];
          const respTotal = response.total || 0;
          const respTotalPages =
            response.total_pages || resolveSafePageCount(respTotal, reqPageSize);
          const safePage = clampPageToSafeRange(
            reqPage,
            respTotal,
            reqPageSize,
            respTotalPages,
          );

          if (rows.length === 0 && respTotal > 0 && safePage !== reqPage) {
            setPage(safePage);
            const retry = await fetchLogs(
              buildQuery(safePage, reqPageSize, reqQ, reqFilters, rangeOverride),
              logHandle.signal,
            );
            if (!logHandle.isCurrent()) return;
            setTableData(retry.data || []);
            setTotal(retry.total || 0);
            setTotalPages(
              retry.total_pages ||
                resolveSafePageCount(retry.total || 0, reqPageSize),
            );
            setLastQueryMode(retry.query_mode || "latest");
            setLastUniverseSize(
              retry.universe_size || CALL_MONITOR_UNIVERSE_SIZE,
            );
            return;
          }

          setTableData(rows);
          setTotal(respTotal);
          setTotalPages(respTotalPages);
          setLastQueryMode(response.query_mode || "latest");
          setLastUniverseSize(
            response.universe_size || CALL_MONITOR_UNIVERSE_SIZE,
          );
          if (safePage !== reqPage) setPage(safePage);

          if (
            !autoOpenedSeedRef.current &&
            rows.length === 1 &&
            Boolean(requestIdFromFilters(initialSeedFilters))
          ) {
            autoOpenedSeedRef.current = true;
            setCurrentDetail(rows[0]!);
          }
        })
        .catch((error) => {
          if (silent || !logHandle.isCurrent() || isRequestCancelled(error)) return;
          showErrorToast($t("common.table.fetchFailed"));
        })
        .finally(() => {
          if (logHandle.isCurrent()) setLoading(false);
        });

      await Promise.all([histPromise, logsPromise]);
    },
    [mode, buildHistogramQuery, buildQuery, fetchLogs, initialSeedFilters, logReq, histReq],
  );

  useEffect(() => {
    const allowedFields = new Set(listCatalog.fields.map((f) => f.field));
    const validFilters = filters.filter((f) => allowedFields.has(f.field));
    if (validFilters.length !== filters.length) {
      setFilters(validFilters);
    }
    setPage(1);
    setExpandedKeys(new Set());
    void loadAll(1, pageSize, q, validFilters);
  }, [mode, listCatalog, timeRange.start, timeRange.end, reloadTick]);

  useEffect(() => {
    if (silentTick === lastSilentTickRef.current) return;
    lastSilentTickRef.current = silentTick;
    if (
      loadingRef.current ||
      histogramLoadingRef.current ||
      page > 1 ||
      expandedKeys.size > 0 ||
      currentDetail !== null ||
      exportOpen ||
      filterDropdownOpenRef.current
    ) {
      return;
    }
    const freshRange = resolveRange(timeRange);
    void loadAll(1, pageSize, q, filters, {
      silent: true,
      rangeOverride: freshRange,
    });
  }, [
    silentTick,
    page,
    expandedKeys.size,
    currentDetail,
    exportOpen,
    timeRange,
    pageSize,
    q,
    filters,
    loadAll,
  ]);

  const triggerSearch = (nextQ = q, nextFilters = filters) => {
    setPage(1);
    setExpandedKeys(new Set());
    void loadAll(1, pageSize, nextQ, nextFilters);
  };

  const isQuickFilterActive = (qf: QuickFilterDef): boolean =>
    qf.filters.every((target) =>
      filters.some(
        (f) =>
          f.field === target.field &&
          f.op === target.op &&
          String(f.value) === String(target.value),
      ),
    );

  const toggleQuickFilter = (qf: QuickFilterDef) => {
    const next = isQuickFilterActive(qf)
      ? filters.filter(
          (f) =>
            !qf.filters.some(
              (target) =>
                f.field === target.field &&
                f.op === target.op &&
                String(f.value) === String(target.value),
            ),
        )
      : [
          ...filters.filter(
            (f) => !qf.filters.some((target) => f.field === target.field),
          ),
          ...qf.filters,
        ];
    setFilters(next);
    triggerSearch(q, next);
  };

  const handleReset = () => {
    setQ("");
    setFilters([]);
    setLastQueryMode("latest");
    triggerSearch("", []);
  };

  const openTrace = (traceId: string, start?: number, requestId?: string) => {
    void navigate(toLocationHref(buildTraceRoute(traceId, { start, requestId })));
  };

  const channelText = (row: CallMonitorItem): string => {
    const view = resolveCallChannel(row);
    if (view.kind === "channel") return view.text;
    return view.productId
      ? t("operations.monitoring.channel.unroutedProduct", {
          product: view.productId,
        })
      : t("operations.monitoring.channel.unrouted");
  };

  const isUnrouted = (row: CallMonitorItem): boolean =>
    resolveCallChannel(row).kind === "unrouted";

  const channelTooltip = (row: CallMonitorItem): string => {
    const view = resolveCallChannel(row);
    if (view.kind === "unrouted") {
      return view.errorCode
        ? t("operations.monitoring.channel.unroutedTip", {
            code: view.errorCode,
          })
        : "";
    }
    if (mode !== "upstream") return view.text;
    const line = `${t("operations.monitoring.columns.channelName")}: ${view.text}`;
    const sup = String(row.supplier || row.supplier_name || "").trim();
    return sup
      ? `${line}\n${t("operations.monitoring.columns.supplier")}: ${sup}`
      : line;
  };

  const exportLogsArchive = async (
    rows: CallMonitorItem[],
    scope: "page" | "filtered",
  ) => {
    if (rows.length === 0) {
      showWarningToast(t("operations.monitoring.messages.noExport"));
      return;
    }
    setExporting(true);
    try {
      const encoder = new TextEncoder();
      const files = rows.map((row, index) => ({
        name: `${mode}-call-monitor-${buildSafeFileName(row.serial_no || `row-${index + 1}`)}.json`,
        content: encoder.encode(
          `${JSON.stringify(buildDetailPayload(row.detail), null, 2)}\n`,
        ),
      }));
      const packaged = await packageTarArchive(
        files,
        `${mode}-call-monitor-${scope}-${Date.now().toString(36)}.tar.gz`,
      );
      downloadBinary(packaged.filename, packaged.data, packaged.mimeType);
    } catch {
      showErrorToast(t("operations.monitoring.messages.exportFailed"));
    } finally {
      setExporting(false);
    }
  };

  const handleExportCommand = async (scope: "page" | "filtered") => {
    setExportOpen(false);
    if (exporting) return;
    if (scope === "page") {
      await exportLogsArchive(tableData, "page");
      return;
    }
    setExporting(true);
    try {
      const res = await fetchLogs(
        buildQuery(1, Math.min(MAX_TABLE_BROWSE_TOTAL, 20_000), q, filters),
      );
      await exportLogsArchive(res.data || [], "filtered");
    } catch {
      showErrorToast(t("operations.monitoring.messages.exportFailed"));
      setExporting(false);
    }
  };

  const downloadDetailJson = () => {
    if (!currentDetail) return;
    const json = JSON.stringify(
      buildDetailPayload(currentDetail.detail),
      null,
      2,
    );
    downloadBinary(
      `${mode}-call-detail-${buildSafeFileName(currentDetail.serial_no || "record")}.json`,
      `\uFEFF${json}`,
      "application/json;charset=utf-8;",
    );
  };

  const handleBrushEnd = useCallback(
    (params: unknown) => {
      if (!histogram || histogram.buckets.length === 0) return;
      const areas = (params as { areas?: Array<{ coordRange?: [number, number] }> })
        .areas ?? [];
      const range = areas[0]?.coordRange;
      if (!range) return;
      const lo = Math.max(0, Math.min(range[0], range[1]));
      const hi = Math.min(
        histogram.buckets.length - 1,
        Math.max(range[0], range[1]),
      );
      const first = histogram.buckets[lo];
      const last = histogram.buckets[hi];
      if (!first || !last) return;
      const start = first.ts;
      const end = Math.min(last.ts + histogram.bucket_seconds, histogram.end);
      if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) {
        return;
      }
      setPreviousRange({ ...timeRange });
      const next: TimeRangeValue = { preset: "custom", start, end };
      lastBrushRef.current = { ...next };
      onTimeRangeChange(next);
    },
    [histogram, timeRange, onTimeRangeChange],
  );

  const restorePreviousRange = () => {
    if (!previousRange) return;
    const prev = previousRange;
    setPreviousRange(null);
    lastBrushRef.current = null;
    onTimeRangeChange(prev);
  };

  const buildHistogramOption = useCallback(
    (tokens: ChartThemeTokens): EChartsCoreOption => {
      if (!histogram) return {};
      const spanSecs = Math.max(0, histogram.end - histogram.start);
      const labels = histogram.buckets.map((b) =>
        bucketLabel(b.ts, histogram.bucket_seconds, spanSecs),
      );
      const avgLabel = t("ops.calls.histogram.avgLatency");
      const p95Label = t("ops.calls.histogram.p95Latency");
      return {
        tooltip: {
          trigger: "axis",
          axisPointer: { type: "cross" },
          formatter: (params: unknown) => {
            const list = Array.isArray(params) ? params : [params];
            const first = list[0] as { axisValueLabel?: string } | undefined;
            const title = first?.axisValueLabel ?? "";
            const rows = list
              .map((entry) => {
                const item = entry as {
                  marker?: string;
                  seriesName?: string;
                  value?: number | null;
                };
                const isLatency =
                  item.seriesName === avgLabel || item.seriesName === p95Label;
                const valText =
                  item.value == null || !Number.isFinite(item.value)
                    ? "—"
                    : isLatency
                      ? `${Number(item.value).toFixed(2)} ms`
                      : Math.round(Number(item.value)).toLocaleString();
                return `<div style="display:flex;justify-content:space-between;gap:16px;"><span>${item.marker ?? ""}${item.seriesName ?? ""}</span><b style="font-variant-numeric:tabular-nums;">${valText}</b></div>`;
              })
              .join("");
            return `<div style="font-weight:600;margin-bottom:4px;">${title}</div>${rows}`;
          },
        },
        legend: {
          data: [
            t("ops.calls.histogram.calls"),
            t("ops.calls.histogram.errors"),
            avgLabel,
            p95Label,
          ],
          top: 0,
          right: 0,
          left: 84,
          icon: "roundRect",
          itemWidth: 10,
          itemHeight: 8,
          padding: [2, 0, 2, 0],
          textStyle: { color: tokens.textColor, fontSize: 12 },
        },
        grid: { ...OPS_CHART_GRID, right: 20 },
        toolbox: { show: false },
        brush: {
          toolbox: ["lineX"],
          xAxisIndex: 0,
          brushMode: "single",
          throttleType: "debounce",
        },
        xAxis: {
          type: "category",
          data: labels,
          axisLine: { lineStyle: { color: tokens.axisLineColor } },
          axisTick: { lineStyle: { color: tokens.axisLineColor } },
          axisLabel: { color: tokens.textColor, hideOverlap: true },
        },
        yAxis: [
          {
            type: "value",
            minInterval: 1,
            axisLine: { show: false },
            axisTick: { show: false },
            splitLine: { lineStyle: { color: tokens.splitLineColor } },
            axisLabel: {
              color: tokens.textColor,
              hideOverlap: true,
              formatter: (v: number) => Math.round(v).toLocaleString(),
            },
          },
          {
            type: "value",
            name: "ms",
            nameTextStyle: { color: tokens.textColor, fontSize: 11 },
            min: 0,
            axisLine: { show: false },
            axisTick: { show: false },
            splitLine: { show: false },
            axisLabel: {
              color: tokens.textColor,
              hideOverlap: true,
              formatter: (v: number) => `${Math.round(v)} ms`,
            },
          },
        ],
        series: [
          {
            name: t("ops.calls.histogram.calls"),
            type: "bar",
            yAxisIndex: 0,
            stack: "calls",
            barMaxWidth: 28,
            data: histogram.buckets.map((b) => Math.max(0, b.calls - b.errors)),
            itemStyle: { color: tokens.primaryColor },
          },
          {
            name: t("ops.calls.histogram.errors"),
            type: "bar",
            yAxisIndex: 0,
            stack: "calls",
            barMaxWidth: 28,
            data: histogram.buckets.map((b) => b.errors),
            itemStyle: { color: tokens.dangerColor },
          },
          {
            name: avgLabel,
            type: "line",
            yAxisIndex: 1,
            smooth: 0.25,
            showSymbol: histogram.buckets.length <= 24,
            symbolSize: 5,
            lineStyle: { width: 2, color: tokens.warningColor },
            itemStyle: { color: tokens.warningColor },
            data: histogram.buckets.map((b) =>
              b.calls > 0 && typeof b.avg_duration_ms === "number"
                ? b.avg_duration_ms
                : null,
            ),
          },
          {
            name: p95Label,
            type: "line",
            yAxisIndex: 1,
            smooth: 0.25,
            showSymbol: histogram.buckets.length <= 24,
            symbolSize: 4,
            lineStyle: {
              width: 1.75,
              type: "dashed",
              color: tokens.successColor,
            },
            itemStyle: { color: tokens.successColor },
            data: histogram.buckets.map((b) =>
              b.calls > 0 && typeof b.p95_duration_ms === "number"
                ? b.p95_duration_ms
                : null,
            ),
          },
        ],
      };
    },
    [histogram, t],
  );

  const hasActiveFilter = Boolean(q.trim()) || filters.length > 0;
  const emptyDescription = useMemo(() => {
    if (!hasActiveFilter) return t("operations.monitoring.empty.noData");
    if (
      (lastQueryMode === "latest" || !lastQueryMode) &&
      !hasTimestampFilter(filters)
    ) {
      return t("operations.monitoring.empty.noMatchLatest", {
        size: lastUniverseSize || CALL_MONITOR_UNIVERSE_SIZE,
      });
    }
    return t("operations.monitoring.empty.noMatch");
  }, [hasActiveFilter, lastQueryMode, filters, lastUniverseSize, t]);

  const detailEntries = useMemo(() => {
    const payload = buildDetailPayload(currentDetail?.detail);
    return Object.entries(payload).map(([key, value]) => {
      const full = formatDetailValue(value);
      return {
        key,
        copyable:
          DETAIL_COPYABLE_KEYS.has(key) &&
          typeof value === "string" &&
          value !== "",
        full,
        display: full.length > 120 ? `${full.slice(0, 120)}...` : full,
        truncated: full.length > 120,
      };
    });
  }, [currentDetail]);

  const toggleExpand = (rowKey: string) => {
    setExpandedKeys((prev) => {
      const next = new Set(prev);
      if (next.has(rowKey)) next.delete(rowKey);
      else next.add(rowKey);
      return next;
    });
  };

  const queryPlaceholder =
    mode === "upstream"
      ? t("operations.monitoring.placeholders.upstream")
      : t("operations.monitoring.placeholders.customer");

  const toggleColumnSort = useCallback((colId: string) => {
    setSortState((prev) => nextSortState(prev, colId));
  }, []);

  const sortedRows = useMemo(() => {
    const indexed = tableData.map((row, originalIndex) => ({
      row,
      originalIndex,
      rowKey: row.serial_no
        ? `${row.serial_no}-${row.response_time ?? originalIndex}`
        : `idx-${originalIndex}`,
    }));
    if (!sortState) return indexed;

    const getSortVal = (row: CallMonitorItem): unknown => {
      switch (sortState.id) {
        case "response_time":
          return row.timestamp ?? row.response_time;
        case "status_code":
          return row.status_code;
        case "latency":
          return mode === "customer"
            ? row.duration_us
            : row.upstream_service_time_us;
        case "upstream_latency":
          return row.upstream_service_time_us;
        case "internal_latency":
          return row.internal_us;
        case "party":
          return mode === "customer"
            ? row.tenant_name || row.tenant_id
            : row.supplier || row.supplier_name;
        case "channel":
          return channelText(row);
        case "serial_no":
          return row.serial_no;
        case "request_ip":
          return row.request_ip || row.client_ip;
        default:
          return null;
      }
    };

    return [...indexed].sort((a, b) => {
      const cmp = compareSortableValues(
        getSortVal(a.row),
        getSortVal(b.row),
        sortState.order,
      );
      return cmp !== 0 ? cmp : a.originalIndex - b.originalIndex;
    });
  }, [tableData, sortState, mode, t]);

  const renderSortTh = (
    colId: string,
    label: React.ReactNode,
    align: "left" | "right" = "left",
  ) => {
    const order = sortState?.id === colId ? sortState.order : null;
    return (
      <th
        aria-sort={
          order === "asc"
            ? "ascending"
            : order === "desc"
              ? "descending"
              : "none"
        }
        onClick={() => toggleColumnSort(colId)}
        className={cn(
          "group/th h-9 px-2 font-medium whitespace-nowrap select-none border-b border-border bg-[var(--table-thead-card-bg)] cursor-pointer transition-colors hover:text-foreground",
          align === "right" ? "text-right" : "text-left",
          order && "text-foreground",
        )}
      >
        <SortableHeaderLabel sortOrder={order} align={align}>
          {label}
        </SortableHeaderLabel>
      </th>
    );
  };

  const histogramEmpty =
    histogram !== null && !histogramLoading && histogram.total === 0;

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-4 min-w-0">
      <ChartCard
        className="shrink-0"
        title={t("ops.calls.histogram.title")}
        loading={histogramLoading}
        empty={histogramEmpty}
        emptyText={t("operations.monitoring.empty.noData")}
        height={190}
        extra={
          <div className="flex items-center gap-3">
            {previousRange && (
              <Button
                type="button"
                variant="link"
                size="xs"
                onClick={restorePreviousRange}
              >
                {t("ops.calls.histogram.resetZoom")}
              </Button>
            )}
            <span className="font-mono-tech tabular-nums">
              {t("ops.calls.histogram.summary", {
                total: histogram?.total ?? 0,
                errors: histogram?.errors ?? 0,
                bucket: formatIntervalHuman(
                  histogram?.bucket_seconds ?? 0,
                  locale,
                ),
              })}
            </span>
          </div>
        }
      >
        <EChartBox
          option={buildHistogramOption}
          height={190}
          autoBrushLineX
          onBrushEnd={handleBrushEnd}
        />
      </ChartCard>

      {/* Unified Single-Row Data Table Card Header */}
      <Card className="flex flex-col flex-initial min-h-0 overflow-hidden">
        <div className="flex flex-wrap items-center justify-between gap-2.5 border-b border-border-subtle px-4 py-3 shrink-0">
          <div className="flex flex-wrap items-center gap-2 min-w-0 flex-1">
            <StructuredFilterBar
              q={q}
              onQChange={setQ}
              filters={filters}
              onFiltersChange={setFilters}
              catalog={listCatalog}
              data={tableData as unknown as readonly Record<string, unknown>[]}
              placeholder={queryPlaceholder}
              onSearch={() => triggerSearch()}
              onDropdownOpenChange={(open) => {
                filterDropdownOpenRef.current = open;
              }}
            />
            {quickFilters.map((qf) => (
              <ActionChip
                key={qf.id}
                size="sm"
                active={isQuickFilterActive(qf)}
                onClick={() => toggleQuickFilter(qf)}
              >
                {t(qf.label_key)}
              </ActionChip>
            ))}
          </div>

          <div className="flex flex-wrap items-center gap-2 shrink-0">
            <Popover
              open={exportOpen}
              onOpenChange={setExportOpen}
              align="right"
              matchTriggerWidth
              contentClassName="p-1 space-y-0.5"
              trigger={
                <Button
                  type="button"
                  variant="outline"
                  size="md"
                  loading={exporting}
                  disabled={exporting || tableData.length === 0}
                  onClick={() => setExportOpen((v) => !v)}
                >
                  <Download className="h-3.5 w-3.5" />
                  <span>{t("operations.monitoring.actions.export")}</span>
                </Button>
              }
            >
              <button
                type="button"
                disabled={tableData.length === 0}
                onClick={() => void handleExportCommand("page")}
                className="w-full rounded-md px-2.5 py-1.5 text-left text-xs text-foreground whitespace-nowrap hover:bg-hover-bg disabled:opacity-40 cursor-pointer"
              >
                {t("operations.monitoring.actions.exportPage")}
              </button>
              <button
                type="button"
                disabled={total === 0 && tableData.length === 0}
                onClick={() => void handleExportCommand("filtered")}
                className="w-full rounded-md px-2.5 py-1.5 text-left text-xs text-foreground whitespace-nowrap hover:bg-hover-bg disabled:opacity-40 cursor-pointer"
              >
                {t("operations.monitoring.actions.exportFiltered")}
              </button>
            </Popover>

            <Button
              type="button"
              variant="outline"
              size="md"
              onClick={handleReset}
            >
              <RotateCcw className="h-3.5 w-3.5" />
              <span>{t("common.reset")}</span>
            </Button>
          </div>
        </div>

        <div className="relative flex flex-col min-h-0">
          {loading && tableData.length > 0 && (
            <div className="absolute inset-0 z-20 flex items-center justify-center bg-card/65 backdrop-blur-[1px]">
              <Loader2 className="h-5 w-5 animate-spin text-primary" />
            </div>
          )}

          <div
            ref={tableScrollRef}
            data-table-scroll-container="true"
            className="min-h-0 overflow-auto"
          >
            {loading && tableData.length === 0 ? (
              <div className="flex items-center justify-center gap-2 py-14 text-xs text-muted-foreground">
                <Loader2 className="h-4 w-4 animate-spin text-primary" />
                <span>{t("layout.loading")}</span>
              </div>
            ) : tableData.length === 0 ? (
              <div className="p-4">
                <EmptyState title={emptyDescription} />
              </div>
            ) : (
              <table className="w-full border-separate border-spacing-0 text-xs text-foreground">
                <thead className="sticky top-0 z-10">
                  <tr className="text-muted-foreground">
                    <th className="h-9 w-9 px-2 text-center border-b border-border bg-[var(--table-thead-card-bg)]" />
                    {renderSortTh(
                      "response_time",
                      t("operations.monitoring.columns.responseTime"),
                    )}
                    {renderSortTh(
                      "status_code",
                      t("operations.monitoring.columns.statusCode"),
                    )}
                    {renderSortTh(
                      "latency",
                      mode === "customer"
                        ? t("operations.monitoring.columns.customerLatency")
                        : t("operations.monitoring.columns.upstreamLatency"),
                      "right",
                    )}
                    {mode === "customer" && (
                      <>
                        {renderSortTh(
                          "upstream_latency",
                          t("operations.monitoring.columns.upstreamLatency"),
                          "right",
                        )}
                        {renderSortTh(
                          "internal_latency",
                          t("operations.monitoring.columns.internalLatency"),
                          "right",
                        )}
                      </>
                    )}
                    {renderSortTh(
                      "party",
                      mode === "customer"
                        ? t("operations.monitoring.columns.tenantName")
                        : t("operations.monitoring.columns.supplier"),
                    )}
                    {renderSortTh(
                      "channel",
                      mode === "upstream"
                        ? t("operations.monitoring.columns.channelNameUpstream")
                        : t("operations.monitoring.columns.channelName"),
                    )}
                    {renderSortTh(
                      "serial_no",
                      t("operations.monitoring.columns.serialNo"),
                    )}
                    {mode === "customer" &&
                      renderSortTh(
                        "request_ip",
                        t("operations.monitoring.columns.requestIp"),
                      )}
                    <th className="h-9 w-14 px-2 text-right font-medium whitespace-nowrap border-b border-border bg-[var(--table-thead-card-bg)]">
                      {t("common.fields.operations")}
                    </th>
                  </tr>
                </thead>
                <tbody className="[&>tr:not(:last-child)>td]:border-b [&>tr:not(:last-child)>td]:border-border-subtle">
                  {sortedRows.map(({ row, rowKey }) => {
                    const expanded = expandedKeys.has(rowKey);
                    const rowTs = row.timestamp ?? row.response_time;
                    const tip = channelTooltip(row);
                    const colCount = mode === "customer" ? 11 : 8;
                    return (
                      <React.Fragment key={rowKey}>
                        <tr className="transition-colors hover:bg-hover-bg/75">
                          <td className="px-2 py-2.5 text-center align-middle">
                            <button
                              type="button"
                              onClick={() => toggleExpand(rowKey)}
                              aria-label={t("ops.calls.stages.breakdown")}
                              className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer"
                            >
                              {expanded ? (
                                <ChevronDown className="h-3.5 w-3.5" />
                              ) : (
                                <ChevronRight className="h-3.5 w-3.5" />
                              )}
                            </button>
                          </td>
                          <td className="px-2 py-2.5 align-middle font-mono-tech tabular-nums whitespace-nowrap">
                            {formatTimestampWithMillis(row.response_time)}
                          </td>
                          <td className="px-2 py-2.5 align-middle whitespace-nowrap">
                            <Badge variant={statusBadgeVariant(row.status_code)}>
                              {row.status_code || "—"}
                            </Badge>
                          </td>
                          <td className="px-2 py-2.5 text-right align-middle font-mono-tech tabular-nums whitespace-nowrap">
                            {mode === "customer"
                              ? formatUsAsMs(row.duration_us)
                              : formatUsAsMs(row.upstream_service_time_us)}
                          </td>
                          {mode === "customer" && (
                            <>
                              <td className="px-2 py-2.5 text-right align-middle font-mono-tech tabular-nums whitespace-nowrap text-muted-foreground">
                                {formatUsAsMs(row.upstream_service_time_us)}
                              </td>
                              <td className="px-2 py-2.5 text-right align-middle font-mono-tech tabular-nums whitespace-nowrap text-muted-foreground">
                                {formatUsAsMs(row.internal_us)}
                              </td>
                            </>
                          )}
                          <td className="max-w-[140px] px-2 py-2.5 align-middle">
                            <TableCellAutoCopy
                              fullText={
                                mode === "customer"
                                  ? row.tenant_name || row.tenant_id || ""
                                  : row.supplier || row.supplier_name || ""
                              }
                            >
                              <span className="block truncate">
                                {mode === "customer"
                                  ? row.tenant_name || row.tenant_id || "—"
                                  : row.supplier || row.supplier_name || "—"}
                              </span>
                            </TableCellAutoCopy>
                          </td>
                          <td className="max-w-[170px] px-2 py-2.5 align-middle">
                            <TableCellAutoCopy fullText={channelText(row)}>
                              <Tooltip content={tip} disabled={!tip}>
                                <span
                                  className={cn(
                                    "block max-w-[150px] truncate",
                                    isUnrouted(row) && "text-muted-foreground",
                                  )}
                                >
                                  {channelText(row)}
                                </span>
                              </Tooltip>
                            </TableCellAutoCopy>
                          </td>
                          <td className="max-w-[148px] px-2 py-2.5 align-middle">
                            <CopyableText
                              value={row.serial_no}
                              mono
                              truncate
                              maxWidthClass="max-w-[132px]"
                            />
                          </td>
                          {mode === "customer" && (
                            <td className="px-2 py-2.5 align-middle whitespace-nowrap">
                              <CopyableText
                                value={row.request_ip || row.client_ip || ""}
                                displayText={
                                  row.request_ip || row.client_ip || "—"
                                }
                                mono
                              />
                            </td>
                          )}
                          <td className="px-2 py-2.5 text-right align-middle whitespace-nowrap">
                            <Button
                              type="button"
                              variant="link"
                              size="xs"
                              onClick={() => setCurrentDetail(row)}
                            >
                              {t("common.actions.details")}
                            </Button>
                          </td>
                        </tr>
                        {expanded && (
                          <tr>
                            <td colSpan={colCount} className="px-4 py-2">
                              <StageBreakdown
                                requestId={row.serial_no}
                                traceId={row.trace_id}
                                timestamp={rowTs}
                                totalDurationUs={
                                  mode === "customer"
                                    ? row.duration_us
                                    : undefined
                                }
                                onOpenTrace={(tid) => {
                                  if (!canDrillToTrace(rowTs, isAdmin)) return;
                                  openTrace(
                                    tid,
                                    unixSecondsOf(rowTs),
                                    row.serial_no || undefined,
                                  );
                                }}
                              />
                            </td>
                          </tr>
                        )}
                      </React.Fragment>
                    );
                  })}
                </tbody>
              </table>
            )}

            {tableData.length > 0 &&
              total >= 20 &&
              (page > 1 ||
                tableData.length >= Math.min(20, Math.max(1, pageSize))) && (
              <div className="sticky left-0 border-t border-border-subtle/55 px-4 py-2.5">
                <Pagination
                  page={page}
                  pageSize={pageSize}
                  total={total}
                  onPageChange={(nextPage) => {
                    const clamped = clampPageToSafeRange(
                      nextPage,
                      total,
                      pageSize,
                      totalPages || undefined,
                    );
                    setPage(clamped);
                    if (
                      tableScrollRef.current &&
                      tableScrollRef.current.scrollTop > 0
                    ) {
                      tableScrollRef.current.scrollTo({
                        top: 0,
                        behavior: "smooth",
                      });
                    }
                    void loadAll(clamped, pageSize, q, filters);
                  }}
                  onPageSizeChange={(nextSize) => {
                    setPageSize(nextSize);
                    setPage(1);
                    setTotalPages(0);
                    if (
                      tableScrollRef.current &&
                      tableScrollRef.current.scrollTop > 0
                    ) {
                      tableScrollRef.current.scrollTo({
                        top: 0,
                        behavior: "smooth",
                      });
                    }
                    void loadAll(1, nextSize, q, filters);
                  }}
                />
              </div>
            )}
          </div>
        </div>
      </Card>

      {/* Three-part Call Detail Drawer */}
      <Drawer
        open={Boolean(currentDetail)}
        onClose={() => setCurrentDetail(null)}
        title={t("operations.monitoring.detail.title")}
        subtitle={currentDetail?.serial_no || "—"}
        size="lg"
        footer={
          currentDetail ? (
            <>
              <Button
                type="button"
                variant="outline"
                size="md"
                onClick={downloadDetailJson}
              >
                <Download className="h-3.5 w-3.5" />
                <span>{t("operations.monitoring.actions.downloadJson")}</span>
              </Button>
              <Button
                type="button"
                variant="primary"
                size="md"
                onClick={() => setCurrentDetail(null)}
              >
                {t("common.actions.close")}
              </Button>
            </>
          ) : undefined
        }
      >
        {currentDetail && (
          <div className="space-y-5">
            <DetailSection
              title={t("operations.monitoring.detail.summaryTitle")}
            >
              <DetailKeyValueGrid
                variant="rows"
                items={[
                  {
                    key: "serialNo",
                    label: t("operations.monitoring.detail.labels.serialNo"),
                    value: <CopyableText value={currentDetail.serial_no} mono />,
                  },
                  {
                    key: "traceId",
                    label: t("ops.traces.columns.traceId"),
                    value: currentDetail.trace_id ? (
                      isAdmin &&
                      isTraceExpired(
                        currentDetail.timestamp ?? currentDetail.response_time,
                      ) ? (
                        <Tooltip content={t("ops.traces.expiredTooltip")}>
                          <span className="text-muted-foreground opacity-70">
                            <CopyableText value={currentDetail.trace_id} mono />
                          </span>
                        </Tooltip>
                      ) : canDrillToTrace(
                          currentDetail.timestamp ??
                            currentDetail.response_time,
                          isAdmin,
                        ) ? (
                        <div className="flex flex-wrap items-center gap-2">
                          <Button
                            type="button"
                            variant="link"
                            size="xs"
                            onClick={() => {
                              const ts =
                                currentDetail.timestamp ??
                                currentDetail.response_time;
                              openTrace(
                                currentDetail.trace_id,
                                unixSecondsOf(ts),
                                currentDetail.serial_no || undefined,
                              );
                            }}
                          >
                            {currentDetail.trace_id}
                          </Button>
                          <CopyableText
                            value={currentDetail.trace_id}
                            displayText=""
                          />
                        </div>
                      ) : (
                        <CopyableText value={currentDetail.trace_id} mono />
                      )
                    ) : (
                      EMPTY_PLACEHOLDER
                    ),
                  },
                  {
                    key: "party",
                    label: t("operations.monitoring.detail.labels.party"),
                    value:
                      mode === "upstream"
                        ? currentDetail.supplier ||
                          currentDetail.supplier_name ||
                          EMPTY_PLACEHOLDER
                        : currentDetail.tenant_name ||
                          currentDetail.tenant_id ||
                          EMPTY_PLACEHOLDER,
                  },
                  {
                    key: "channelName",
                    label: t("operations.monitoring.detail.labels.channelName"),
                    valueClassName: isUnrouted(currentDetail)
                      ? "text-muted-foreground"
                      : undefined,
                    value: channelText(currentDetail),
                  },
                  {
                    key: "responseTime",
                    label: t("operations.monitoring.detail.labels.responseTime"),
                    mono: true,
                    valueClassName: "tabular-nums",
                    value: formatTimestampWithMillis(
                      currentDetail.response_time,
                    ),
                  },
                  {
                    key: "totalLatency",
                    label: t("operations.monitoring.detail.labels.totalLatency"),
                    value: (
                      <LatencyComposition
                        durationUs={currentDetail.duration_us}
                        upstreamUs={currentDetail.upstream_service_time_us}
                        internalUs={currentDetail.internal_us}
                        upstreamLabel={t(
                          "operations.monitoring.detail.labels.upstreamLatency",
                        )}
                        internalLabel={t(
                          "operations.monitoring.detail.labels.internalLatency",
                        )}
                      />
                    ),
                  },
                  {
                    key: "postResponseLatency",
                    label: t(
                      "operations.monitoring.detail.labels.postResponseLatency",
                    ),
                    mono: true,
                    valueClassName: "tabular-nums",
                    value: formatUsAsMs(currentDetail.post_response_us),
                  },
                  {
                    key: "statusCode",
                    label: t("operations.monitoring.detail.labels.statusCode"),
                    value: (
                      <Badge
                        variant={statusBadgeVariant(currentDetail.status_code)}
                      >
                        {currentDetail.status_code}
                      </Badge>
                    ),
                  },
                  mode === "customer"
                    ? {
                        key: "requestIp",
                        label: t(
                          "operations.monitoring.detail.labels.requestIp",
                        ),
                        value: (
                          <CopyableText
                            value={
                              currentDetail.request_ip ||
                              currentDetail.client_ip ||
                              ""
                            }
                            displayText={
                              currentDetail.request_ip ||
                              currentDetail.client_ip ||
                              EMPTY_PLACEHOLDER
                            }
                            mono
                          />
                        ),
                      }
                    : null,
                  {
                    key: "errorSource",
                    label: t("operations.monitoring.detail.labels.errorSource"),
                    value: currentDetail.error_source || EMPTY_PLACEHOLDER,
                  },
                  {
                    key: "retryCount",
                    label: t("operations.monitoring.detail.labels.retryCount"),
                    mono: true,
                    valueClassName: "tabular-nums",
                    value: currentDetail.retry_count ?? 0,
                  },
                  mode === "customer"
                    ? {
                        key: "apiKeyId",
                        label: t(
                          "operations.monitoring.detail.labels.apiKeyId",
                        ),
                        value: currentDetail.api_key_id ? (
                          <CopyableText value={currentDetail.api_key_id} mono />
                        ) : (
                          EMPTY_PLACEHOLDER
                        ),
                      }
                    : {
                        key: "upstreamRequestId",
                        label: t(
                          "operations.monitoring.detail.labels.upstreamRequestId",
                        ),
                        value: currentDetail.upstream_request_id ? (
                          <CopyableText
                            value={currentDetail.upstream_request_id}
                            mono
                          />
                        ) : (
                          EMPTY_PLACEHOLDER
                        ),
                      },
                ]}
              />
            </DetailSection>

            <DetailSection title={t("ops.calls.stages.breakdown")} divider>
              <div className="rounded-lg bg-muted/25 overflow-hidden">
                <StageBreakdown
                  requestId={currentDetail.serial_no}
                  traceId={currentDetail.trace_id}
                  timestamp={
                    currentDetail.timestamp ?? currentDetail.response_time
                  }
                  totalDurationUs={
                    mode === "customer" ? currentDetail.duration_us : undefined
                  }
                  onOpenTrace={(tid) => {
                    const ts =
                      currentDetail.timestamp ?? currentDetail.response_time;
                    if (!canDrillToTrace(ts, isAdmin)) return;
                    openTrace(
                      tid,
                      unixSecondsOf(ts),
                      currentDetail.serial_no || undefined,
                    );
                  }}
                />
              </div>
            </DetailSection>

            <DetailSection
              title={t("operations.monitoring.detail.rawTitle")}
              divider
            >
              {detailEntries.length === 0 ? (
                <div className="py-2 text-xs text-muted-foreground">
                  {t("operations.monitoring.detail.empty")}
                </div>
              ) : (
                <DetailKeyValueGrid
                  variant="rows"
                  items={detailEntries.map((item) => ({
                    key: item.key,
                    label: item.key,
                    value: item.copyable ? (
                      <CopyableText value={item.full} mono />
                    ) : (
                      <Tooltip content={item.full} disabled={!item.truncated}>
                        <span className="break-words whitespace-pre-wrap font-mono-tech">
                          {item.display}
                        </span>
                      </Tooltip>
                    ),
                  }))}
                />
              )}
            </DetailSection>
          </div>
        )}
      </Drawer>
    </div>
  );
}

function LatencyComposition({
  durationUs,
  upstreamUs,
  internalUs,
  upstreamLabel,
  internalLabel,
}: {
  durationUs: number;
  upstreamUs: number;
  internalUs: number;
  upstreamLabel: string;
  internalLabel: string;
}) {
  const total = Math.max(0, durationUs);
  const up = Math.max(0, upstreamUs);
  const internal = Math.max(0, internalUs);
  const upPct = total > 0 ? Number(((up / total) * 100).toFixed(1)) : 0;
  const internalPct =
    total > 0 ? Number(Math.max(0, 100 - upPct).toFixed(1)) : 0;

  return (
    <div className="space-y-1.5">
      <div className="font-mono-tech font-semibold tabular-nums text-foreground">
        {formatUsAsMs(total)}
      </div>
      {total > 0 && (
        <div className="flex h-2 w-full overflow-hidden rounded-full bg-muted">
          {up > 0 && (
            <div
              className="h-full bg-primary"
              style={{ width: `${Math.min(100, upPct)}%` }}
            />
          )}
          {internal > 0 && (
            <div
              className="h-full bg-amber-500/80"
              style={{ width: `${Math.min(100, internalPct)}%` }}
            />
          )}
        </div>
      )}
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-[11px] text-muted-foreground font-mono-tech tabular-nums">
        <span className="inline-flex items-center gap-1.5">
          <span className="h-2 w-2 rounded-full bg-primary" />
          <span>{upstreamLabel}</span>
          <span className="text-foreground">{formatUsAsMs(up)}</span>
          {total > 0 && <span>({formatStageShare(upPct)})</span>}
        </span>
        <span className="inline-flex items-center gap-1.5">
          <span className="h-2 w-2 rounded-full bg-amber-500/80" />
          <span>{internalLabel}</span>
          <span className="text-foreground">{formatUsAsMs(internal)}</span>
          {total > 0 && <span>({formatStageShare(internalPct)})</span>}
        </span>
      </div>
    </div>
  );
}
