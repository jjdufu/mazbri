import { useCallback, useEffect, useMemo, useRef } from "react";
import { useSearchParams } from "react-router";
import { useAuthStore } from "@/stores/auth";
import type { OpsRange } from "@/types/api/billing-ops";
import type { RouteLocationRaw } from "@/types/router";
import { isAdminRole, isBizRole, isViewerRole } from "@/utils/ops/roles";
import { resolveOpsTab, type OpsTabDef } from "@/utils/ops/tabs";
import {
  DEFAULT_TIME_RANGE_PRESET,
  PRESET_SECONDS,
  defaultTimeRange,
  rangeFromQuery,
  type TimeRangePreset,
  type TimeRangeValue,
} from "@/utils/ops/time-range";

export const STEP_CANDIDATES = [15, 60, 300, 3600] as const;

export function resolveStep(rangeSeconds: number): number {
  if (!Number.isFinite(rangeSeconds) || rangeSeconds <= 0) {
    return STEP_CANDIDATES[0];
  }
  const raw = rangeSeconds / 300;
  for (const candidate of STEP_CANDIDATES) {
    if (raw <= candidate) {
      return candidate;
    }
  }
  return STEP_CANDIDATES[STEP_CANDIDATES.length - 1];
}

export function toOpsRange(range: TimeRangeValue): OpsRange {
  if (range.preset !== "custom") {
    return range.preset;
  }
  const secs = Math.max(1, range.end - range.start);
  if (secs <= 60) return "1m";
  if (secs <= 300) return "5m";
  if (secs <= 900) return "15m";
  if (secs <= 1800) return "30m";
  if (secs <= 3600) return "1h";
  if (secs <= 3 * 3600) return "3h";
  if (secs <= 6 * 3600) return "6h";
  if (secs <= 12 * 3600) return "12h";
  if (secs <= 86400) return "24h";
  if (secs <= 3 * 86400) return "3d";
  if (secs <= 7 * 86400) return "7d";
  if (secs <= 15 * 86400) return "15d";
  return "30d";
}

export function toLocationHref(target: RouteLocationRaw | null | undefined): string {
  if (!target) return "";
  if (typeof target === "string") return target;
  const path = target.path ?? "";
  const query = target.query;
  if (!query) return path;
  const params = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) {
    if (v === undefined || v === null) continue;
    if (Array.isArray(v)) {
      for (const item of v) {
        if (item !== null && item !== undefined) params.append(k, String(item));
      }
    } else {
      params.set(k, String(v));
    }
  }
  const qs = params.toString();
  return qs ? `${path}?${qs}` : path;
}

export function useOpsRole() {
  const role = useAuthStore((s) => s.info.role);
  return useMemo(
    () => ({
      role,
      isAdmin: isAdminRole(role),
      isBiz: isBizRole(role),
      isViewer: isViewerRole(role),
    }),
    [role],
  );
}

export function useOpsTabUrl<T extends string>(
  tabs: readonly OpsTabDef<T>[],
  preferredDefault: T,
) {
  const { role } = useOpsRole();
  const [searchParams, setSearchParams] = useSearchParams();
  const searchParamsRef = useRef(searchParams);
  searchParamsRef.current = searchParams;
  const setSearchParamsRef = useRef(setSearchParams);
  setSearchParamsRef.current = setSearchParams;

  const queryTab = searchParams.get("tab") ?? undefined;

  const resolved = useMemo(
    () =>
      resolveOpsTab({
        role,
        tabs,
        queryTab,
        preferredDefault,
      }),
    [role, tabs, queryTab, preferredDefault],
  );

  const activeTab = (resolved.activeTab ?? preferredDefault) as T;

  useEffect(() => {
    if (resolved.activeTab && queryTab && resolved.fellBack) {
      const targetTab = resolved.activeTab;
      if (searchParamsRef.current.get("tab") === targetTab) return;
      const next = new URLSearchParams(searchParamsRef.current);
      next.set("tab", targetTab);
      setSearchParamsRef.current(next, { replace: true });
    }
  }, [resolved.activeTab, resolved.fellBack, queryTab]);

  const setActiveTab = useCallback((nextTab: T) => {
    if (searchParamsRef.current.get("tab") === nextTab) return;
    const next = new URLSearchParams(searchParamsRef.current);
    next.set("tab", nextTab);
    setSearchParamsRef.current(next, { replace: true });
  }, []);

  return {
    visibleTabs: resolved.visibleTabs,
    activeTab,
    setActiveTab,
  };
}

export function useOpsTimeRangeUrl(
  defaultPreset: Exclude<TimeRangePreset, "custom"> = DEFAULT_TIME_RANGE_PRESET,
) {
  const [searchParams, setSearchParams] = useSearchParams();
  const searchParamsRef = useRef(searchParams);
  searchParamsRef.current = searchParams;
  const setSearchParamsRef = useRef(setSearchParams);
  setSearchParamsRef.current = setSearchParams;

  const trPreset = searchParams.get("tr_preset");
  const trStart = searchParams.get("tr_start");
  const trEnd = searchParams.get("tr_end");

  const queryRange = useMemo(
    () =>
      rangeFromQuery({
        tr_preset: trPreset,
        tr_start: trStart,
        tr_end: trEnd,
      }),
    [trPreset, trStart, trEnd],
  );

  const fallbackRef = useRef<{
    preset: Exclude<TimeRangePreset, "custom">;
    range: TimeRangeValue;
  } | null>(null);

  let timeRange: TimeRangeValue;
  if (queryRange !== null) {
    fallbackRef.current = null;
    timeRange = queryRange;
  } else {
    if (
      fallbackRef.current === null ||
      fallbackRef.current.preset !== defaultPreset
    ) {
      fallbackRef.current = {
        preset: defaultPreset,
        range: defaultTimeRange(defaultPreset),
      };
    }
    timeRange = fallbackRef.current.range;
  }

  const setTimeRange = useCallback((next: TimeRangeValue) => {
    const nextPreset = next.preset;
    const nextStart = String(Math.floor(next.start));
    const nextEnd = String(Math.floor(next.end));
    const current = searchParamsRef.current;
    if (
      current.get("tr_preset") === nextPreset &&
      current.get("tr_start") === nextStart &&
      current.get("tr_end") === nextEnd
    ) {
      return;
    }
    const params = new URLSearchParams(current);
    params.set("tr_preset", nextPreset);
    params.set("tr_start", nextStart);
    params.set("tr_end", nextEnd);
    setSearchParamsRef.current(params, { replace: true });
  }, []);

  const selectPreset = useCallback(
    (preset: Exclude<TimeRangePreset, "custom">) => {
      const end = Math.floor(Date.now() / 1000);
      const start = end - PRESET_SECONDS[preset];
      setTimeRange({ preset, start, end });
    },
    [setTimeRange],
  );

  return {
    timeRange,
    setTimeRange,
    selectPreset,
  };
}
