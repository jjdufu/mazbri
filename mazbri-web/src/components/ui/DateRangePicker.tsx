import React, { useEffect, useMemo, useState } from "react";
import { Calendar, ChevronLeft, ChevronRight, Clock, X } from "lucide-react";
import {
  formatDateTime,
  formatDisplayDateYmd,
  parseDisplayWallClockMs,
} from "@/utils/format";
import { cn } from "./cn";
import { ActionChip, Button, Popover } from "./primitives";
import { useUiTx } from "./tx";

export interface DateRangeValue {
  start: string;
  end: string;
}

export interface DateRangePreset {
  readonly key: string;
  readonly label: string;
  readonly durationMs: number;
}

export interface DateRangePickerProps {
  value: DateRangeValue;
  onChange: (next: DateRangeValue) => void;
  presets?: readonly DateRangePreset[];
  /** Optional top preset chip row; defaults to false to match the unified compact calendar layout. */
  showPresets?: boolean;
  /** Show HH:mm time inputs and emit full wall-clock timestamps; when false, emits YYYY-MM-DD dates. */
  showTime?: boolean;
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

type FooterQuickKey = "now" | "1m" | "5m" | "10m" | "7d";

const FOOTER_QUICK_OPTIONS: ReadonlyArray<{
  readonly key: FooterQuickKey;
  readonly label: string;
  readonly durationMs: number;
}> = [
  { key: "now", label: "now", durationMs: 0 },
  { key: "1m", label: "1m", durationMs: 60_000 },
  { key: "5m", label: "5m", durationMs: 5 * 60_000 },
  { key: "10m", label: "10m", durationMs: 10 * 60_000 },
  { key: "7d", label: "7d", durationMs: 7 * 86_400_000 },
];

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

function parseYmdParts(ymd: string): { y: number; m: number; d: number } | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(ymd.trim());
  if (!m) return null;
  return { y: Number(m[1]), m: Number(m[2]), d: Number(m[3]) };
}

function splitWallClock(raw: string): { ymd: string; hm: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ymd: "", hm: "" };
  if (/^\d{4}-\d{2}-\d{2}$/.test(trimmed)) {
    return { ymd: trimmed, hm: "" };
  }
  const ms = parseDisplayWallClockMs(trimmed);
  if (!Number.isFinite(ms)) return { ymd: trimmed.slice(0, 10), hm: "" };
  const formatted = formatDateTime(ms); // YYYY-MM-DD HH:mm:ss (Asia/Shanghai)
  return { ymd: formatted.slice(0, 10), hm: formatted.slice(11, 16) };
}

function normalizeHm(raw: string, fallback: string): string {
  const cleaned = raw.trim();
  const match = /^(\d{1,2}):(\d{1,2})$/.exec(cleaned);
  if (!match) return fallback;
  const hh = Math.min(23, Math.max(0, Number(match[1])));
  const mm = Math.min(59, Math.max(0, Number(match[2])));
  return `${pad2(hh)}:${pad2(mm)}`;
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
  const startMs = parseDisplayWallClockMs(val.start);
  const endMs = parseDisplayWallClockMs(val.end);
  const startText = Number.isFinite(startMs)
    ? formatDateTime(startMs).slice(5, 16)
    : "";
  const endText = Number.isFinite(endMs)
    ? formatDateTime(endMs).slice(5, 16)
    : "";
  if (startText && endText) return `${startText} ~ ${endText}`;
  if (startText) return `${startText} ~`;
  if (endText) return `~ ${endText}`;
  return "";
}

function formatTriggerSingle(val: string, showTime: boolean): string {
  const trimmed = val.trim();
  if (!trimmed) return "";
  if (!showTime) {
    return splitWallClock(trimmed).ymd;
  }
  const ms = parseDisplayWallClockMs(trimmed);
  return Number.isFinite(ms) ? formatDateTime(ms).slice(0, 16) : trimmed;
}

interface CalendarCell {
  ymd: string;
  day: number;
  inMonth: boolean;
}

function buildMonthGrid(year: number, month1: number): CalendarCell[] {
  const firstDay = new Date(Date.UTC(year, month1 - 1, 1));
  // Monday-first offset: Mon=0 .. Sun=6
  const startOffset = (firstDay.getUTCDay() + 6) % 7;
  const daysInMonth = new Date(Date.UTC(year, month1, 0)).getUTCDate();
  const prevMonthDays = new Date(Date.UTC(year, month1 - 1, 0)).getUTCDate();

  const cells: CalendarCell[] = [];
  for (let i = startOffset - 1; i >= 0; i--) {
    const d = prevMonthDays - i;
    const prevDate = new Date(Date.UTC(year, month1 - 2, d));
    cells.push({
      ymd: `${prevDate.getUTCFullYear()}-${pad2(prevDate.getUTCMonth() + 1)}-${pad2(d)}`,
      day: d,
      inMonth: false,
    });
  }
  for (let d = 1; d <= daysInMonth; d++) {
    cells.push({
      ymd: `${year}-${pad2(month1)}-${pad2(d)}`,
      day: d,
      inMonth: true,
    });
  }
  let nextDay = 1;
  while (cells.length < 42) {
    const nextDate = new Date(Date.UTC(year, month1, nextDay));
    cells.push({
      ymd: `${nextDate.getUTCFullYear()}-${pad2(nextDate.getUTCMonth() + 1)}-${pad2(nextDay)}`,
      day: nextDay,
      inMonth: false,
    });
    nextDay++;
  }
  return cells;
}

interface CalendarMonthViewProps {
  viewYear: number;
  viewMonth: number;
  todayYmd: string;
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
  previewStart,
  previewEnd,
  pickingEnd = false,
  onShiftMonth,
  onDayClick,
  onDayHover,
  onGridMouseLeave,
}: CalendarMonthViewProps) {
  const { tx } = useUiTx();
  const cells = useMemo(
    () => buildMonthGrid(viewYear, viewMonth),
    [viewYear, viewMonth],
  );
  const weekdays = useMemo(
    () => tx("一,二,三,四,五,六,日", "Mo,Tu,We,Th,Fr,Sa,Su").split(","),
    [tx],
  );

  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between">
        <button
          type="button"
          onClick={() => onShiftMonth(-1)}
          aria-label={tx("上个月", "Previous month")}
          className="inline-flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer transition-colors"
        >
          <ChevronLeft className="h-4 w-4" />
        </button>
        <span className="text-xs font-semibold font-mono-tech text-foreground tabular-nums">
          {viewYear}-{pad2(viewMonth)}
        </span>
        <button
          type="button"
          onClick={() => onShiftMonth(1)}
          aria-label={tx("下个月", "Next month")}
          className="inline-flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:bg-hover-bg hover:text-foreground cursor-pointer transition-colors"
        >
          <ChevronRight className="h-4 w-4" />
        </button>
      </div>

      <div className="grid grid-cols-7 text-center">
        {weekdays.map((wd) => (
          <span
            key={wd}
            className="py-1 text-[11px] font-medium text-muted-foreground select-none"
          >
            {wd}
          </span>
        ))}
      </div>

      <div
        className="grid grid-cols-7 gap-y-0.5 text-center"
        onMouseLeave={onGridMouseLeave}
      >
        {cells.map((cell) => {
          const isStart = Boolean(previewStart && cell.ymd === previewStart);
          const isEnd = Boolean(previewEnd && cell.ymd === previewEnd);
          const isInRange = Boolean(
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
              onClick={() => onDayClick(cell.ymd)}
              onMouseEnter={() => {
                if (pickingEnd && onDayHover) onDayHover(cell.ymd);
              }}
              className={cn(
                "h-7 w-full text-xs font-mono-tech tabular-nums transition-colors cursor-pointer",
                !cell.inMonth && !isStart && !isEnd && "text-muted-foreground/45",
                cell.inMonth &&
                  !isStart &&
                  !isEnd &&
                  !isInRange &&
                  "text-foreground hover:bg-hover-bg rounded-md",
                isInRange && "bg-primary-soft text-primary",
                (isStart || isEnd) &&
                  "bg-primary text-primary-foreground font-semibold rounded-md",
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

interface CalendarShortcutFooterProps {
  activeQuick: FooterQuickKey | null;
  includeNow?: boolean;
  onSelectQuick: (key: FooterQuickKey, durationMs: number) => void;
  onApply: () => void;
}

function CalendarShortcutFooter({
  activeQuick,
  includeNow = true,
  onSelectQuick,
  onApply,
}: CalendarShortcutFooterProps) {
  const { tx } = useUiTx();
  const options = includeNow
    ? FOOTER_QUICK_OPTIONS
    : FOOTER_QUICK_OPTIONS.filter((opt) => opt.key !== "now");
  return (
    <div className="flex items-center justify-between gap-2 border-t border-border pt-2.5">
      <div
        role="group"
        aria-label={tx("快捷时间", "Quick shortcuts")}
        className="inline-flex items-center gap-0.5 text-[11px] font-mono-tech tabular-nums select-none"
      >
        {options.map((opt, idx) => {
          const isActive = activeQuick === opt.key;
          return (
            <React.Fragment key={opt.key}>
              {idx > 0 && (
                <span className="text-border-subtle px-0.5" aria-hidden="true">
                  |
                </span>
              )}
              <button
                type="button"
                onClick={() => onSelectQuick(opt.key, opt.durationMs)}
                className={cn(
                  "rounded px-1.5 py-0.5 transition-colors cursor-pointer",
                  isActive
                    ? "bg-primary-soft text-primary font-semibold"
                    : "text-muted-foreground hover:bg-hover-bg hover:text-foreground",
                )}
              >
                {opt.label}
              </button>
            </React.Fragment>
          );
        })}
      </div>

      <Button
        type="button"
        variant="primary"
        size="sm"
        onClick={onApply}
      >
        {tx("应用", "Apply")}
      </Button>
    </div>
  );
}

export function DateRangePicker({
  value,
  onChange,
  presets,
  showPresets = false,
  showTime = true,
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
  const [startHm, setStartHm] = useState("00:00");
  const [endHm, setEndHm] = useState("23:59");
  const [pickingEnd, setPickingEnd] = useState(false);
  const [hoverYmd, setHoverYmd] = useState("");
  const [activeQuick, setActiveQuick] = useState<FooterQuickKey | null>(null);
  const [exactQuickRange, setExactQuickRange] =
    useState<DateRangeValue | null>(null);

  useEffect(() => {
    if (!open) return;
    const s = splitWallClock(value.start);
    const e = splitWallClock(value.end);
    setStartYmd(s.ymd);
    setEndYmd(e.ymd);
    setStartHm(s.hm || "00:00");
    setEndHm(e.hm || "23:59");
    setPickingEnd(false);
    setHoverYmd("");
    setActiveQuick(null);
    setExactQuickRange(null);
    const anchor = parseYmdParts(e.ymd || s.ymd || todayYmd);
    if (anchor) {
      setViewYear(anchor.y);
      setViewMonth(anchor.m);
    }
  }, [open, value.start, value.end, todayYmd]);

  const effectivePresets = useMemo<readonly DateRangePreset[]>(
    () =>
      presets ?? [
        {
          key: "15m",
          label: tx("近 15 分钟", "Last 15m"),
          durationMs: 15 * 60_000,
        },
        { key: "1h", label: tx("近 1 小时", "Last 1h"), durationMs: 3_600_000 },
        {
          key: "6h",
          label: tx("近 6 小时", "Last 6h"),
          durationMs: 6 * 3_600_000,
        },
        {
          key: "24h",
          label: tx("近 24 小时", "Last 24h"),
          durationMs: 86_400_000,
        },
      ],
    [presets, tx],
  );

  const summary = formatTriggerRange(value, showTime);
  const hasValue = Boolean(value.start || value.end);

  const shiftMonth = (delta: number) => {
    const next = new Date(Date.UTC(viewYear, viewMonth - 1 + delta, 1));
    setViewYear(next.getUTCFullYear());
    setViewMonth(next.getUTCMonth() + 1);
  };

  const handleDayClick = (ymd: string) => {
    setActiveQuick(null);
    setExactQuickRange(null);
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

  const applyPreset = (durationMs: number) => {
    const now = Date.now();
    const startMs = now - durationMs;
    const sStr = formatDateTime(startMs);
    const eStr = formatDateTime(now);
    onChange(
      showTime
        ? { start: sStr, end: eStr }
        : { start: sStr.slice(0, 10), end: eStr.slice(0, 10) },
    );
    setOpen(false);
  };

  const handleSelectQuick = (key: FooterQuickKey, durationMs: number) => {
    const now = Date.now();
    const startMs = now - durationMs;
    const sFull = formatDateTime(startMs);
    const eFull = formatDateTime(now);
    const sYmd = sFull.slice(0, 10);
    const eYmd = eFull.slice(0, 10);
    setStartYmd(sYmd);
    setEndYmd(eYmd);
    setStartHm(sFull.slice(11, 16));
    setEndHm(eFull.slice(11, 16));
    setPickingEnd(false);
    setHoverYmd("");
    setActiveQuick(key);
    setExactQuickRange(
      showTime
        ? { start: sFull, end: eFull }
        : { start: sYmd, end: eYmd },
    );
    const anchor = parseYmdParts(eYmd);
    if (anchor) {
      setViewYear(anchor.y);
      setViewMonth(anchor.m);
    }
  };

  const handleApply = () => {
    if (exactQuickRange) {
      onChange(exactQuickRange);
      setOpen(false);
      return;
    }
    const effStartYmd = startYmd || todayYmd;
    const effEndYmd = endYmd || effStartYmd;
    if (!showTime) {
      if (effStartYmd > effEndYmd) {
        onChange({ start: effEndYmd, end: effStartYmd });
      } else {
        onChange({ start: effStartYmd, end: effEndYmd });
      }
      setOpen(false);
      return;
    }
    const normStartHm = normalizeHm(startHm, "00:00");
    const normEndHm = normalizeHm(endHm, "23:59");
    const nextStart = `${effStartYmd} ${normStartHm}:00`;
    const nextEnd = `${effEndYmd} ${normEndHm}:59`;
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
    setActiveQuick(null);
    setExactQuickRange(null);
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
      contentClassName="w-[316px] p-3 space-y-3"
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
      {showPresets && effectivePresets.length > 0 && (
        <div className="flex flex-wrap gap-1.5 pb-2 border-b border-border">
          {effectivePresets.map((preset) => (
            <ActionChip
              key={preset.key}
              size="xs"
              onClick={() => applyPreset(preset.durationMs)}
            >
              {preset.label}
            </ActionChip>
          ))}
        </div>
      )}

      <CalendarMonthView
        viewYear={viewYear}
        viewMonth={viewMonth}
        todayYmd={todayYmd}
        previewStart={previewStart}
        previewEnd={previewEnd}
        pickingEnd={pickingEnd}
        onShiftMonth={shiftMonth}
        onDayClick={handleDayClick}
        onDayHover={setHoverYmd}
        onGridMouseLeave={() => setHoverYmd("")}
      />

      {/* Start & End display / time inputs */}
      {showTime ? (
        <div className="grid grid-cols-2 gap-2 border-t border-border pt-2.5">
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
                value={startHm}
                onChange={(e) => {
                  setActiveQuick(null);
                  setExactQuickRange(null);
                  setStartHm(e.target.value);
                }}
                onBlur={() => setStartHm((v) => normalizeHm(v, "00:00"))}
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
                value={endHm}
                onChange={(e) => {
                  setActiveQuick(null);
                  setExactQuickRange(null);
                  setEndHm(e.target.value);
                }}
                onBlur={() => setEndHm((v) => normalizeHm(v, "23:59"))}
                placeholder="23:59"
                aria-label={tx("结束时间", "End time")}
                className="w-full bg-transparent text-xs font-mono-tech tabular-nums text-foreground outline-none"
              />
            </div>
          </div>
        </div>
      ) : (
        <div className="grid grid-cols-2 gap-2 border-t border-border pt-2.5 text-[11px]">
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

      <CalendarShortcutFooter
        activeQuick={activeQuick}
        includeNow={false}
        onSelectQuick={handleSelectQuick}
        onApply={handleApply}
      />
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
  const [selectedHm, setSelectedHm] = useState("00:00");
  const [activeQuick, setActiveQuick] = useState<FooterQuickKey | null>(null);
  const [exactQuickValue, setExactQuickValue] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    const parsed = splitWallClock(value);
    setSelectedYmd(parsed.ymd || todayYmd);
    setSelectedHm(parsed.hm || "00:00");
    setActiveQuick(null);
    setExactQuickValue(null);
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
    setActiveQuick(null);
    setExactQuickValue(null);
  };

  const handleSelectQuick = (key: FooterQuickKey, durationMs: number) => {
    const targetMs = key === "now" ? Date.now() : Date.now() - durationMs;
    const full = formatDateTime(targetMs);
    const ymd = full.slice(0, 10);
    setSelectedYmd(ymd);
    setSelectedHm(full.slice(11, 16));
    setActiveQuick(key);
    setExactQuickValue(showTime ? full : ymd);
    const anchor = parseYmdParts(ymd);
    if (anchor) {
      setViewYear(anchor.y);
      setViewMonth(anchor.m);
    }
  };

  const handleApply = () => {
    if (exactQuickValue) {
      onChange(exactQuickValue);
      setOpen(false);
      return;
    }
    const effYmd = selectedYmd || todayYmd;
    if (!showTime) {
      onChange(effYmd);
      setOpen(false);
      return;
    }
    const normHm = normalizeHm(selectedHm, "00:00");
    onChange(`${effYmd} ${normHm}:00`);
    setOpen(false);
  };

  const handleClear = (e?: React.MouseEvent) => {
    e?.stopPropagation();
    onChange("");
    setSelectedYmd("");
    setActiveQuick(null);
    setExactQuickValue(null);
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
      contentClassName="w-[316px] p-3 space-y-3"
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
        <div className="space-y-1 border-t border-border pt-2.5">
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
              value={selectedHm}
              onChange={(e) => {
                setActiveQuick(null);
                setExactQuickValue(null);
                setSelectedHm(e.target.value);
              }}
              onBlur={() => setSelectedHm((v) => normalizeHm(v, "00:00"))}
              placeholder="00:00"
              aria-label={tx("时间", "Time")}
              className="w-full bg-transparent text-xs font-mono-tech tabular-nums text-foreground outline-none"
            />
          </div>
        </div>
      ) : (
        <div className="flex h-7 items-center justify-between rounded-md border border-border-subtle bg-muted/25 px-2.5 text-[11px]">
          <span className="text-muted-foreground">{tx("所选日期", "Selected")}</span>
          <span className="font-mono-tech tabular-nums text-foreground">
            {selectedYmd || todayYmd}
          </span>
        </div>
      )}

      <CalendarShortcutFooter
        activeQuick={activeQuick}
        onSelectQuick={handleSelectQuick}
        onApply={handleApply}
      />
    </Popover>
  );
}
