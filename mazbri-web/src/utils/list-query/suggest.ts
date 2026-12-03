import type {
  FilterOp,
  ListFilter,
  ResourceFilterCatalog,
} from "@/types/list-query";
import {
  buildAliasMaps,
  matchFieldRefAtStart,
  type AliasMaps,
  type TranslateFn,
} from "@/utils/list-query/field-aliases";
import { catalogFilterableFields, catalogQFields } from "@/utils/list-query/catalog";
import { matchOperatorAtStart } from "@/utils/list-query/parse-clause";


export type SuggestKind = "quick" | "field" | "op" | "enum" | "hint";

export type SuggestApply =
  | { type: "set_draft"; draft: string }
  | { type: "toggle_quick"; quickId: string; filters: ListFilter[] }
  | { type: "noop" };

export interface SuggestItem {
  id: string;
  kind: SuggestKind;
  label: string;
  detail?: string;
  apply: SuggestApply;
}

export interface SuggestOptions {
  catalog: ResourceFilterCatalog;
  t: TranslateFn;
  draftText: string;
  maxFields?: number;
  maxRowValues?: number;
  rows?: readonly Record<string, unknown>[];

  opLabel?: (op: FilterOp) => string;

  opDetail?: (op: FilterOp) => string | undefined;
  maps?: AliasMaps;
}

const DEFAULT_MAX_FIELDS = 48;
const DEFAULT_MAX_ROW_VALUES = 20;
const IGNORED_PLACEHOLDERS = new Set(["", "—", "-", "--", "N/A", "null", "undefined"]);

const FIELD_ROW_KEY_FALLBACKS: Record<string, readonly string[]> = {
  request_id: ["request_id", "serial_no"],
  serial_no: ["serial_no", "request_id"],
  client_ip: ["client_ip", "request_ip"],
  request_ip: ["request_ip", "client_ip"],
  supplier: ["supplier", "supplier_code", "supplier_name"],
  supplier_code: ["supplier_code", "supplier"],
  supplier_name: ["supplier_name", "supplier"],
  channel: ["channel", "channel_code", "channel_name"],
  channel_code: ["channel_code", "channel"],
  channel_name: ["channel_name", "channel"],
  tenant_id: ["tenant_id", "tenant_code"],
  tenant_code: ["tenant_code", "code"],
  tenant_name: ["tenant_name", "name"],
  product_code: ["product_code", "code"],
  product_name: ["product_name", "name"],
  service_name: ["service_name", "service", "root_service"],
  span_name: ["span_name", "root_operation", "operation"],
  actor: ["actor", "username", "operator"],
};

function extractRowCandidatesForField(
  rows: readonly Record<string, unknown>[] | undefined,
  field: string,
  unit: string | undefined,
  limit: number,
): string[] {
  if (!rows || rows.length === 0 || limit <= 0) return [];
  const keys = FIELD_ROW_KEY_FALLBACKS[field] ?? [field];
  const convertUsToMs = unit === "ms" && field.endsWith("_us");
  const seen = new Set<string>();
  const out: string[] = [];

  const pushPrimitive = (raw: unknown) => {
    if (out.length >= limit || raw === null || raw === undefined) return;
    if (typeof raw === "number") {
      if (!Number.isFinite(raw)) return;
      const num = convertUsToMs ? Math.round((raw / 1000) * 100) / 100 : raw;
      const text = String(num);
      if (!seen.has(text)) {
        seen.add(text);
        out.push(text);
      }
      return;
    }
    if (typeof raw === "boolean") {
      const text = raw ? "true" : "false";
      if (!seen.has(text)) {
        seen.add(text);
        out.push(text);
      }
      return;
    }
    if (typeof raw === "string") {
      const text = raw.trim();
      if (!text || text.length > 96 || IGNORED_PLACEHOLDERS.has(text)) return;
      if (!seen.has(text)) {
        seen.add(text);
        out.push(text);
      }
    }
  };

  for (const row of rows) {
    if (out.length >= limit) break;
    if (!row || typeof row !== "object") continue;
    for (const k of keys) {
      const val = row[k];
      if (val === undefined || val === null) continue;
      if (Array.isArray(val)) {
        for (const item of val) pushPrimitive(item);
      } else {
        pushPrimitive(val);
      }
      if (val !== undefined && val !== "") break;
    }
  }
  return out;
}

type Stage = "empty" | "field" | "op" | "value" | "free";

function resolveLabel(t: TranslateFn, key: string, fallback: string): string {
  try {
    const label = t(key);
    return label === key ? fallback : label;
  } catch {
    return fallback;
  }
}


function fieldDisplayName(
  def: { field: string; label_key: string },
  t: TranslateFn,
): string {
  return resolveLabel(t, def.label_key, def.field);
}

function detectStage(
  draft: string,
  maps: AliasMaps,
): {
  stage: Stage;
  field?: string;
  op?: FilterOp;
  fieldEnd?: number;
  opEnd?: number;
} {
  const text = draft;
  const trimmed = text.trim();
  if (!trimmed) return { stage: "empty" };

  const fieldMatch = matchFieldRefAtStart(text, maps);
  if (!fieldMatch) {
    return { stage: "field" };
  }

  const afterField = text.slice(fieldMatch.endIndex);
  if (!afterField.trim()) {
    return {
      stage: "op",
      field: fieldMatch.field,
      fieldEnd: fieldMatch.endIndex,
    };
  }

  const opMatch = matchOperatorAtStart(afterField);
  if (!opMatch) {
    return {
      stage: "op",
      field: fieldMatch.field,
      fieldEnd: fieldMatch.endIndex,
    };
  }

  if (opMatch.op === "is_null" || opMatch.op === "is_not_null") {
    return { stage: "free", field: fieldMatch.field, op: opMatch.op };
  }

  return {
    stage: "value",
    field: fieldMatch.field,
    op: opMatch.op,
    fieldEnd: fieldMatch.endIndex,
    opEnd: fieldMatch.endIndex + opMatch.endIndex,
  };
}










export function buildSuggestItems(options: SuggestOptions): SuggestItem[] {
  const {
    catalog,
    t,
    draftText,
    maxFields = DEFAULT_MAX_FIELDS,
  } = options;
  const maps = options.maps ?? buildAliasMaps(catalog, t);
  const opLabel =
    options.opLabel ??
    ((op: FilterOp) => resolveLabel(t, `listFilters.ops.${op}`, op));
  const opDetail = options.opDetail;

  const items: SuggestItem[] = [];
  const draft = draftText;
  const trimmed = draft.trim();
  const { stage, field, op } = detectStage(draft, maps);

  const pushFieldItem = (
    f: { field: string; label_key: string },
    draftValue?: string,
  ) => {
    const display = fieldDisplayName(f, t);
    items.push({
      id: `field:${f.field}`,
      kind: "field",
      label: display,
      apply: {
        type: "set_draft",
        draft: draftValue ?? `${display} `,
      },
    });
  };

  if (stage === "empty") {

    const qFields = catalogQFields(catalog);
    const rest = catalogFilterableFields(catalog).filter(
      (f) => !qFields.some((q) => q.field === f.field),
    );
    const fields = [...qFields, ...rest].slice(0, maxFields);
    for (const f of fields) {
      pushFieldItem(f);
    }
    if (!fields.length) {
      items.push({
        id: "hint:text",
        kind: "hint",
        label: resolveLabel(
          t,
          "listQueryBar.hintTextSearch",
          "Type text and press Enter to search",
        ),
        apply: { type: "noop" },
      });
    }
    return items;
  }

  if (stage === "field") {

    const needle = trimmed.toLowerCase();
    const fields = catalogFilterableFields(catalog)
      .filter((f) => {
        const label = resolveLabel(t, f.label_key, f.field).toLowerCase();
        return (
          f.field.toLowerCase().includes(needle) || label.includes(needle)
        );
      })
      .slice(0, maxFields);
    for (const f of fields) {
      pushFieldItem(f);
    }
    return items;
  }

  if (stage === "op" && field) {
    const def = maps.byField.get(field);

    if (def) {
      const fieldMatch = matchFieldRefAtStart(draft, maps);
      const afterField = draft.slice(fieldMatch?.endIndex ?? 0);
      const partial = afterField.trim().toLowerCase();
      for (const allowed of def.ops) {
        if (allowed === "between" || allowed === "in") continue;
        const label = preferredOpToken(allowed, opLabel);
        const detailText =
          opDetail?.(allowed) ??
          resolveLabel(
            t,
            `listQueryBar.opDetail.${allowed}`,
            opLabel(allowed),
          );
        if (
          partial &&
          !label.toLowerCase().includes(partial) &&
          !allowed.toLowerCase().includes(partial) &&
          !(detailText ?? "").toLowerCase().includes(partial) &&
          !partialOpMatches(allowed, partial)
        ) {
          continue;
        }
        items.push({
          id: `op:${field}:${allowed}`,
          kind: "op",
          label,
          detail: detailText,
          apply: {
            type: "set_draft",
            draft: buildDraftWithOp(draft, maps, field, allowed, opLabel),
          },
        });
      }
    }
    return items;
  }

  if (stage === "value" && field && op) {
    const def = maps.byField.get(field);
    const fieldEnd = matchFieldRefAtStart(draft, maps)?.endIndex ?? 0;
    const opEnd = matchOperatorAtStart(draft.slice(fieldEnd))?.endIndex ?? 0;
    const afterOp = draft.slice(fieldEnd + opEnd);
    const partial = afterOp.trim().replace(/^["']|["']$/g, "").toLowerCase();
    const emittedValues = new Set<string>();
    const maxRowValues = options.maxRowValues ?? DEFAULT_MAX_ROW_VALUES;

    if (def?.value_type === "enum" && def.enum_values?.length) {
      def.enum_values.forEach((ev, idx) => {
        const elabel = def.enum_label_keys?.[idx]
          ? resolveLabel(t, def.enum_label_keys[idx]!, ev)
          : ev;
        emittedValues.add(ev);
        if (
          partial &&
          !ev.toLowerCase().includes(partial) &&
          !elabel.toLowerCase().includes(partial)
        ) {
          return;
        }
        items.push({
          id: `enum:${field}:${ev}`,
          kind: "enum",
          label: elabel,
          detail: elabel !== ev ? ev : undefined,
          apply: {
            type: "set_draft",
            draft: appendValueToDraft(draft, maps, ev),
          },
        });
      });
    } else if (def?.value_type === "bool") {
      for (const [label, val] of [
        ["true", "true"],
        ["false", "false"],
      ] as const) {
        emittedValues.add(val);
        if (partial && !val.includes(partial)) continue;
        items.push({
          id: `enum:${field}:${val}`,
          kind: "enum",
          label,
          apply: {
            type: "set_draft",
            draft: appendValueToDraft(draft, maps, val),
          },
        });
      }
    }

    if (def?.value_type !== "bool" && def?.value_type !== "datetime") {
      const liveCandidates = extractRowCandidatesForField(
        options.rows,
        field,
        def?.unit,
        maxRowValues * 2,
      );
      let pushedLive = 0;
      for (const candidate of liveCandidates) {
        if (pushedLive >= maxRowValues) break;
        if (emittedValues.has(candidate)) continue;
        if (partial && !candidate.toLowerCase().includes(partial)) continue;
        emittedValues.add(candidate);
        pushedLive += 1;
        items.push({
          id: `rowval:${field}:${candidate}`,
          kind: "enum",
          label: candidate,
          apply: {
            type: "set_draft",
            draft: appendValueToDraft(draft, maps, candidate),
          },
        });
      }
    }

    if (def?.unit === "ms" && items.length === 0) {
      items.push({
        id: "hint:ms",
        kind: "hint",
        label: resolveLabel(
          t,
          "listFilters.valueMs",
          "ms, e.g. 100 or 100ms",
        ),
        apply: { type: "noop" },
      });
    } else if (def?.value_type === "datetime") {
      items.push({
        id: "hint:datetime",
        kind: "hint",
        label: resolveLabel(
          t,
          "listFilters.valueDatetime",
          "e.g. 2026-08-11 12:00:00",
        ),
        apply: { type: "noop" },
      });
    }
    return items;
  }

  return items;
}

function partialOpMatches(op: FilterOp, partial: string): boolean {
  const aliases: Record<string, string[]> = {
    eq: ["=", "==", ":", "eq"],
    neq: ["!=", "<>", "≠", "neq"],
    gt: [">", "gt"],
    gte: [">=", "≥", "gte"],
    lt: ["<", "lt"],
    lte: ["<=", "≤", "lte"],
    contains: ["contains", "包含", "~"],
    starts_with: ["starts_with", "前缀", "^="],
    ends_with: ["ends_with", "后缀"],
    is_null: ["is null", "is_null", "为空", "empty"],
    is_not_null: ["is not null", "is_not_null", "非空", "not empty"],
  };
  return (aliases[op] ?? []).some((a) => a.toLowerCase().startsWith(partial));
}

function buildDraftWithOp(
  draft: string,
  maps: AliasMaps,
  _field: string,
  op: FilterOp,
  opLabel: (op: FilterOp) => string,
): string {
  const fieldMatch = matchFieldRefAtStart(draft, maps);
  const fieldText = fieldMatch
    ? draft.slice(0, fieldMatch.endIndex).trimEnd()
    : draft.trim();
  const token = preferredOpToken(op, opLabel);
  if (op === "is_null" || op === "is_not_null") {
    return `${fieldText} ${token}`;
  }
  return `${fieldText} ${token} `;
}

function preferredOpToken(
  op: FilterOp,
  opLabel: (op: FilterOp) => string,
): string {

  const symbols: Partial<Record<FilterOp, string>> = {
    eq: ":",
    neq: "!=",
    gt: ">",
    gte: ">=",
    lt: "<",
    lte: "<=",
    contains: "contains",
    starts_with: "starts_with",
    ends_with: "ends_with",
    is_null: "is null",
    is_not_null: "is not null",
  };
  return symbols[op] ?? opLabel(op);
}

function appendValueToDraft(
  draft: string,
  maps: AliasMaps,
  value: string,
): string {
  const fieldMatch = matchFieldRefAtStart(draft, maps);
  if (!fieldMatch) return `${draft.trim()} ${value}`;
  const afterField = draft.slice(fieldMatch.endIndex);
  const opMatch = matchOperatorAtStart(afterField);
  if (!opMatch) return `${draft.trim()} ${value}`;
  const prefix = draft
    .slice(0, fieldMatch.endIndex + opMatch.endIndex)
    .trimEnd();
  const encoded = /\s/.test(value) ? `"${value.replace(/"/g, '\\"')}"` : value;
  return `${prefix} ${encoded}`;
}
