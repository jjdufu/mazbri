import React from "react";

export type TableSortOrder = "asc" | "desc";

export interface TableSortState {
  readonly id: string;
  readonly order: TableSortOrder;
}

export interface DataTableLiveContextValue {
  readonly data: readonly Record<string, unknown>[];
  readonly columnIds: readonly string[];
}

export const DataTableLiveContext =
  React.createContext<DataTableLiveContextValue | null>(null);

const collator = new Intl.Collator("zh-CN", {
  numeric: true,
  sensitivity: "base",
});

const EMPTY_STRINGS = new Set(["", "—", "-", "--", "N/A"]);

const UNIT_MULTIPLIERS: Record<string, number> = {
  ns: 1e-6,
  us: 1e-3,
  "µs": 1e-3,
  "μs": 1e-3,
  ms: 1,
  s: 1000,
  sec: 1000,
  秒: 1000,
  b: 1,
  kb: 1024,
  mb: 1024 ** 2,
  gb: 1024 ** 3,
  tb: 1024 ** 4,
};

const NUMERIC_WITH_UNIT_RE =
  /^([+-]?\d+(?:\.\d+)?)\s*(ns|us|µs|μs|ms|sec|s|秒|tb|gb|mb|kb|b|%|元|天|次|条|qps|cores|mcpu)?$/i;

const DATE_PREFIX_RE = /^\d{4}-\d{2}-\d{2}(?:[ T]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?)?/;

export function isSortableEmpty(val: unknown): boolean {
  if (val === null || val === undefined) return true;
  if (typeof val === "number") return Number.isNaN(val);
  if (typeof val === "string") {
    return EMPTY_STRINGS.has(val.trim());
  }
  return false;
}

export function parseSortableNumeric(val: unknown): number | null {
  if (typeof val === "number") {
    return Number.isFinite(val) ? val : null;
  }
  if (typeof val === "boolean") {
    return val ? 1 : 0;
  }
  if (typeof val !== "string") return null;

  const trimmed = val.trim();
  if (!trimmed || EMPTY_STRINGS.has(trimmed)) return null;

  if (trimmed === "∞" || trimmed === "+∞") return Number.POSITIVE_INFINITY;

  if (DATE_PREFIX_RE.test(trimmed)) {
    const normalized = trimmed.includes("T")
      ? trimmed
      : trimmed.replace(" ", "T");
    const ts = Date.parse(normalized);
    if (Number.isFinite(ts)) return ts;
  }

  // Strip currency prefix / hash rank prefix and thousands commas
  const cleaned = trimmed
    .replace(/^[¥$#]\s*/, "")
    .replace(/,/g, "");

  const m = NUMERIC_WITH_UNIT_RE.exec(cleaned);
  if (!m) return null;
  const num = Number(m[1]);
  if (!Number.isFinite(num)) return null;
  const unit = (m[2] ?? "").toLowerCase();
  const mult = UNIT_MULTIPLIERS[unit] ?? 1;
  return num * mult;
}

export function compareSortableValues(
  a: unknown,
  b: unknown,
  order: TableSortOrder,
): number {
  const aEmpty = isSortableEmpty(a);
  const bEmpty = isSortableEmpty(b);
  if (aEmpty && bEmpty) return 0;
  // Always sink empty / placeholder values to the bottom
  if (aEmpty) return 1;
  if (bEmpty) return -1;

  const dir = order === "asc" ? 1 : -1;
  const aNum = parseSortableNumeric(a);
  const bNum = parseSortableNumeric(b);
  if (aNum !== null && bNum !== null) {
    if (aNum === bNum) return 0;
    return aNum < bNum ? -1 * dir : 1 * dir;
  }

  const cmp = collator.compare(String(a).trim(), String(b).trim());
  return cmp * dir;
}

export function nextSortState(
  current: TableSortState | null,
  clickedId: string,
): TableSortState | null {
  if (!current || current.id !== clickedId) {
    return { id: clickedId, order: "asc" };
  }
  if (current.order === "asc") {
    return { id: clickedId, order: "desc" };
  }
  return null;
}
