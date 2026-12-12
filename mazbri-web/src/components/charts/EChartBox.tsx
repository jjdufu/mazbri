import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import DOMPurify from "dompurify";
import * as echarts from "echarts/core";
import { BarChart, LineChart, ScatterChart } from "echarts/charts";
import {
  BrushComponent,
  GridComponent,
  LegendComponent,
  LegendScrollComponent,
  MarkLineComponent,
  ToolboxComponent,
  TooltipComponent,
} from "echarts/components";
import { CanvasRenderer } from "echarts/renderers";
import type { EChartsCoreOption } from "echarts/core";

echarts.use([
  LineChart,
  BarChart,
  ScatterChart,
  GridComponent,
  TooltipComponent,
  LegendComponent,
  LegendScrollComponent,
  MarkLineComponent,
  BrushComponent,
  ToolboxComponent,
  CanvasRenderer,
]);

export type EChartsInstance = ReturnType<typeof echarts.init>;
import { useThemeStore } from "@/stores/theme";
import {
  getChartThemeTokens,
  type ChartThemeTokens,
} from "./chartTokens";
export { getChartThemeTokens, type ChartThemeTokens } from "./chartTokens";
import {
  formatBytes,
  formatDateTime,
  formatIntervalHuman,
  formatMoney,
  formatWallClockHm,
  formatWallClockMdHm,
} from "@/utils/format";

export type OpsChartUnitType =
  | "count"
  | "percent"
  | "cores"
  | "bytes"
  | "bytesPerSec"
  | "durationMs"
  | "durationSec"
  | "amount"
  | "raw";

export const OPS_CHART_GRID = {
  left: 12,
  right: 16,
  top: 44,
  bottom: 24,
  containLabel: true,
} as const;

const DISCRETE_COUNT_UNITS = new Set([
  "count",
  "conn",
  "fds",
  "tasks",
  "msgs",
  "parts",
  "merges",
  "keys",
  "partitions",
  "restarts",
  "events",
  "bool",
  "rows",
]);

/**
 * Forces Asia/Shanghai (UTC+8) wall-clock formatting for chart X-axis labels.
 * Uses `HH:mm` when span <= 24h and `MM-DD HH:mm` when span > 24h.
 */
export function formatChartAxisTime(ms: number, spanMs: number): string {
  if (!Number.isFinite(ms)) return "";
  return spanMs > 86_400_000
    ? formatWallClockMdHm(ms)
    : formatWallClockHm(ms);
}

/**
 * Forces Asia/Shanghai (UTC+8) wall-clock formatting (`YYYY-MM-DD HH:mm:ss`) for chart tooltips.
 */
export function formatChartTooltipTime(ms: number): string {
  if (!Number.isFinite(ms)) return "—";
  return formatDateTime(ms);
}

export function inferChartUnitType(
  rawUnit?: string | null,
  metric?: string | null,
): OpsChartUnitType {
  const u = (rawUnit ?? "").trim();
  const m = (metric ?? "").trim();
  if (u === "cores" || m.endsWith("_cpu_cores")) return "cores";
  if (u === "B/s") return "bytesPerSec";
  if (u === "B" || (u === "" && m.endsWith("_bytes"))) return "bytes";
  if (u === "%") return "percent";
  if (u === "ms") return "durationMs";
  if (u === "s") return "durationSec";
  if (m === "pg_up" || m === "redis_up") return "count";
  if (u && DISCRETE_COUNT_UNITS.has(u)) return "count";
  return "raw";
}

function formatCompactDecimal(value: number, normalDecimals: number): number {
  if (value === 0) return 0;
  const abs = Math.abs(value);
  const threshold = Math.pow(10, -normalDecimals);
  if (abs < threshold) {
    return Number(value.toPrecision(2));
  }
  return parseFloat(value.toFixed(normalDecimals));
}

export function formatChartMetricValue(
  value: number,
  unitType: OpsChartUnitType,
  unitLabel: string,
  locale = "zh",
  forAxis = false,
): string {
  if (!Number.isFinite(value)) return "—";
  const isEn = locale.toLowerCase().startsWith("en");
  switch (unitType) {
    case "count": {
      const rounded = Math.round(value).toLocaleString();
      return forAxis || !unitLabel ? rounded : `${rounded} ${unitLabel}`;
    }
    case "cores": {
      const coreSuffix = unitLabel || "cores";
      if (value === 0) {
        return forAxis ? "0" : `0 ${coreSuffix}`;
      }
      if (Math.abs(value) < 0.1) {
        const mcpu = formatCompactDecimal(value * 1000, 2);
        return `${mcpu} mCPU`;
      }
      const cores = formatCompactDecimal(value, 2);
      return `${cores} ${coreSuffix}`;
    }
    case "bytesPerSec": {
      if (value === 0) return "0 B/s";
      return `${formatBytes(value)}/s`;
    }
    case "bytes":
      return formatBytes(value);
    case "durationSec": {
      if (Math.abs(value) >= 60) {
        return formatIntervalHuman(value, locale);
      }
      const sec = formatCompactDecimal(value, 2);
      return isEn ? `${sec}s` : formatIntervalHuman(sec, locale);
    }
    case "durationMs": {
      if (forAxis && unitLabel === "ms") {
        return new Intl.NumberFormat(locale, {
          maximumFractionDigits: 1,
        }).format(formatCompactDecimal(value, 1));
      }
      if (Math.abs(value) >= 1000) {
        return `${formatCompactDecimal(value / 1000, 2)} s`;
      }
      return `${formatCompactDecimal(value, 1)} ms`;
    }
    case "percent":
      return `${formatCompactDecimal(value, 1)}%`;
    case "amount":
      if (forAxis && Math.abs(value) >= 10000) {
        return `${parseFloat((value / 1000).toFixed(1))}k`;
      }
      return formatMoney(value);
    case "raw":
    default: {
      const formatted =
        value !== 0 && Math.abs(value) < 0.01
          ? String(Number(value.toPrecision(2)))
          : new Intl.NumberFormat(undefined, {
              maximumFractionDigits: 2,
            }).format(value);
      return forAxis || !unitLabel ? formatted : `${formatted} ${unitLabel}`;
    }
  }
}

/**
 * Subscribes to `useThemeStore.isDark` and observes `document.documentElement` class
 * so charts always stay synchronized across light/dark transitions.
 */
export function useChartDarkMode(): boolean {
  const storeIsDark = useThemeStore((s) => s.isDark);
  const [domDark, setDomDark] = useState<boolean>(() => {
    if (typeof document === "undefined") return storeIsDark;
    return document.documentElement.classList.contains("dark");
  });

  useEffect(() => {
    setDomDark(storeIsDark);
  }, [storeIsDark]);

  useEffect(() => {
    if (typeof document === "undefined" || typeof MutationObserver === "undefined") {
      return;
    }
    const root = document.documentElement;
    const sync = () => {
      setDomDark(root.classList.contains("dark"));
    };
    sync();
    const observer = new MutationObserver(sync);
    observer.observe(root, { attributes: true, attributeFilter: ["class"] });
    return () => observer.disconnect();
  }, []);

  return storeIsDark || domDark;
}

function countSeriesPoints(rawSeries: unknown): number {
  const list = Array.isArray(rawSeries)
    ? rawSeries
    : rawSeries && typeof rawSeries === "object"
      ? [rawSeries]
      : [];
  let total = 0;
  for (const item of list) {
    if (item && typeof item === "object") {
      const data = (item as { data?: unknown }).data;
      if (Array.isArray(data)) total += data.length;
    }
  }
  return total;
}

function applyThemeDefaults(
  rawOption: EChartsCoreOption,
  tokens: ChartThemeTokens,
): EChartsCoreOption {
  const totalPoints = countSeriesPoints(
    (rawOption as { series?: unknown }).series,
  );
  const enableAnimation = totalPoints <= 120;
  const next: EChartsCoreOption = {
    backgroundColor: "transparent",
    color: [...tokens.palette],
    animation: enableAnimation,
    animationDuration: enableAnimation ? 180 : 0,
    animationDurationUpdate: enableAnimation ? 140 : 0,
    stateAnimation: {
      duration: 120,
      easing: "cubicOut",
    },
    ...rawOption,
  };

  if (
    rawOption.tooltip &&
    typeof rawOption.tooltip === "object" &&
    !Array.isArray(rawOption.tooltip)
  ) {
    const rawTooltip = rawOption.tooltip as Record<string, unknown>;
    const rawTextStyle =
      rawTooltip.textStyle && typeof rawTooltip.textStyle === "object"
        ? (rawTooltip.textStyle as Record<string, unknown>)
        : {};
    const rawAxisPointer =
      rawTooltip.axisPointer && typeof rawTooltip.axisPointer === "object"
        ? (rawTooltip.axisPointer as Record<string, unknown>)
        : null;
    const nextAxisPointer = rawAxisPointer
      ? {
          ...rawAxisPointer,
          ...(rawAxisPointer.type === "shadow" && !rawAxisPointer.shadowStyle
            ? {
                shadowStyle: {
                  color: tokens.isDark
                    ? "rgba(255, 255, 255, 0.04)"
                    : "rgba(15, 23, 42, 0.04)",
                },
              }
            : {}),
        }
      : undefined;
    const sanitizeTooltipHtml = (html: string): string =>
      DOMPurify.sanitize(html, {
        ALLOWED_TAGS: ["div", "span", "b", "strong", "br"],
        ALLOWED_ATTR: ["style", "class"],
      });
    const rawFormatter = rawTooltip.formatter;
    const safeFormatter =
      typeof rawFormatter === "function"
        ? (...args: unknown[]) => {
            const result = (rawFormatter as (...a: unknown[]) => unknown)(
              ...args,
            );
            return typeof result === "string"
              ? sanitizeTooltipHtml(result)
              : result;
          }
        : typeof rawFormatter === "string"
          ? sanitizeTooltipHtml(rawFormatter)
          : rawFormatter;

    next.tooltip = {
      ...rawTooltip,
      ...(rawFormatter !== undefined ? { formatter: safeFormatter } : {}),
      ...(nextAxisPointer ? { axisPointer: nextAxisPointer } : {}),
      confine: true,
      transitionDuration: 0,
      backgroundColor: tokens.tooltipBg,
      borderColor: tokens.tooltipBorder,
      borderWidth: 1,
      textStyle: {
        ...rawTextStyle,
        color: tokens.tooltipText,
        fontSize: 12,
      },
    };
  }

  return next;
}

export interface EChartBoxProps {
  option:
    | EChartsCoreOption
    | ((tokens: ChartThemeTokens, isDark: boolean) => EChartsCoreOption);
  height?: number | string;
  className?: string;
  autoBrushLineX?: boolean;
  onReady?: (chart: EChartsInstance) => void;
  onClick?: (params: unknown) => void;
  onBrushEnd?: (params: unknown) => void;
  onZrClick?: (offsetX: number, offsetY: number, chart: EChartsInstance) => void;
  testId?: string;
}

export function EChartBox({
  option,
  height = 220,
  className,
  autoBrushLineX = false,
  onReady,
  onClick,
  onBrushEnd,
  onZrClick,
  testId,
}: EChartBoxProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const chartRef = useRef<EChartsInstance | null>(null);
  const hasRenderedRef = useRef(false);
  const isInteractingRef = useRef(false);
  const pendingOptionRef = useRef<EChartsCoreOption | null>(null);
  const lastDarkRef = useRef<boolean | null>(null);
  const [inView, setInView] = useState<boolean>(
    () => typeof IntersectionObserver === "undefined",
  );
  const isDark = useChartDarkMode();
  const tokens = useMemo(() => getChartThemeTokens(isDark), [isDark]);
  const autoBrushLineXRef = useRef(autoBrushLineX);
  autoBrushLineXRef.current = autoBrushLineX;

  const applyOptionToChart = useCallback(
    (instance: EChartsInstance, rawNext: EChartsCoreOption) => {
      let nextOption = rawNext;
      if (hasRenderedRef.current) {
        const current = instance.getOption() as {
          legend?: Array<{ selected?: Record<string, boolean> }>;
        };
        const currentSelected = current?.legend?.[0]?.selected;
        const baseLegend = nextOption.legend;
        nextOption = {
          ...nextOption,
          animation: false,
          animationDuration: 0,
          animationDurationUpdate: 0,
          ...(currentSelected &&
          baseLegend &&
          typeof baseLegend === "object" &&
          !Array.isArray(baseLegend)
            ? {
                legend: {
                  ...baseLegend,
                  selected: {
                    ...((baseLegend as { selected?: Record<string, boolean> })
                      .selected ?? {}),
                    ...currentSelected,
                  },
                },
              }
            : {}),
        };
      }
      const hasSeries = Array.isArray(nextOption.series)
        ? nextOption.series.length > 0
        : Boolean(nextOption.series);
      instance.setOption(nextOption, { notMerge: true, lazyUpdate: true });
      if (hasSeries) {
        hasRenderedRef.current = true;
      }
      if (autoBrushLineXRef.current && Boolean(nextOption.brush)) {
        instance.dispatchAction({
          type: "takeGlobalCursor",
          key: "brush",
          brushOption: { brushType: "lineX", brushMode: "single" },
        });
      }
    },
    [],
  );

  const onClickRef = useRef(onClick);
  const onBrushEndRef = useRef(onBrushEnd);
  const onZrClickRef = useRef(onZrClick);
  const onReadyRef = useRef(onReady);
  onClickRef.current = onClick;
  onBrushEndRef.current = onBrushEnd;
  onZrClickRef.current = onZrClick;
  onReadyRef.current = onReady;

  useEffect(() => {
    if (inView) return;
    const el = containerRef.current;
    if (!el || typeof IntersectionObserver === "undefined") {
      setInView(true);
      return;
    }
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          setInView(true);
          io.disconnect();
        }
      },
      { rootMargin: "240px 0px" },
    );
    io.observe(el);
    return () => io.disconnect();
  }, [inView]);

  const resolvedOption = useMemo<EChartsCoreOption | null>(() => {
    if (!inView) return null;
    const base = typeof option === "function" ? option(tokens, isDark) : option;
    return applyThemeDefaults(base, tokens);
  }, [inView, option, tokens, isDark]);

  useEffect(() => {
    if (!inView) return;
    const el = containerRef.current;
    if (!el) return;

    const instance = echarts.init(el, undefined, {
      renderer: "canvas",
    });
    chartRef.current = instance;
    hasRenderedRef.current = false;
    isInteractingRef.current = false;
    pendingOptionRef.current = null;

    const flushPending = () => {
      isInteractingRef.current = false;
      const queued = pendingOptionRef.current;
      if (queued && chartRef.current === instance) {
        pendingOptionRef.current = null;
        applyOptionToChart(instance, queued);
      }
    };
    const onPointerEnter = () => {
      isInteractingRef.current = true;
    };
    el.addEventListener("pointerenter", onPointerEnter);
    el.addEventListener("pointerleave", flushPending);

    instance.on("click", (params) => {
      onClickRef.current?.(params);
    });
    instance.on("brushEnd", (params) => {
      isInteractingRef.current = false;
      pendingOptionRef.current = null;
      onBrushEndRef.current?.(params);
    });
    instance.on("globalout", flushPending);
    instance.getZr().on("click", (event) => {
      onZrClickRef.current?.(event.offsetX, event.offsetY, instance);
    });

    onReadyRef.current?.(instance);

    let rafId = 0;
    let lastW = el.clientWidth;
    let lastH = el.clientHeight;
    const scheduleResize = () => {
      if (rafId) return;
      rafId = requestAnimationFrame(() => {
        rafId = 0;
        const nextW = el.clientWidth;
        const nextH = el.clientHeight;
        if (nextW > 0 && nextH > 0 && (nextW !== lastW || nextH !== lastH)) {
          lastW = nextW;
          lastH = nextH;
          instance.resize();
        }
      });
    };

    const observer =
      typeof ResizeObserver !== "undefined"
        ? new ResizeObserver(scheduleResize)
        : null;
    observer?.observe(el);
    if (!observer) {
      window.addEventListener("resize", scheduleResize, { passive: true });
    }

    return () => {
      el.removeEventListener("pointerenter", onPointerEnter);
      el.removeEventListener("pointerleave", flushPending);
      if (rafId) cancelAnimationFrame(rafId);
      observer?.disconnect();
      if (!observer) {
        window.removeEventListener("resize", scheduleResize);
      }
      instance.dispose();
      chartRef.current = null;
      hasRenderedRef.current = false;
      pendingOptionRef.current = null;
    };
  }, [inView, applyOptionToChart]);

  useEffect(() => {
    const instance = chartRef.current;
    if (!instance || !resolvedOption) return;
    const themeChanged =
      lastDarkRef.current !== null && lastDarkRef.current !== isDark;
    lastDarkRef.current = isDark;
    if (hasRenderedRef.current && isInteractingRef.current && !themeChanged) {
      pendingOptionRef.current = resolvedOption;
      return;
    }
    pendingOptionRef.current = null;
    applyOptionToChart(instance, resolvedOption);
  }, [resolvedOption, isDark, applyOptionToChart]);

  useEffect(() => {
    const instance = chartRef.current;
    if (!instance || !hasRenderedRef.current || !autoBrushLineX) return;
    const current = instance.getOption() as { brush?: unknown[] };
    if (!Array.isArray(current?.brush) || current.brush.length === 0) return;
    instance.dispatchAction({
      type: "takeGlobalCursor",
      key: "brush",
      brushOption: { brushType: "lineX", brushMode: "single" },
    });
  }, [autoBrushLineX]);

  const styleHeight = typeof height === "number" ? `${height}px` : height;

  return (
    <div
      ref={containerRef}
      data-testid={testId}
      style={{ height: styleHeight }}
      className={className ? `w-full overflow-hidden ${className}` : "w-full overflow-hidden"}
    />
  );
}
