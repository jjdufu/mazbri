import React, { useMemo } from "react";
import {
  DateRangePicker,
  RefreshButton,
  cn,
  type DateRangePreset,
  type DateRangeValue,
  type RefreshButtonProps,
} from "@/components/ui";
import { useT } from "@/locales";
import { formatDateTime, parseDisplayWallClockMs } from "@/utils/format";
import {
  DEFAULT_TIME_RANGE_PRESET,
  PRESET_SECONDS,
  clampTimeRangeToRetention,
  retentionMinDateYmd,
  type TimeRangePreset,
  type TimeRangeValue,
} from "@/utils/ops/time-range";
import {
  AUTO_REFRESH_INTERVALS,
  type AutoRefreshInterval,
} from "@/utils/ops/useSilentPoll";

type RollingPreset = Exclude<TimeRangePreset, "custom">;

const QUICK_PRESETS: readonly RollingPreset[] = [
  "5m",
  "15m",
  "1h",
  "6h",
  "24h",
  "7d",
];

const MORE_PRESETS: readonly RollingPreset[] = [
  "1m",
  "30m",
  "3h",
  "12h",
  "3d",
  "15d",
  "30d",
];

export { RefreshButton, type RefreshButtonProps };

export interface OpsTimeBarProps {
  value: TimeRangeValue;
  onChange: (next: TimeRangeValue) => void;
  onRefresh?: () => void;
  loading?: boolean;
  autoRefresh?: AutoRefreshInterval;
  onAutoRefreshChange?: (next: AutoRefreshInterval) => void;
  autoRefreshPaused?: boolean;
  /** 可选明细保留天数上限；启用后隐藏超期预设并禁用早于保留期的自定义日期。 */
  maxRetentionDays?: number;
  extra?: React.ReactNode;
  className?: string;
}

export function OpsTimeBar({
  value,
  onChange,
  onRefresh,
  loading = false,
  autoRefresh,
  onAutoRefreshChange,
  autoRefreshPaused = false,
  maxRetentionDays,
  extra,
  className,
}: OpsTimeBarProps) {
  const { t } = useT();

  const maxRetentionSeconds =
    maxRetentionDays !== undefined && maxRetentionDays > 0
      ? Math.floor(maxRetentionDays) * 86400
      : null;

  const visibleQuickPresets = useMemo(
    () =>
      maxRetentionSeconds === null
        ? QUICK_PRESETS
        : QUICK_PRESETS.filter((p) => PRESET_SECONDS[p] <= maxRetentionSeconds),
    [maxRetentionSeconds],
  );

  const visibleMorePresets = useMemo(
    () =>
      maxRetentionSeconds === null
        ? MORE_PRESETS
        : MORE_PRESETS.filter((p) => PRESET_SECONDS[p] <= maxRetentionSeconds),
    [maxRetentionSeconds],
  );

  const isQuickPreset = (visibleQuickPresets as readonly string[]).includes(
    value.preset,
  );
  const isExtendedPreset = (visibleMorePresets as readonly string[]).includes(
    value.preset,
  );

  const extendedPresetItems = useMemo<readonly DateRangePreset[]>(
    () =>
      visibleMorePresets.map((key) => ({
        key,
        label: key,
        durationMs: PRESET_SECONDS[key] * 1000,
      })),
    [visibleMorePresets],
  );

  const minDateYmd =
    maxRetentionDays !== undefined && maxRetentionDays > 0
      ? retentionMinDateYmd(maxRetentionDays)
      : undefined;

  const pickerValue = useMemo<DateRangeValue>(
    () =>
      value.preset === "custom"
        ? {
            start: formatDateTime(value.start * 1000),
            end: formatDateTime(value.end * 1000),
          }
        : { start: "", end: "" },
    [value.preset, value.start, value.end],
  );

  const pickerDisplayLabel = isExtendedPreset
    ? t(`ops.timeRange.presets.${value.preset}`)
    : undefined;

  const handlePresetSelect = (preset: RollingPreset) => {
    const end = Math.floor(Date.now() / 1000);
    const start = end - PRESET_SECONDS[preset];
    onChange({ preset, start, end });
  };

  const handleCustomChange = (next: DateRangeValue) => {
    if (!next.start || !next.end) {
      handlePresetSelect(DEFAULT_TIME_RANGE_PRESET);
      return;
    }
    const sMs = parseDisplayWallClockMs(next.start);
    const eMs = parseDisplayWallClockMs(next.end);
    if (!Number.isFinite(sMs) || !Number.isFinite(eMs) || eMs <= sMs) {
      return;
    }
    const customRange: TimeRangeValue = {
      preset: "custom",
      start: Math.floor(sMs / 1000),
      end: Math.floor(eMs / 1000),
    };
    onChange(
      maxRetentionDays !== undefined && maxRetentionDays > 0
        ? clampTimeRangeToRetention(customRange, maxRetentionDays)
        : customRange,
    );
  };

  return (
    <div
      className={cn(
        "flex flex-wrap lg:flex-nowrap items-center gap-1.5 shrink-0",
        className,
      )}
    >
      {extra}

      <div
        role="group"
        aria-label={t("ops.timeRange.start")}
        className="inline-flex h-8 shrink-0 items-center gap-0.5 rounded-md border border-control-border bg-muted p-0.5"
      >
        {visibleQuickPresets.map((preset) => {
          const active = value.preset === preset;
          return (
            <button
              key={preset}
              type="button"
              onClick={() => handlePresetSelect(preset)}
              title={t(`ops.timeRange.presets.${preset}`)}
              className={cn(
                "inline-flex h-full items-center justify-center rounded-md px-1.5 text-xs font-mono-tech transition-colors cursor-pointer whitespace-nowrap",
                active
                  ? "bg-card text-xblue font-semibold shadow-xs"
                  : "font-medium text-muted-foreground hover:text-foreground hover:bg-nav-hover-bg",
              )}
            >
              {preset}
            </button>
          );
        })}
      </div>

      <DateRangePicker
        value={pickerValue}
        onChange={handleCustomChange}
        minDate={minDateYmd}
        presets={extendedPresetItems}
        presetTitle={t("ops.timeRange.moreRanges")}
        activePresetKey={isExtendedPreset ? value.preset : null}
        onPresetSelect={(preset) =>
          handlePresetSelect(preset.key as RollingPreset)
        }
        displayLabel={pickerDisplayLabel}
        placeholder={t("ops.timeRange.presets.custom")}
        clearable={!isQuickPreset}
        align="right"
        className="w-auto max-w-[205px] shrink-0"
      />

      {autoRefresh !== undefined && onAutoRefreshChange && (
        <div
          role="group"
          aria-label={t("ops.autoRefresh.label")}
          title={
            autoRefresh !== "off" && autoRefreshPaused
              ? t("ops.autoRefresh.pausedCustom")
              : t("ops.autoRefresh.label")
          }
          className="inline-flex h-8 shrink-0 items-center gap-0.5 rounded-md border border-control-border bg-muted p-0.5"
        >
          {AUTO_REFRESH_INTERVALS.map((opt) => {
            const active = autoRefresh === opt;
            const isPolling = active && opt !== "off";
            const label =
              opt === "off"
                ? t("ops.autoRefresh.off")
                : opt === "15"
                  ? t("ops.autoRefresh.s15")
                  : t("ops.autoRefresh.s30");
            return (
              <button
                key={opt}
                type="button"
                onClick={() => onAutoRefreshChange(opt)}
                className={cn(
                  "inline-flex h-full items-center gap-1 rounded-md px-1.5 text-xs font-mono-tech transition-colors cursor-pointer whitespace-nowrap",
                  active
                    ? "bg-card text-xblue font-semibold shadow-xs"
                    : "font-medium text-muted-foreground hover:text-foreground hover:bg-nav-hover-bg",
                )}
              >
                {isPolling && (
                  <span
                    className={cn(
                      "h-1.5 w-1.5 rounded-full shrink-0",
                      autoRefreshPaused
                        ? "bg-warning-fg"
                        : "bg-success-fg animate-pulse",
                    )}
                  />
                )}
                <span>{label}</span>
              </button>
            );
          })}
        </div>
      )}

      {onRefresh && <RefreshButton onRefresh={onRefresh} loading={loading} />}
    </div>
  );
}
