import type { ListFilter } from "@/types/list-query";

export function encodeFilters(
  filters: ListFilter[] | undefined,
): Record<string, string> {
  if (!filters?.length) return {};
  return { filters: JSON.stringify(filters) };
}

export function buildListQueryParams(options: {
  q?: string;
  filters?: ListFilter[];
  extra?: Record<string, unknown>;
}): Record<string, unknown> {
  const params: Record<string, unknown> = { ...(options.extra ?? {}) };
  const q = options.q?.trim();
  if (q) {
    params.q = q;
  }
  Object.assign(params, encodeFilters(options.filters));
  return params;
}

export function formatFilterChipText(options: {
  fieldLabel: string;
  opLabel: string;
  value: unknown;
  unit?: string;
}): string {
  const { fieldLabel, opLabel, value, unit } = options;
  if (value === undefined || value === null || value === "") {
    return `${fieldLabel} ${opLabel}`;
  }
  if (Array.isArray(value)) {
    const joined = value.map(String).join(" – ");
    return `${fieldLabel} ${opLabel} ${joined}${unit ? ` ${unit}` : ""}`;
  }
  return `${fieldLabel} ${opLabel} ${String(value)}${unit ? ` ${unit}` : ""}`;
}
