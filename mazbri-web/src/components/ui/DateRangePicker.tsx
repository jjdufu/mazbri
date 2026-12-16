import React, { useEffect, useMemo, useState } from "react";
import { Calendar, ChevronLeft, ChevronRight, Clock, X } from "lucide-react";
import {
  formatDateTime,
  formatDisplayDateYmd,
  parseDisplayWallClockMs,
} from "@/utils/format";
import { cn } from "./cn";
import { Button, Popover } from "./primitives";
import { useUiTx } from "./tx";

export interface DateRangeValue {
  start: string;
  end: string;
}

export interface DateRangePreset {
  readonly key: string;
  readonly label: string;
  readonly durationMs?: number;
  /** "past" (default): [now - durationMs, now]; "future": [now, now + durationMs]. */
  readonly direction?: "past" | "future";
  /** Optional explicit range resolver (e.g. This Month / Last Month). */
  readonly resolve?: () => DateRangeValue;
}

export interface DateRangePickerProps {
  value: DateRangeValue;
  onChange: (next: DateRangeValue) => void;
  presets?: readonly DateRangePreset[];
  /** Optional label above preset chips. */
  presetTitle?: string;
  /** Active preset key to highlight when parent manages rolling presets. */
  activePresetKey?: string | null;
  /** Intercept preset clicks (e.g. OpsTimeBar rolling presets) instead of emitting static custom bounds. */
  onPresetSelect?: (preset: DateRangePreset) => void;
  /** Optional compact override for trigger text (e.g. active extended relative preset). */
  displayLabel?: string;
  /** Show HH:mm[:ss] time inputs and emit full wall-clock timestamps; when false, emits YYYY-MM-DD dates. */
  showTime?: boolean;
  /** Optional inclusive lower bound (`YYYY-MM-DD`); earlier dates are disabled. */
  minDate?: string;
  placeholder?: string;
  clearable?: boolean;
  disabled?: boolean;
  align?: "left" | "right";
  className?: string;
  testId?: string;
}

export interface DatePickerProps {
  value: string;
  onChange: (next: string) => void;
  /** Emit full YYYY-MM-DD HH:mm:ss when true, or YYYY-MM-DD when false (default false). */
  showTime?: boolean;
  placeholder?: string;
  clearable?: boolean;
  disabled?: boolean;
  align?: "left" | "right";
  className?: string;
  id?: string;
  testId?: string;
}

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

function parseYmdParts(ymd: string): { y: number; m: number; d: number } | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(ymd.trim());
  if (!m) return null;
  return { y: Number(m[1]), m: Number(m[2]), d: Number(m[3]) };
}

function splitWallClock(raw: string): { ymd: string; time: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ymd: "", time: "" };
  if (/^\d{4}-\d{2}-\d{2}$/.test(trimmed)) {
    return { ymd: trimmed, time: "" };
  }
  const ms = parseDisplayWallClockMs(trimmed);
  if (!Number.isFinite(ms)) return { ymd: trimmed.slice(0, 10), time: "" };
  const formatted = formatDateTime(ms); // YYYY-MM-DD HH:mm:ss (Asia/Shanghai)
  const hhmmss = formatted.slice(11, 19);
  const hhmm = formatted.slice(11, 16);
  const sec = formatted.slice(17, 19);
  return {
    ymd: formatted.slice(0, 10),
    time: sec === "00" || sec === "59" ? hhmm : hhmmss,
  };
}

function normalizeTimeDisplay(raw: string, fallback: string): string {
  const cleaned = raw.trim();
  const hm = /^(\d{1,2}):(\d{1,2})$/.exec(cleaned);
  if (hm) {
    const hh = Math.min(23, Math.max(0, Number(hm[1])));
    const mm = Math.min(59, Math.max(0, Number(hm[2])));
    return `${pad2(hh)}:${pad2(mm)}`;
  }
  const hms = /^(\d{1,2}):(\d{1,2}):(\d{1,2})$/.exec(cleaned);
  if (hms) {
    const hh = Math.min(23, Math.max(0, Number(hms[1])));
    const mm = Math.min(59, Math.max(0, Number(hms[2])));
    const ss = Math.min(59, Math.max(0, Number(hms[3])));
    return `${pad2(hh)}:${pad2(mm)}:${pad2(ss)}`;
  }
  return fallback;
}

function toFullTime(raw: string, fallbackHm: string, defaultSec: "00" | "59"): string {
  const norm = normalizeTimeDisplay(raw, fallbackHm);
  return norm.length === 8 ? norm : `${norm}:${defaultSec}`;
}

function formatTriggerRange(val: DateRangeValue, showTime: boolean): string {
  if (!showTime) {
    const s = splitWallClock(val.start).ymd;
    const e = splitWallClock(val.end).ymd;
    if (s && e) return `${s} ~ ${e}`;
    if (s) return `${s} ~`;
    if (e) return `~ ${e}`;
    return "";
  }
  const s = splitWallClock(val.start);
  const e = splitWallClock(val.end);
  const fmt = (p: { ymd: string; time: string }, def: string) =>
    p.ymd ? `${p.ymd.slice(5)} ${p.time || def}` : "";
  const sStr = fmt(s, "00:00");
  const eStr = fmt(e, "23:59");
  if (sStr && eStr) return `${sStr} ~ ${eStr}`;
  if (sStr) return `${sStr} ~`;
  if (eStr) return `~ ${eStr}`;
  return "";
}

function formatTriggerSingle(raw: string, showTime: boolean): string {
  const p = splitWallClock(raw);
  if (!p.ymd) return "";
  if (!showTime) return p.ymd;
  return `${p.ymd} ${p.time || "00:00"}`;
}

function resolveMonthRange(offsetMonths: number): DateRangeValue {
  const today = parseYmdParts(formatDisplayDateYmd()) ?? { y: 2026, m: 1, d: 1 };
  const first = new Date(Date.UTC(today.y, today.m - 1 + offsetMonths, 1));
  const last = new Date(Date.UTC(first.getUTCFullYear(), first.getUTCMonth() + 1, 0));
  const start = `${first.getUTCFullYear()}-${pad2(first.getUTCMonth() + 1)}-01`;
  const end = `${last.getUTCFullYear()}-${pad2(last.getUTCMonth() + 1)}-${pad2(last.getUTCDate())}`;
  return { start, end };
}

function resolveDateRangePreset(
  preset: DateRangePreset,
  showTime: boolean,
): DateRangeValue {
  if (preset.resolve) {
    const res = preset.resolve();
    if (!showTime) {
      return {
        start: splitWallClock(res.start).ymd,
        end: splitWallClock(res.end).ymd,
      };
    }
    return {
      start: res.start.length === 10 ? `${res.start} 00:00:00` : res.start,
      end: res.end.length === 10 ? `${res.end} 23:59:59` : res.end,
    };
  }
  const now = Date.now();
  const dur = Math.max(0, preset.durationMs ?? 0);
  const startMs = preset.direction === "future" ? now : now - dur;
  const endMs = preset.direction === "future" ? now + dur : now;
  const sStr = formatDateTime(startMs);
  const eStr = formatDateTime(endMs);
  return showTime
    ? { start: sStr, end: eStr }
    : { start: sStr.slice(0, 10), end: eStr.slice(0, 10) };
}

interface CalendarCell {
  ymd: string;
  day: number;
  inMonth: boolean;
}

function buildMonthGrid(year: number, month: number): CalendarCell[] {
  const firstDow = (new Date(Date.UTC(year, month - 1, 1)).getUTCDay() + 6) % 7;
  const daysInMonth = new Date(Date.UTC(year, month, 0)).getUTCDate();
  const prevDate = new Date(Date.UTC(year, month - 1, 0));
  const prevYear = prevDate.getUTCFullYear();
  const prevMonth = prevDate.getUTCMonth() + 1;
  const daysInPrev = prevDate.getUTCDate();
  const nextDate = new Date(Date.UTC(year, month, 1));
  const nextYear = nextDate.getUTCFullYear();
  const nextMonth = nextDate.getUTCMonth() + 1;

  const cells: CalendarCell[] = [];
  for (let i = firstDow - 1; i >= 0; i -= 1) {
    const d = daysInPrev - i;
    cells.push({
      ymd: `${prevYear}-${pad2(prevMonth)}-${pad2(d)}`,
      day: d,
      inMonth: false,
    });
  }
  for (let d = 1; d <= daysInMonth; d += 1) {
    cells.push({
      ymd: `${year}-${pad2(month)}-${pad2(d)}`,
      day: d,
      inMonth: true,
    });
  }
  const trailing = cells.length % 7 === 0 ? 0 : 7 - (cells.length % 7);
  for (let d = 1; d <= trailing; d += 1) {
    cells.push({
      ymd: `${nextYear}-${pad2(nextMonth)}-${pad2(d)}`,
      day: d,
      inMonth: false,
    });
  }
  return cells;
}

const WEEKDAYS_ZH = ["一", "二", "三", "四", "五", "六", "日"];
const WEEKDAYS_EN = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];

interface CalendarMonthViewProps {
  viewYear: number;
  viewMonth: number;
  todayYmd: string;
  minDate?: string;
  previewStart: string;
  previewEnd: string;
  pickingEnd?: boolean;
  onShiftMonth: (delta: number) => void;
  onDayClick: (ymd: string) => void;
  onDayHover?: (ymd: string) => void;
  onGridMouseLeave?: () => void;
}

function CalendarMonthView({
  viewYear,
  viewMonth,
  todayYmd,
  minDate,
  previewStart,
  previewEnd,
  pickingEnd = false,
  onShiftMonth,
  onDayClick,
  onDayHover,
  onGridMouseLeave,
}: CalendarMonthViewProps) {
  const { tx } = useUiTx();
  const weekdays = tx("zh", "en") === "zh" ? WEEKDAYS_ZH : WEEKDAYS_EN;
  const cells = useMemo(
    () => buildMonthGrid(viewYear, viewMonth),
    [viewYear, viewMonth],
  );
  const minDateParts = minDate ? parseYmdParts(minDate) : null;
  const prevMonthDisabled = Boolean(
    minDateParts &&
      (viewYear < minDateParts.y ||
        (viewYear === minDateParts.y && viewMonth <= minDateParts.m)),
  );

  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <button
          type="button"
          disabled={prevMonthDisabled}
          onClick={() => {
            if (!prevMonthDisabled) onShiftMonth(-1);
          }}
          aria-label={tx("上个月", "Previous month")}
          className={cn(
            "inline-flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground transition-colors cursor-pointer",
            prevMonthDisabled && "opacity-35 cursor-not-allowed pointer-events-none",
          )}
        >
          <ChevronLeft className="h-4 w-4" />
        </button>
        <div className="text-xs font-semibold font-mono-tech tabular-nums text-foreground select-none">
          {viewYear}-{pad2(viewMonth)}
        </div>
        <button
          type="button"
          onClick={() => onShiftMonth(1)}
          aria-label={tx("下个月", "Next month")}
          className="inline-flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground transition-colors cursor-pointer"
        >
          <ChevronRight className="h-4 w-4" />
        </button>
      </div>

      <div className="grid grid-cols-7 text-center text-[11px] font-medium text-muted-foreground select-none">
        {weekdays.map((wd) => (
          <div key={wd} className="h-6 flex items-center justify-center">
            {wd}
          </div>
        ))}
      </div>

      <div className="grid grid-cols-7 gap-y-0.5" onMouseLeave={onGridMouseLeave}>
        {cells.map((cell) => {
          const isDisabled = Boolean(minDate && cell.ymd < minDate);
          const isStart = Boolean(previewStart && cell.ymd === previewStart);
          const isEnd = Boolean(previewEnd && cell.ymd === previewEnd);
          const inRange = Boolean(
            previewStart &&
              previewEnd &&
              cell.ymd > previewStart &&
              cell.ymd < previewEnd,
          );
          const isToday = cell.ymd === todayYmd;
          return (
            <button
              key={cell.ymd}
              type="button"
              disabled={isDisabled}
              onClick={() => {
                if (!isDisabled) onDayClick(cell.ymd);
              }}
              onMouseEnter={() => {
                if (!isDisabled && pickingEnd && onDayHover) onDayHover(cell.ymd);
              }}
              className={cn(
                "h-7 text-xs font-mono-tech tabular-nums transition-colors cursor-pointer flex items-center justify-center",
                isDisabled && "opacity-35 cursor-not-allowed pointer-events-none",
                !cell.inMonth && "text-muted-foreground/45",
                cell.inMonth &&
                  !isDisabled &&
                  !isStart &&
                  !isEnd &&
                  !inRange &&
                  "text-foreground hover:bg-hover-bg rounded-md",
                inRange && "bg-primary-soft text-primary",
                (isStart || isEnd) &&
                  "bg-primary text-primary-foreground font-semibold",
                isStart && isEnd && "rounded-md",
                isStart && !isEnd && "rounded-l-md",
                isEnd && !isStart && "rounded-r-md",
                isToday &&
                  !isStart &&
                  !isEnd &&
                  "ring-1 ring-inset ring-primary/50 rounded-md font-semibold text-primary",
              )}
            >
              {cell.day}
            </button>
          );
        })}
      </div>
    </div>
  );
}

export function DateRangePicker({
  value,
  onChange,
  presets,
  presetTitle,
  activePresetKey = null,
  onPresetSelect,
  displayLabel,
  showTime = true,
  minDate,
  placeholder,
  clearable = true,
  disabled = false,
  align = "left",
  className,
  testId,
}: DateRangePickerProps) {
  const { tx } = useUiTx();
  const [open, setOpen] = useState(false);

  const todayYmd = formatDisplayDateYmd();
  const todayParts = parseYmdParts(todayYmd) ?? { y: 2026, m: 1, d: 1 };

  const [viewYear, setViewYear] = useState(todayParts.y);
  const [viewMonth, setViewMonth] = useState(todayParts.m);
  const [startYmd, setStartYmd] = useState("");
  const [endYmd, setEndYmd] = useState("");
  const [startTime, setStartTime] = useState("00:00");
  const [endTime, setEndTime] = useState("23:59");
  const [pickingEnd, setPickingEnd] = useState(false);
  const [hoverYmd, setHoverYmd] = useState("");

  useEffect(() => {
    if (!open) return;
    const s = splitWallClock(value.start);
    const e = splitWallClock(value.end);
    setStartYmd(s.ymd);
    setEndYmd(e.ymd);
    setStartTime(s.time || "00:00");
    setEndTime(e.time || "23:59");
    setPickingEnd(false);
    setHoverYmd("");
    const anchor = parseYmdParts(s.ymd || e.ymd || todayYmd);
    if (anchor) {
      setViewYear(anchor.y);
      setViewMonth(anchor.m);
    }
  }, [open, value.start, value.end, todayYmd]);

  const effectivePresets = useMemo<readonly DateRangePreset[]>(() => {
    if (presets) return presets;
    if (!showTime) {
      return [
        { key: "7d", label: tx("近 7 天", "7d"), durationMs: 7 * 86_400_000 },
        { key: "30d", label: tx("近 30 天", "30d"), durationMs: 30 * 86_400_000 },
        { key: "thisMonth", label: tx("本月", "This month"), resolve: () => resolveMonthRange(0) },
        { key: "lastMonth", label: tx("上月", "Last month"), resolve: () => resolveMonthRange(-1) },
      ];
    }
    return [
      { key: "1h", label: tx("近 1 小时", "1h"), durationMs: 3_600_000 },
      { key: "24h", label: tx("近 24 小时", "24h"), durationMs: 86_400_000 },
      { key: "7d", label: tx("近 7 天", "7d"), durationMs: 7 * 86_400_000 },
      { key: "30d", label: tx("近 30 天", "30d"), durationMs: 30 * 86_400_000 },
    ];
  }, [presets, showTime, tx]);

  const summary = displayLabel || formatTriggerRange(value, showTime);
  const hasValue = Boolean(displayLabel || value.start || value.end);

  const shiftMonth = (delta: number) => {
    const next = new Date(Date.UTC(viewYear, viewMonth - 1 + delta, 1));
    setViewYear(next.getUTCFullYear());
    setViewMonth(next.getUTCMonth() + 1);
  };

  const handleDayClick = (ymd: string) => {
    if (minDate && ymd < minDate) return;
    if (!pickingEnd || !startYmd) {
      setStartYmd(ymd);
      setEndYmd(ymd);
      setPickingEnd(true);
      return;
    }
    if (ymd < startYmd) {
      setEndYmd(startYmd);
      setStartYmd(ymd);
    } else {
      setEndYmd(ymd);
    }
    setPickingEnd(false);
  };

  const handlePresetClick = (preset: DateRangePreset) => {
    if (onPresetSelect) {
      onPresetSelect(preset);
      setOpen(false);
      return;
    }
    onChange(resolveDateRangePreset(preset, showTime));
    setOpen(false);
  };

  const handleApply = () => {
    let effStartYmd = startYmd || todayYmd;
    let effEndYmd = endYmd || effStartYmd;
    if (minDate && effStartYmd < minDate) effStartYmd = minDate;
    if (minDate && effEndYmd < minDate) effEndYmd = minDate;
    if (!showTime) {
      if (effStartYmd > effEndYmd) {
        onChange({ start: effEndYmd, end: effStartYmd });
      } else {
        onChange({ start: effStartYmd, end: effEndYmd });
      }
      setOpen(false);
      return;
    }
    const nextStart = `${effStartYmd} ${toFullTime(startTime, "00:00", "00")}`;
    const nextEnd = `${effEndYmd} ${toFullTime(endTime, "23:59", "59")}`;
    const sMs = parseDisplayWallClockMs(nextStart);
    const eMs = parseDisplayWallClockMs(nextEnd);
    if (Number.isFinite(sMs) && Number.isFinite(eMs) && sMs > eMs) {
      onChange({ start: nextEnd, end: nextStart });
    } else {
      onChange({ start: nextStart, end: nextEnd });
    }
    setOpen(false);
  };

  const handleClear = (e?: React.MouseEvent) => {
    e?.stopPropagation();
    onChange({ start: "", end: "" });
    setStartYmd("");
    setEndYmd("");
    setPickingEnd(false);
    setOpen(false);
  };

  const previewStart =
    pickingEnd && startYmd && hoverYmd
      ? hoverYmd < startYmd
        ? hoverYmd
        : startYmd
      : startYmd;
  const previewEnd =
    pickingEnd && startYmd && hoverYmd
      ? hoverYmd < startYmd
        ? startYmd
        : hoverYmd
      : endYmd;

  return (
    <Popover
      open={open}
      onOpenChange={(nextOpen) => {
        if (!disabled) setOpen(nextOpen);
      }}
      align={align}
      className={className}
      contentClassName="w-[316px] p-3 space-y-2.5"
      contentTestId={testId ? `${testId}-popover` : undefined}
      trigger={
        <button
          type="button"
          disabled={disabled}
          data-testid={testId}
          onClick={() => {
            if (!disabled) setOpen((v) => !v);
          }}
          className={cn(
            "inline-flex h-8 w-full items-center justify-between gap-1.5 rounded-md border border-border bg-card px-2.5 text-xs text-foreground select-none transition-[background-color,border-color,color,box-shadow] duration-150 hover:bg-hover-bg hover:border-border-hover enabled:active:bg-active-bg focus:outline-none focus:ring-2 focus:ring-primary/35 disabled:opacity-50 disabled:pointer-events-none cursor-pointer whitespace-nowrap",
            hasValue && "border-primary/45 bg-primary-soft/40 text-primary",
            open && "ring-2 ring-primary/35 border-primary",
          )}
        >
          <span className="inline-flex items-center gap-1.5 min-w-0 truncate">
            <Calendar className="h-3.5 w-3.5 shrink-0 opacity-75" />
            {summary ? (
              <span className="font-mono-tech tabular-nums truncate">
                {summary}
              </span>
            ) : (
              <span className="text-muted-foreground truncate">
                {placeholder ?? tx("时间范围", "Date range")}
              </span>
            )}
          </span>
          {clearable && hasValue && !disabled && (
            <span
              role="button"
              tabIndex={-1}
              aria-label={tx("清空", "Clear")}
              onClick={handleClear}
              className="inline-flex h-4 w-4 items-center justify-center rounded text-muted-foreground hover:text-foreground hover:bg-active-bg shrink-0"
            >
              <X className="h-3 w-3" />
            </span>
          )}
        </button>
      }
    >
      {effectivePresets.length > 0 && (
        <div className="space-y-1.5 pb-2.5 border-b border-border-subtle/70">
          {presetTitle && (
            <div className="text-[11px] font-medium text-muted-foreground">
              {presetTitle}
            </div>
          )}
          <div className="flex flex-wrap gap-1">
            {effectivePresets.map((preset) => {
              const isActive = activePresetKey === preset.key;
              return (
                <button
                  key={preset.key}
                  type="button"
                  onClick={() => handlePresetClick(preset)}
                  className={cn(
                    "inline-flex h-6 items-center rounded-md px-2 text-[11px] font-mono-tech tabular-nums transition-colors cursor-pointer whitespace-nowrap",
                    isActive
                      ? "bg-primary-soft text-primary font-semibold"
                      : "bg-muted/60 text-muted-foreground hover:bg-hover-bg hover:text-foreground",
                  )}
                >
                  {preset.label}
                </button>
              );
            })}
          </div>
        </div>
      )}

      <CalendarMonthView
        viewYear={viewYear}
        viewMonth={viewMonth}
        todayYmd={todayYmd}
        minDate={minDate}
        previewStart={previewStart}
        previewEnd={previewEnd}
        pickingEnd={pickingEnd}
        onShiftMonth={shiftMonth}
        onDayClick={handleDayClick}
        onDayHover={setHoverYmd}
        onGridMouseLeave={() => setHoverYmd("")}
      />

      {showTime ? (
        <div className="grid grid-cols-2 gap-2 border-t border-border-subtle/70 pt-2.5">
          <div className="space-y-1">
            <div className="flex items-center justify-between text-[11px] text-muted-foreground">
              <span>{tx("开始", "Start")}</span>
              <span className="font-mono-tech tabular-nums">
                {startYmd || todayYmd}
              </span>
            </div>
            <div className="flex h-7 items-center gap-1.5 rounded-md border border-input bg-card px-2 focus-within:border-primary focus-within:ring-2 focus-within:ring-primary/25">
              <Clock className="h-3 w-3 shrink-0 text-muted-foreground" />
              <input
                type="text"
                inputMode="numeric"
                value={startTime}
                onChange={(e) => setStartTime(e.target.value)}
                onBlur={() =>
                  setStartTime((v) => normalizeTimeDisplay(v, "00:00"))
                }
                placeholder="00:00"
                aria-label={tx("开始时间", "Start time")}
                className="w-full bg-transparent text-xs font-mono-tech tabular-nums text-foreground outline-none"
              />
            </div>
          </div>
          <div className="space-y-1">
            <div className="flex items-center justify-between text-[11px] text-muted-foreground">
              <span>{tx("结束", "End")}</span>
              <span className="font-mono-tech tabular-nums">
                {endYmd || startYmd || todayYmd}
              </span>
            </div>
            <div className="flex h-7 items-center gap-1.5 rounded-md border border-input bg-card px-2 focus-within:border-primary focus-within:ring-2 focus-within:ring-primary/25">
              <Clock className="h-3 w-3 shrink-0 text-muted-foreground" />
              <input
                type="text"
                inputMode="numeric"
                value={endTime}
                onChange={(e) => setEndTime(e.target.value)}
                onBlur={() =>
                  setEndTime((v) => normalizeTimeDisplay(v, "23:59"))
                }
                placeholder="23:59"
                aria-label={tx("结束时间", "End time")}
                className="w-full bg-transparent text-xs font-mono-tech tabular-nums text-foreground outline-none"
              />
            </div>
          </div>
        </div>
      ) : (
        <div className="grid grid-cols-2 gap-2 border-t border-border-subtle/70 pt-2.5 text-[11px]">
          <div className="flex h-7 items-center justify-between rounded-md border border-border-subtle bg-muted/25 px-2.5">
            <span className="text-muted-foreground">{tx("开始", "Start")}</span>
            <span className="font-mono-tech tabular-nums text-foreground">
              {startYmd || todayYmd}
            </span>
          </div>
          <div className="flex h-7 items-center justify-between rounded-md border border-border-subtle bg-muted/25 px-2.5">
            <span className="text-muted-foreground">{tx("结束", "End")}</span>
            <span className="font-mono-tech tabular-nums text-foreground">
              {endYmd || startYmd || todayYmd}
            </span>
          </div>
        </div>
      )}

      <div className="flex items-center justify-between gap-2 border-t border-border-subtle/70 pt-2">
        {clearable && hasValue ? (
          <button
            type="button"
            onClick={handleClear}
            className="text-xs text-muted-foreground hover:text-foreground transition-colors cursor-pointer"
          >
            {tx("清空", "Clear")}
          </button>
        ) : (
          <span />
        )}
        <Button type="button" variant="primary" size="sm" onClick={handleApply}>
          {tx("应用", "Apply")}
        </Button>
      </div>
    </Popover>
  );
}

export function DatePicker({
  value,
  onChange,
  showTime = false,
  placeholder,
  clearable = true,
  disabled = false,
  align = "left",
  className,
  id,
  testId,
}: DatePickerProps) {
  const { tx } = useUiTx();
  const [open, setOpen] = useState(false);

  const todayYmd = formatDisplayDateYmd();
  const todayParts = parseYmdParts(todayYmd) ?? { y: 2026, m: 1, d: 1 };

  const [viewYear, setViewYear] = useState(todayParts.y);
  const [viewMonth, setViewMonth] = useState(todayParts.m);
  const [selectedYmd, setSelectedYmd] = useState("");
  const [selectedTime, setSelectedTime] = useState("00:00");

  useEffect(() => {
    if (!open) return;
    const parsed = splitWallClock(value);
    setSelectedYmd(parsed.ymd || todayYmd);
    setSelectedTime(parsed.time || "00:00");
    const anchor = parseYmdParts(parsed.ymd || todayYmd);
    if (anchor) {
      setViewYear(anchor.y);
      setViewMonth(anchor.m);
    }
  }, [open, value, todayYmd]);

  const summary = formatTriggerSingle(value, showTime);
  const hasValue = Boolean(value.trim());

  const shiftMonth = (delta: number) => {
    const next = new Date(Date.UTC(viewYear, viewMonth - 1 + delta, 1));
    setViewYear(next.getUTCFullYear());
    setViewMonth(next.getUTCMonth() + 1);
  };

  const handleDayClick = (ymd: string) => {
    setSelectedYmd(ymd);
  };

  const handleSelectNowOrToday = () => {
    const full = formatDateTime(Date.now());
    const ymd = full.slice(0, 10);
    onChange(showTime ? full : ymd);
    setOpen(false);
  };

  const handleApply = () => {
    const effYmd = selectedYmd || todayYmd;
    if (!showTime) {
      onChange(effYmd);
      setOpen(false);
      return;
    }
    onChange(`${effYmd} ${toFullTime(selectedTime, "00:00", "00")}`);
    setOpen(false);
  };

  const handleClear = (e?: React.MouseEvent) => {
    e?.stopPropagation();
    onChange("");
    setSelectedYmd("");
    setOpen(false);
  };

  return (
    <Popover
      open={open}
      onOpenChange={(nextOpen) => {
        if (!disabled) setOpen(nextOpen);
      }}
      align={align}
      className={className}
      contentClassName="w-[316px] p-3 space-y-2.5"
      contentTestId={testId ? `${testId}-popover` : undefined}
      trigger={
        <button
          id={id}
          type="button"
          disabled={disabled}
          data-testid={testId}
          onClick={() => {
            if (!disabled) setOpen((v) => !v);
          }}
          className={cn(
            "inline-flex h-8 w-full items-center justify-between gap-1.5 rounded-md border border-border bg-card px-2.5 text-xs text-foreground select-none transition-[background-color,border-color,color,box-shadow] duration-150 hover:bg-hover-bg hover:border-border-hover enabled:active:bg-active-bg focus:outline-none focus:ring-2 focus:ring-primary/35 disabled:opacity-50 disabled:pointer-events-none cursor-pointer whitespace-nowrap",
            hasValue && "border-primary/45 bg-primary-soft/40 text-primary",
            open && "ring-2 ring-primary/35 border-primary",
          )}
        >
          <span className="inline-flex items-center gap-1.5 min-w-0 truncate">
            <Calendar className="h-3.5 w-3.5 shrink-0 opacity-75" />
            {summary ? (
              <span className="font-mono-tech tabular-nums truncate">
                {summary}
              </span>
            ) : (
              <span className="text-muted-foreground truncate">
                {placeholder ?? tx("选择日期", "Select date")}
              </span>
            )}
          </span>
          {clearable && hasValue && !disabled && (
            <span
              role="button"
              tabIndex={-1}
              aria-label={tx("清空", "Clear")}
              onClick={handleClear}
              className="inline-flex h-4 w-4 items-center justify-center rounded text-muted-foreground hover:text-foreground hover:bg-active-bg shrink-0"
            >
              <X className="h-3 w-3" />
            </span>
          )}
        </button>
      }
    >
      <CalendarMonthView
        viewYear={viewYear}
        viewMonth={viewMonth}
        todayYmd={todayYmd}
        previewStart={selectedYmd}
        previewEnd={selectedYmd}
        onShiftMonth={shiftMonth}
        onDayClick={handleDayClick}
      />

      {showTime ? (
        <div className="space-y-1 border-t border-border-subtle/70 pt-2.5">
          <div className="flex items-center justify-between text-[11px] text-muted-foreground">
            <span>{tx("日期时间", "Date & time")}</span>
            <span className="font-mono-tech tabular-nums">
              {selectedYmd || todayYmd}
            </span>
          </div>
          <div className="flex h-7 items-center gap-1.5 rounded-md border border-input bg-card px-2 focus-within:border-primary focus-within:ring-2 focus-within:ring-primary/25">
            <Clock className="h-3 w-3 shrink-0 text-muted-foreground" />
            <input
              type="text"
              inputMode="numeric"
              value={selectedTime}
              onChange={(e) => setSelectedTime(e.target.value)}
              onBlur={() =>
                setSelectedTime((v) => normalizeTimeDisplay(v, "00:00"))
              }
              placeholder="00:00"
              aria-label={tx("时间", "Time")}
              className="w-full bg-transparent text-xs font-mono-tech tabular-nums text-foreground outline-none"
            />
          </div>
        </div>
      ) : (
        <div className="flex h-7 items-center justify-between rounded-md border border-border-subtle bg-muted/25 px-2.5 text-[11px]">
          <span className="text-muted-foreground">
            {tx("所选日期", "Selected")}
          </span>
          <span className="font-mono-tech tabular-nums text-foreground">
            {selectedYmd || todayYmd}
          </span>
        </div>
      )}

      <div className="flex items-center justify-between gap-2 border-t border-border-subtle/70 pt-2">
        <button
          type="button"
          onClick={handleSelectNowOrToday}
          className="text-xs font-medium text-primary hover:underline cursor-pointer"
        >
          {showTime ? tx("此刻", "Now") : tx("今天", "Today")}
        </button>
        <Button type="button" variant="primary" size="sm" onClick={handleApply}>
          {tx("应用", "Apply")}
        </Button>
      </div>
    </Popover>
  );
}
