import type {
  CallMonitorItem,
  PayloadVaultLookupRequest,
} from "@/types/api/call-monitor";
import { HttpError } from "@/utils/http/error";
import { extractErrorCode } from "@/types/error";

export const PAYLOAD_VAULT_SEQUENCE = [
  "Digit8",
  "Digit9",
  "Digit7",
  "Digit5",
  "Digit7",
] as const;

export const PAYLOAD_VAULT_SEQ_WINDOW_MS = 2000;

export interface KeystrokeEntry {
  code: string;
  at: number;
}

export interface KeyEventLike {
  code?: string;
  repeat?: boolean;
  ctrlKey?: boolean;
  altKey?: boolean;
  metaKey?: boolean;
  target?: unknown;
}

export function shouldIgnoreVaultKeyEvent(ev: KeyEventLike): boolean {
  if (ev.repeat || ev.ctrlKey || ev.altKey || ev.metaKey) {
    return true;
  }
  const target = ev.target as
    | {
        tagName?: unknown;
        isContentEditable?: unknown;
        closest?: (selector: string) => unknown;
      }
    | null
    | undefined;
  if (!target || typeof target !== "object") {
    return false;
  }
  const tag =
    typeof target.tagName === "string" ? target.tagName.toUpperCase() : "";
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
    return true;
  }
  if (target.isContentEditable === true) {
    return true;
  }
  if (
    typeof target.closest === "function" &&
    target.closest('[contenteditable="true"],[contenteditable=""]')
  ) {
    return true;
  }
  return false;
}

export function matchVaultKeySequence(
  buffer: readonly KeystrokeEntry[],
  code: string,
  now: number,
  windowMs = PAYLOAD_VAULT_SEQ_WINDOW_MS,
): { matched: boolean; nextBuffer: KeystrokeEntry[] } {
  const recent = buffer.filter(
    (entry) => now >= entry.at && now - entry.at <= windowMs,
  );
  recent.push({ code, at: now });
  const seqLen = PAYLOAD_VAULT_SEQUENCE.length;
  if (recent.length >= seqLen) {
    const tail = recent.slice(-seqLen);
    const allMatch = PAYLOAD_VAULT_SEQUENCE.every(
      (expected, idx) => tail[idx]?.code === expected,
    );
    if (allMatch) {
      return { matched: true, nextBuffer: [] };
    }
  }
  return { matched: false, nextBuffer: recent };
}

export function buildPayloadVaultLookupRequest(
  item: CallMonitorItem | null | undefined,
): PayloadVaultLookupRequest | null {
  if (!item) return null;
  const rawDetail = item.detail;
  if (!rawDetail || typeof rawDetail !== "object" || Array.isArray(rawDetail)) {
    return null;
  }
  const payloadStored =
    typeof rawDetail.payload_stored === "boolean"
      ? rawDetail.payload_stored
      : Boolean(rawDetail.payload_stored);
  if (!payloadStored) {
    return null;
  }

  const tenantId = String(item.tenant_id || rawDetail.tenant_id || "").trim();
  const productId = String(rawDetail.product_id ?? "").trim();
  const timestampNs = String(
    rawDetail.timestamp_ns ?? item.timestamp_ns ?? "",
  ).trim();
  const requestId = String(rawDetail.request_id ?? "").trim();
  const eventId = String(rawDetail.event_id ?? item.event_id ?? "").trim();
  const attemptOrder = Number(rawDetail.attempt_order ?? 0);

  if (
    !tenantId ||
    !productId ||
    !timestampNs ||
    !requestId ||
    !eventId ||
    !Number.isFinite(attemptOrder) ||
    attemptOrder < 0
  ) {
    return null;
  }

  return {
    tenant_id: tenantId,
    product_id: productId,
    timestamp_ns: timestampNs,
    request_id: requestId,
    event_id: eventId,
    attempt_order: Math.trunc(attemptOrder),
  };
}

export function extractVaultErrorCode(error: unknown): string | null {
  const data =
    error instanceof HttpError
      ? error.data
      : error && typeof error === "object" && "data" in error
        ? (error as { data?: unknown }).data
        : undefined;
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    return null;
  }
  const rec = data as Record<string, unknown>;
  if (typeof rec.code === "string" && rec.code.trim()) {
    return rec.code.trim();
  }
  if (typeof rec.type === "string" && rec.type.trim()) {
    return extractErrorCode(rec.type) ?? null;
  }
  return null;
}

export function getHttpStatusFromError(error: unknown): number | null {
  if (error instanceof HttpError) {
    return error.code;
  }
  if (error && typeof error === "object" && "code" in error) {
    const code = (error as { code?: unknown }).code;
    if (typeof code === "number" && Number.isFinite(code)) {
      return code;
    }
  }
  return null;
}

export function classifyVaultStepUpError(
  error: unknown,
): "forbidden" | "reused" | "invalid" {
  const status = getHttpStatusFromError(error);
  const errorCode = extractVaultErrorCode(error);
  if (status === 403) {
    return "forbidden";
  }
  if (status === 409 || errorCode === "CODE_REUSED") {
    return "reused";
  }
  return "invalid";
}

export function classifyVaultExportError(
  error: unknown,
): "ticket_expired" | "rate_limited" | "other" {
  const status = getHttpStatusFromError(error);
  const errorCode = extractVaultErrorCode(error);
  if (status === 403 || errorCode === "TICKET_INVALID_OR_EXPIRED") {
    return "ticket_expired";
  }
  if (status === 429) {
    return "rate_limited";
  }
  return "other";
}

export function validateExportPasswords(
  password: string,
  confirmPassword: string,
): {
  passwordError?: "tooShort" | "tooLong";
  confirmError?: "mismatch";
} {
  const charCount = Array.from(password).length;
  const out: {
    passwordError?: "tooShort" | "tooLong";
    confirmError?: "mismatch";
  } = {};
  if (charCount < 8) {
    out.passwordError = "tooShort";
  } else if (charCount > 128) {
    out.passwordError = "tooLong";
  }
  if (password !== confirmPassword) {
    out.confirmError = "mismatch";
  }
  return out;
}

export function formatBytesCompact(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${Math.trunc(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export function formatVaultPayloadText(body: unknown): string {
  if (body === null || body === undefined) return "";
  if (typeof body === "string") {
    const trimmed = body.trim();
    if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
      try {
        const parsed = JSON.parse(trimmed) as unknown;
        return JSON.stringify(parsed, null, 2);
      } catch {
        return body;
      }
    }
    return body;
  }
  try {
    return JSON.stringify(body, null, 2);
  } catch {
    return String(body);
  }
}

export function buildSafeExportZipFilename(
  requestId: string,
  attemptOrder: number,
): string {
  const safeId = (requestId || "record").replace(/[^a-zA-Z0-9._-]+/g, "_");
  const order = Number.isFinite(attemptOrder)
    ? Math.max(0, Math.trunc(attemptOrder))
    : 0;
  return `call_${safeId}_${order}.zip`;
}
