import { useCallback, useEffect, useRef, useState } from "react";
import type { TimeRangeValue } from "./time-range";

export type AutoRefreshInterval = "off" | "15" | "30";

export const AUTO_REFRESH_INTERVALS: readonly AutoRefreshInterval[] = [
  "off",
  "15",
  "30",
];

export const DEFAULT_AUTO_REFRESH_INTERVAL: AutoRefreshInterval = "off";

export const AUTO_REFRESH_STORAGE_KEY = "mazbri.ops.autoRefreshInterval.v2";

const listeners = new Set<() => void>();

export function parseAutoRefreshInterval(
  raw: string | null | undefined,
): AutoRefreshInterval {
  if (raw === "off" || raw === "15" || raw === "30") {
    return raw;
  }
  return DEFAULT_AUTO_REFRESH_INTERVAL;
}

export function autoRefreshIntervalMs(
  interval: AutoRefreshInterval,
): number | null {
  if (interval === "off") return null;
  return Number(interval) * 1000;
}

export function readAutoRefreshInterval(): AutoRefreshInterval {
  if (typeof window === "undefined") return DEFAULT_AUTO_REFRESH_INTERVAL;
  try {
    return parseAutoRefreshInterval(
      window.localStorage.getItem(AUTO_REFRESH_STORAGE_KEY),
    );
  } catch {
    return DEFAULT_AUTO_REFRESH_INTERVAL;
  }
}

export function writeAutoRefreshInterval(next: AutoRefreshInterval): void {
  if (typeof window !== "undefined") {
    try {
      window.localStorage.setItem(AUTO_REFRESH_STORAGE_KEY, next);
    } catch {
      // Ignore storage quota or private-mode errors
    }
  }
  for (const listener of listeners) {
    listener();
  }
}

export function useAutoRefreshInterval(): [
  AutoRefreshInterval,
  (next: AutoRefreshInterval) => void,
] {
  const [interval, setIntervalState] = useState<AutoRefreshInterval>(() =>
    readAutoRefreshInterval(),
  );

  useEffect(() => {
    const sync = () => setIntervalState(readAutoRefreshInterval());
    listeners.add(sync);
    const onStorage = (event: StorageEvent) => {
      if (event.key === AUTO_REFRESH_STORAGE_KEY) sync();
    };
    window.addEventListener("storage", onStorage);
    return () => {
      listeners.delete(sync);
      window.removeEventListener("storage", onStorage);
    };
  }, []);

  const setInterval = useCallback((next: AutoRefreshInterval) => {
    setIntervalState(next);
    writeAutoRefreshInterval(next);
  }, []);

  return [interval, setInterval];
}

export interface UseSilentPollOptions {
  interval: AutoRefreshInterval;
  paused?: boolean;
  onTick: () => void | Promise<void>;
}

/**
 * Lightweight AJAX-style silent polling hook.
 * - Pauses automatically when tab is hidden (`visibilityState !== "visible"`).
 * - Pauses when `interval === "off"` or `paused === true`.
 * - Prevents overlapping requests via an in-flight lock.
 */
export function useSilentPoll({
  interval,
  paused = false,
  onTick,
}: UseSilentPollOptions): void {
  const onTickRef = useRef(onTick);
  onTickRef.current = onTick;

  const inFlightRef = useRef(false);
  const lastTickAtRef = useRef<number>(Date.now());

  useEffect(() => {
    const ms = autoRefreshIntervalMs(interval);
    if (!ms || paused || typeof window === "undefined") return;

    const trigger = () => {
      if (
        typeof document !== "undefined" &&
        document.visibilityState !== "visible"
      ) {
        return;
      }
      if (inFlightRef.current) return;
      inFlightRef.current = true;
      lastTickAtRef.current = Date.now();
      Promise.resolve(onTickRef.current())
        .catch(() => {
          // Silent background polls never surface unhandled rejections
        })
        .finally(() => {
          inFlightRef.current = false;
        });
    };

    const timerId = window.setInterval(trigger, ms);
    const onVisibility = () => {
      if (
        document.visibilityState === "visible" &&
        Date.now() - lastTickAtRef.current >= ms
      ) {
        trigger();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);

    return () => {
      window.clearInterval(timerId);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [interval, paused]);
}

/**
 * Shared state controller for OpsTimeBar + silent background polling.
 * Keeps URL time range untouched while incrementing `silentTick` on active presets.
 */
export function useOpsAutoRefresh(timeRange: TimeRangeValue) {
  const [autoRefresh, setAutoRefresh] = useAutoRefreshInterval();
  const [silentTick, setSilentTick] = useState(0);
  const autoRefreshPaused = timeRange.preset === "custom";

  const handleSilentTick = useCallback(() => {
    setSilentTick((v) => v + 1);
  }, []);

  useSilentPoll({
    interval: autoRefresh,
    paused: autoRefreshPaused,
    onTick: handleSilentTick,
  });

  return {
    autoRefresh,
    setAutoRefresh,
    autoRefreshPaused,
    silentTick,
  };
}
