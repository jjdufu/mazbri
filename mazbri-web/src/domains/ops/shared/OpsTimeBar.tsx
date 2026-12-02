import React, { useMemo } from "react";
import { RefreshCw } from "lucide-react";
import {
  DateRangePicker,
  IconButton,
  cn,
  type DateRangeValue,
} from "@/components/ui";
import { useT } from "@/locales";
import { formatDateTime, parseDisplayWallClockMs } from "@/utils/format";
import {
  PRESET_SECONDS,
  type TimeRangeValue,
} from "@/utils/ops/time-range";

type QuickPreset = "15m" | "1h" | "6h" | "24h";

const PRESETS: readonly QuickPreset[] = ["15m", "1h", "6h", "24h"];

const SHORT_PRESET_LABELS: Record<QuickPreset, string> = {
  "15m": "15m",
  "1h": "1h",
  "6h": "6h",
  "24h": "24h",
};

export interface RefreshButtonProps {
  onRefresh?: () => void;
  loading?: boolean;
}

export function RefreshButton({
  onRefresh,
  loading = false,
}: RefreshButtonProps) {
  const { t } = useT();
  if (!onRefresh) return null;

  return (
    <IconButton
      size="md"
      onClick={onRefresh}
      disabled={loading}
      aria-label={t("common.actions.refresh")}
      title={t("common.actions.refresh")}
      className="border border-control-border bg-control-bg"
    >
      <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
    </IconButton>
  );
}

export interface OpsTimeBarProps {
  value: TimeRangeValue;
  onChange: (next: TimeRangeValue) => void;
  onRefresh?: () => void;
  loading?: boolean;
  extra?: React.ReactNode;
  className?: string;
}

export function OpsTimeBar({
  value,
  onChange,
  onRefresh,
  loading = false,
  extra,
  className,
}: OpsTimeBarProps) {
  const { t } = useT();

  const isQuickPreset = (PRESETS as readonly string[]).includes(value.preset);

  const pickerValue = useMemo<DateRangeValue>(
    () =>
      !isQuickPreset
        ? {
            start: formatDateTime(value.start * 1000),
            end: formatDateTime(value.end * 1000),
          }
        : { start: "", end: "" },
    [isQuickPreset, value.start, value.end],
  );

  const handlePresetClick = (preset: QuickPreset) => {
    const end = Math.floor(Date.now() / 1000);
    const start = end - PRESET_SECONDS[preset];
    onChange({ preset, start, end });
  };

  const handleCustomChange = (next: DateRangeValue) => {
    if (!next.start || !next.end) {
      handlePresetClick("1h");
      return;
    }
    const sMs = parseDisplayWallClockMs(next.start);
    const eMs = parseDisplayWallClockMs(next.end);
    if (!Number.isFinite(sMs) || !Number.isFinite(eMs) || eMs <= sMs) {
      return;
    }
    onChange({
      preset: "custom",
      start: Math.floor(sMs / 1000),
      end: Math.floor(eMs / 1000),
    });
  };

  return (
    <div
      className={cn(
        "flex flex-wrap items-center gap-1.5 shrink-0",
        className,
      )}
    >
      {extra}

      <div
        role="group"
        aria-label={t("ops.timeRange.start")}
        className="inline-flex h-8 items-center gap-0.5 rounded-md border border-control-border bg-muted p-0.5"
      >
        {PRESETS.map((preset) => {
          const active = value.preset === preset;
          return (
            <button
              key={preset}
              type="button"
              onClick={() => handlePresetClick(preset)}
              title={t(`ops.timeRange.presets.${preset}`)}
              className={cn(
                "inline-flex h-full items-center justify-center rounded-md px-2 text-xs font-mono-tech transition-colors cursor-pointer whitespace-nowrap",
                active
                  ? "bg-card text-xblue font-semibold shadow-xs"
                  : "font-medium text-muted-foreground hover:text-foreground hover:bg-nav-hover-bg",
              )}
            >
              {SHORT_PRESET_LABELS[preset]}
            </button>
          );
        })}
      </div>

      <DateRangePicker
        value={pickerValue}
        onChange={handleCustomChange}
        showPresets={false}
        placeholder={t("ops.timeRange.presets.custom")}
        clearable={!isQuickPreset}
        align="right"
      />

      <RefreshButton onRefresh={onRefresh} loading={loading} />
    </div>
  );
}
