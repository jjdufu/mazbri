/** Shared time-range helpers. URL `tr_start`/`tr_end` are Unix seconds. */
import {
  formatDisplayDateYmd,
  formatWallClockHm,
  formatWallClockMdHm,
} from "@/utils/format";

export type TimeRangePreset =
  | "1m"
  | "5m"
  | "15m"
  | "30m"
  | "1h"
  | "3h"
  | "6h"
  | "12h"
  | "24h"
  | "3d"
  | "7d"
  | "15d"
  | "30d"
  | "custom";

export interface TimeRangeValue {
  preset: TimeRangePreset;
  start: number;
  end: number;
}

export const PRESET_SECONDS: Record<Exclude<TimeRangePreset, "custom">, number> = {
  "1m": 60,
  "5m": 5 * 60,
  "15m": 15 * 60,
  "30m": 30 * 60,
  "1h": 3600,
  "3h": 3 * 3600,
  "6h": 6 * 3600,
  "12h": 12 * 3600,
  "24h": 86400,
  "3d": 3 * 86400,
  "7d": 7 * 86400,
  "15d": 15 * 86400,
  "30d": 30 * 86400,
};

type QueryValue = string | null | (string | null)[] | undefined;

function firstString(value: QueryValue): string | undefined {
  const v = Array.isArray(value) ? value[0] : value;
  return typeof v === "string" ? v : undefined;
}

/** Range from route query `tr_preset`/`tr_start`/`tr_end`, or null when absent or invalid. */
export function rangeFromQuery(query: Record<string, QueryValue>): TimeRangeValue | null {
  const preset = firstString(query.tr_preset);
  const startRaw = firstString(query.tr_start);
  const endRaw = firstString(query.tr_end);
  if (!preset || !startRaw || !endRaw) return null;
  if (!(preset in PRESET_SECONDS) && preset !== "custom") return null;
  const start = Number(startRaw);
  const end = Number(endRaw);
  if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) return null;
  return { preset: preset as TimeRangePreset, start: Math.floor(start), end: Math.floor(end) };
}

export function sameRange(a: TimeRangeValue | null, b: TimeRangeValue | null): boolean {
  return !!a && !!b && a.preset === b.preset && a.start === b.start && a.end === b.end;
}

export const DEFAULT_TIME_RANGE_PRESET = "15m" as const;

/** 默认近 15m（或指定预设）时间窗，供运维父页共用。 */
export function defaultTimeRange(
  preset: Exclude<TimeRangePreset, "custom"> = DEFAULT_TIME_RANGE_PRESET,
): TimeRangeValue {
  const end = Math.floor(Date.now() / 1000);
  const start = end - PRESET_SECONDS[preset];
  return { preset, start, end };
}

/** 将 Unix 秒格式化为 Asia/Shanghai 墙钟 HH:mm，供热力图轴标签等共用。 */
export function formatClockHm(tsSeconds: number): string {
  return formatWallClockHm(tsSeconds * 1000);
}

/**
 * 时间轴标签：窗口 ≤ 24h 用 `HH:mm`，更长用 `MM-DD HH:mm`（均为 Asia/Shanghai）。
 */
export function formatAxisTime(ms: number, spanSecs: number): string {
  return spanSecs > 86400 ? formatWallClockMdHm(ms) : formatWallClockHm(ms);
}

/**
 * 求值用时间窗：预设为滚动窗口，每次刷新以「现在」为终点重算；自定义区间原样返回。
 */
export function resolveRange(value: TimeRangeValue, nowSec = Math.floor(Date.now() / 1000)): TimeRangeValue {
  if (value.preset === "custom") return { ...value };
  return { preset: value.preset, start: nowSec - PRESET_SECONDS[value.preset], end: nowSec };
}

const ORDERED_ROLLING_PRESETS: readonly Exclude<TimeRangePreset, "custom">[] = [
  "1m",
  "5m",
  "15m",
  "30m",
  "1h",
  "3h",
  "6h",
  "12h",
  "24h",
  "3d",
  "7d",
  "15d",
  "30d",
];

function largestPresetWithin(maxSeconds: number): Exclude<TimeRangePreset, "custom"> {
  let best: Exclude<TimeRangePreset, "custom"> = ORDERED_ROLLING_PRESETS[0];
  for (const preset of ORDERED_ROLLING_PRESETS) {
    if (PRESET_SECONDS[preset] <= maxSeconds) {
      best = preset;
    }
  }
  return best;
}

/** 将时间窗收口至明细保留期（天）内，避免越界预设或历史自定义区间触发后端 400。 */
export function clampTimeRangeToRetention(
  value: TimeRangeValue,
  maxRetentionDays: number,
  nowSec = Math.floor(Date.now() / 1000),
): TimeRangeValue {
  const maxSeconds = Math.max(1, Math.floor(maxRetentionDays)) * 86400;
  const minStart = nowSec - maxSeconds;
  if (value.preset !== "custom") {
    if (PRESET_SECONDS[value.preset] > maxSeconds) {
      const preset = largestPresetWithin(maxSeconds);
      return { preset, start: nowSec - PRESET_SECONDS[preset], end: nowSec };
    }
    if (value.start < minStart || value.end - value.start > maxSeconds) {
      return {
        preset: value.preset,
        start: nowSec - PRESET_SECONDS[value.preset],
        end: nowSec,
      };
    }
    return value;
  }
  if (
    value.start >= minStart &&
    value.end > value.start &&
    value.end - value.start <= maxSeconds
  ) {
    return value;
  }
  if (value.end <= minStart) {
    const preset = largestPresetWithin(maxSeconds);
    return { preset, start: nowSec - PRESET_SECONDS[preset], end: nowSec };
  }
  const clampedStart = Math.max(minStart, value.end - maxSeconds);
  return { preset: "custom", start: clampedStart, end: value.end };
}

/**
 * 面板请求实时求值：滚动预设先按当前时刻重算 [nowSec - span, nowSec]，再按可选保留期（天）裁剪下界与最大跨度。
 */
export function resolveRetentionRange(
  value: TimeRangeValue,
  maxRetentionDays?: number,
  nowSec = Math.floor(Date.now() / 1000),
): TimeRangeValue {
  const rolled = resolveRange(value, nowSec);
  if (maxRetentionDays === undefined || maxRetentionDays <= 0) {
    return rolled;
  }
  return clampTimeRangeToRetention(rolled, maxRetentionDays, nowSec);
}

/** custom 区间 URL 二次改写防抖余量（秒），取后端 60 秒时钟偏斜容忍窗口的一半。 */
export const CUSTOM_URL_CLAMP_SLACK_SECS = 30;

/**
 * 判定当前路由时间窗是否违反目标保留期而必须回写 URL：
 * - 滚动预设仅在预设跨度本身超出 maxRetentionDays 时返回 true（合法预设不随秒级时钟推进反复改写 URL）；
 * - custom 区间仅在反转、跨度超限或起点早于 (minStart - 30s) 时返回 true。
 *   任意在 t0 经 clampTimeRangeToRetention 收口得到的 c 均满足 c.start >= t0 - maxSeconds 且 c.end > c.start，
 *   在 [t0, t0 + 30s] 内对本函数恒为定点 false（含 end 紧邻保留下界的窄窗口）。
 */
export function shouldSyncTimeRangeUrl(
  value: TimeRangeValue,
  maxRetentionDays: number,
  nowSec = Math.floor(Date.now() / 1000),
): boolean {
  const maxSeconds = Math.max(1, Math.floor(maxRetentionDays)) * 86400;
  if (value.preset !== "custom") {
    return PRESET_SECONDS[value.preset] > maxSeconds;
  }
  const minStart = nowSec - maxSeconds;
  return (
    value.end <= value.start ||
    value.end - value.start > maxSeconds ||
    value.start < minStart - CUSTOM_URL_CLAMP_SLACK_SECS
  );
}

/** 计算给定保留天数对应的最早可选自然日（Asia/Shanghai，YYYY-MM-DD）。 */
export function retentionMinDateYmd(
  maxRetentionDays: number,
  nowMs: number = Date.now(),
): string {
  const days = Math.max(1, Math.floor(maxRetentionDays));
  return formatDisplayDateYmd(nowMs - days * 86_400_000);
}
