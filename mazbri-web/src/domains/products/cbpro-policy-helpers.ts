import type {
  BodyMatchRule,
  CBProPolicyConfig,
  SimDelayMode,
  VaultCaptureMode,
  VaultEncryptionMode,
} from "@/types/api/tenant";
import { parseEqualsText } from "@/utils/authInvalidation";

export const MAX_HARD_TTL_SECS = 90 * 86_400;

export const TTL_PRESETS = [
  { key: "ttlPresetZero", secs: 0 },
  { key: "ttlPreset24h", secs: 86_400 },
  { key: "ttlPreset7d", secs: 7 * 86_400 },
  { key: "ttlPreset30d", secs: 30 * 86_400 },
  { key: "ttlPreset90d", secs: 90 * 86_400 },
] as const;

export const UNIT_PRICE_RE = /^(?:0|[1-9]\d{0,11})(?:\.\d{1,6})?$/;

const CONTROL_CHARS_RE = /[\u0000-\u001f\u007f]/;

export function isValidUnitPrice(raw: string): boolean {
  const trimmed = raw.trim();
  if (!UNIT_PRICE_RE.test(trimmed)) return false;
  const num = Number(trimmed);
  return Number.isFinite(num) && num >= 0 && num <= 100_000;
}

export function isValidNonRootJsonPath(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || trimmed === "$" || trimmed === "$.") return false;
  if (CONTROL_CHARS_RE.test(trimmed)) return false;
  if (!trimmed.startsWith("$.")) return false;
  const rest = trimmed.slice(2);
  if (!rest || rest.startsWith(".") || rest.endsWith(".") || rest.includes("..")) {
    return false;
  }
  const segments = rest.split(".");
  for (let i = 0; i < segments.length; i += 1) {
    const part = segments[i]!;
    if (!part) return false;
    const bracketIdx = part.indexOf("[");
    if (bracketIdx !== -1) {
      const name = part.slice(0, bracketIdx);
      const tail = part.slice(bracketIdx + 1);
      if (i === 0 && !name) return false;
      if (name.includes("]")) return false;
      if (!tail.endsWith("]")) return false;
      const idxStr = tail.slice(0, -1);
      if (!idxStr || !/^\d+$/.test(idxStr)) return false;
    } else if (part.includes("]")) {
      return false;
    }
  }
  return true;
}

export function isValidFingerprintField(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || CONTROL_CHARS_RE.test(trimmed)) return false;
  if (trimmed.startsWith("query:")) {
    return trimmed.slice(6).trim().length > 0;
  }
  if (trimmed.startsWith("header:")) {
    return trimmed.slice(7).trim().length > 0;
  }
  return isValidNonRootJsonPath(trimmed);
}

export function computeCbProFallback(
  cbProEnabled: boolean | undefined,
  mode: CBProPolicyConfig["mode"],
): boolean {
  return Boolean(cbProEnabled) && mode !== "disabled";
}

export function allowedVaultEncryptionModes(
  tenantIsolated: boolean,
): VaultEncryptionMode[] {
  return tenantIsolated ? ["plain", "tenant_sealed"] : ["plain", "platform_sealed"];
}

export function reconcileIsolationAndEncryption(
  cbpro: CBProPolicyConfig,
): CBProPolicyConfig {
  const tenantIsolated =
    cbpro.vault_capture_mode === "audit_only" ? true : cbpro.tenant_isolated;
  let encryption = cbpro.vault_encryption;
  if (tenantIsolated && encryption === "platform_sealed") {
    encryption = "tenant_sealed";
  } else if (!tenantIsolated && encryption === "tenant_sealed") {
    encryption = "platform_sealed";
  }
  return {
    ...cbpro,
    tenant_isolated: tenantIsolated,
    vault_encryption: encryption,
  };
}

export function normalizeCbproForProduct(
  cbpro: CBProPolicyConfig,
  cbProEnabled: boolean | undefined,
): CBProPolicyConfig {
  const productEnabled = Boolean(cbProEnabled);
  const mode = productEnabled ? cbpro.mode : "disabled";
  const vaultCaptureMode: VaultCaptureMode =
    !productEnabled && cbpro.vault_capture_mode === "audit_and_cbpro"
      ? "audit_only"
      : cbpro.vault_capture_mode;
  return reconcileIsolationAndEncryption({
    ...cbpro,
    mode,
    vault_capture_mode: vaultCaptureMode,
  });
}

export function applyVaultCaptureModeChange(
  prev: CBProPolicyConfig,
  nextMode: VaultCaptureMode,
  cbProEnabled: boolean | undefined,
): CBProPolicyConfig {
  const coerced: VaultCaptureMode =
    !cbProEnabled && nextMode === "audit_and_cbpro" ? "audit_only" : nextMode;
  return reconcileIsolationAndEncryption({
    ...prev,
    vault_capture_mode: coerced,
  });
}

export function applyTenantIsolatedChange(
  prev: CBProPolicyConfig,
  isolated: boolean,
): CBProPolicyConfig {
  if (prev.vault_capture_mode === "audit_only") {
    return reconcileIsolationAndEncryption({ ...prev, tenant_isolated: true });
  }
  return reconcileIsolationAndEncryption({
    ...prev,
    tenant_isolated: isolated,
  });
}

export function applyBaseTtlSecsChange(
  prev: CBProPolicyConfig,
  rawSecs: number,
): CBProPolicyConfig {
  const base = Math.max(
    0,
    Math.min(MAX_HARD_TTL_SECS, Math.trunc(Number.isFinite(rawSecs) ? rawSecs : 0)),
  );
  const maxTtl = Math.min(MAX_HARD_TTL_SECS, Math.max(prev.max_ttl_secs, base));
  const minTtl =
    base > 0
      ? Math.min(prev.min_ttl_secs, base, maxTtl)
      : Math.min(prev.min_ttl_secs, maxTtl);
  return {
    ...prev,
    base_ttl_secs: base,
    min_ttl_secs: Math.max(0, minTtl),
    max_ttl_secs: maxTtl,
  };
}

export function applyAllowBodyCacheChange(
  prev: CBProPolicyConfig,
  allow: boolean,
): CBProPolicyConfig {
  if (allow) {
    const methods = Array.from(new Set([...prev.cacheable_methods, "POST"]));
    return {
      ...prev,
      allow_body_cache: true,
      cacheable_methods: methods,
    };
  }
  const filtered = prev.cacheable_methods.filter((m) => m !== "POST");
  return {
    ...prev,
    allow_body_cache: false,
    cacheable_methods: filtered.length > 0 ? filtered : ["GET"],
  };
}

export function applySimDelayModeChange(
  prev: CBProPolicyConfig,
  mode: SimDelayMode,
): CBProPolicyConfig {
  return {
    ...prev,
    sim_delay_mode: mode,
    latency: {
      ...prev.latency,
      latency_simulation_enabled: mode !== "off",
    },
  };
}

export function parseBizRuleEqualsText(
  text: string,
): Array<string | number | boolean | null> {
  return parseEqualsText(text).map((v) => {
    if (
      v === null ||
      typeof v === "string" ||
      typeof v === "number" ||
      typeof v === "boolean"
    ) {
      return v;
    }
    return JSON.stringify(v);
  });
}

export function formatBizRuleEqualsText(
  rule: BodyMatchRule | null | undefined,
): string {
  if (!rule || !Array.isArray(rule.equals) || rule.equals.length === 0) {
    return "";
  }
  return rule.equals.map((v) => JSON.stringify(v)).join(", ");
}

export function shouldShowCostSavingSection(cbpro: CBProPolicyConfig): boolean {
  return (
    cbpro.mode === "cost_saving" ||
    cbpro.vault_capture_mode === "audit_and_cbpro"
  );
}

export interface PolicyValidationErrors {
  unitPrice?: "invalidUnitPrice";
  baseTtl?: "invalidBaseTtl";
  fingerprintField?: "invalidFingerprintField";
  bizRulePath?: "invalidJsonPath" | "bizRuleIncomplete";
  bizRuleEquals?: "bizRuleIncomplete";
  pdfUrlJsonpath?: "invalidJsonPath";
  jitterMax?: "invalidJitterRange";
  maxDelay?: "invalidMaxDelay";
}

export function validatePolicyForm(params: {
  unitPrice: string;
  cbpro: CBProPolicyConfig;
  bizRulePath: string;
  bizRuleEqualsText: string;
  pdfUrlJsonpath: string;
}): {
  errors: PolicyValidationErrors;
  parsedBizRule: BodyMatchRule | null;
  parsedPdfJsonpath: string | null;
} {
  const errors: PolicyValidationErrors = {};
  if (!isValidUnitPrice(params.unitPrice)) {
    errors.unitPrice = "invalidUnitPrice";
  }

  const { cbpro } = params;
  if (
    !Number.isFinite(cbpro.base_ttl_secs) ||
    cbpro.base_ttl_secs < 0 ||
    cbpro.base_ttl_secs > MAX_HARD_TTL_SECS
  ) {
    errors.baseTtl = "invalidBaseTtl";
  }

  for (const field of cbpro.fingerprint_fields) {
    if (!isValidFingerprintField(field)) {
      errors.fingerprintField = "invalidFingerprintField";
      break;
    }
  }

  let parsedBizRule: BodyMatchRule | null = null;
  const trimmedPath = params.bizRulePath.trim();
  const trimmedEquals = params.bizRuleEqualsText.trim();
  if (trimmedPath || trimmedEquals) {
    if (!trimmedPath) {
      errors.bizRulePath = "bizRuleIncomplete";
    } else if (!isValidNonRootJsonPath(trimmedPath)) {
      errors.bizRulePath = "invalidJsonPath";
    }
    const eqValues = parseBizRuleEqualsText(trimmedEquals);
    if (eqValues.length === 0) {
      errors.bizRuleEquals = "bizRuleIncomplete";
    }
    if (!errors.bizRulePath && !errors.bizRuleEquals) {
      parsedBizRule = { path: trimmedPath, equals: eqValues };
    }
  }

  let parsedPdfJsonpath: string | null = null;
  const trimmedPdfPath = params.pdfUrlJsonpath.trim();
  if (trimmedPdfPath) {
    if (!isValidNonRootJsonPath(trimmedPdfPath)) {
      errors.pdfUrlJsonpath = "invalidJsonPath";
    } else {
      parsedPdfJsonpath = trimmedPdfPath;
    }
  }

  if (cbpro.sim_delay_mode === "manual_range") {
    if (cbpro.latency.latency_jitter_max_ms < cbpro.latency.latency_jitter_min_ms) {
      errors.jitterMax = "invalidJitterRange";
    }
    if (
      cbpro.latency.default_simulated_latency_ms +
        cbpro.latency.latency_jitter_max_ms >
      cbpro.latency.max_simulated_delay_ms
    ) {
      errors.maxDelay = "invalidMaxDelay";
    }
  }

  return { errors, parsedBizRule, parsedPdfJsonpath };
}
