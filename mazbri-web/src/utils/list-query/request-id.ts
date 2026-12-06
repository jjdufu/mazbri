




const HYPHENATED_UUID =
  /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/;
const SIMPLE_HEX_32 = /^[0-9a-fA-F]{32}$/;
const EMBEDDED_UUID =
  /(?:^|[^A-Za-z0-9._-])([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?=$|[^A-Za-z0-9._-])/g;
const EMBEDDED_HEX_32 =
  /(?:^|[^A-Za-z0-9._-])([0-9a-fA-F]{32})(?=$|[^A-Za-z0-9._-])/g;
const EXACT_REQUEST_ID = /^[A-Za-z0-9._:-]{1,128}$/;

function formatHexUuid(hex32: string): string {
  const s = hex32.toLowerCase();
  return `${s.slice(0, 8)}-${s.slice(8, 12)}-${s.slice(12, 16)}-${s.slice(16, 20)}-${s.slice(20)}`;
}

function normalizeExactRequestId(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (HYPHENATED_UUID.test(trimmed)) {
    return trimmed.toLowerCase();
  }
  if (SIMPLE_HEX_32.test(trimmed)) {
    return formatHexUuid(trimmed);
  }
  if (EXACT_REQUEST_ID.test(trimmed)) {
    return trimmed;
  }
  return null;
}

export function parseRequestIdLookup(raw: string | null | undefined): string | null {
  const trimmed = (raw ?? "").trim();
  if (!trimmed) return null;

  if (HYPHENATED_UUID.test(trimmed)) {
    return trimmed.toLowerCase();
  }

  if (SIMPLE_HEX_32.test(trimmed)) {
    return formatHexUuid(trimmed);
  }

  const embedded = Array.from(trimmed.matchAll(EMBEDDED_UUID), (m) => m[1]!);
  if (embedded.length === 1) {
    return embedded[0]!.toLowerCase();
  }

  const embeddedSimple = Array.from(trimmed.matchAll(EMBEDDED_HEX_32), (m) => m[1]!);
  if (embeddedSimple.length === 1) {
    return formatHexUuid(embeddedSimple[0]!);
  }

  return null;
}

export function requestIdFromFilters(
  filters: Array<{ field: string; op: string; value?: unknown }> | null | undefined,
): string | null {
  if (!filters?.length) return null;
  for (const f of filters) {
    if (f.field !== "request_id" || f.op !== "eq") continue;
    if (typeof f.value === "string") {
      const id = normalizeExactRequestId(f.value);
      if (id) return id;
    }
  }
  return null;
}
