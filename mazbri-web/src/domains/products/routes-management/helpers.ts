import type { RouteRule } from "@/api/route-management";
import { $t } from "@/locales";

export interface TenantRouteOption {
  tenant_id: string;
  tenant_code: string;
  tenant_name: string;
  product_id: string;
  product_code: string;
}

export const DEFAULT_TIMEOUT_MS = 3000;
export const DEFAULT_MAX_RETRIES = 1;
export const DEFAULT_FAILURE_TYPES = ["timeout", "connection"];

export const ROUTE_PURPOSE_VALUES = [
  "standard",
  "emergency",
  "cost_first",
  "backup",
] as const;

export const FAILURE_TYPE_VALUES = [
  "timeout",
  "connection",
  "server_error",
  "rate_limited",
] as const;

export function getRoutePurposeOptions() {
  return [
    { label: $t("routes.routePurpose.standard"), value: "standard" },
    { label: $t("routes.routePurpose.emergency"), value: "emergency" },
    { label: $t("routes.routePurpose.costFirst"), value: "cost_first" },
    { label: $t("routes.routePurpose.backup"), value: "backup" },
  ];
}

export function getFailureTypeOptions() {
  return [
    { label: $t("routes.failureTypes.timeout"), value: "timeout" },
    { label: $t("routes.failureTypes.connection"), value: "connection" },
    { label: $t("routes.failureTypes.serverError"), value: "server_error" },
    { label: $t("routes.failureTypes.rateLimited"), value: "rate_limited" },
  ];
}

export function getRecord(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return {};
  return value as Record<string, unknown>;
}

export function getString(value: unknown, fallback = "") {
  return typeof value === "string" ? value : fallback;
}

export function getNumber(value: unknown, fallback: number) {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

export function getStringArray(value: unknown) {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === "string")
    : [];
}

export function hasMetadata(value: Record<string, unknown> | undefined) {
  return Boolean(value && Object.keys(value).length > 0);
}

export function routePurposeLabel(value?: string) {
  return (
    getRoutePurposeOptions().find((item) => item.value === value)?.label || ""
  );
}

export function routeStatusLabel(value?: string) {
  if (value === "active") return $t("routes.status.active");
  if (value === "inactive") return $t("routes.status.inactive");
  if (value === "suspended") return $t("routes.status.suspended");
  return value || "—";
}

export function routeStatusBadgeKey(value?: string): string {
  if (value === "active") return "ACTIVE";
  if (value === "suspended") return "SUSPENDED";
  return "DISABLED";
}

export function channelStatusLabel(value?: string) {
  if (value === "active") return $t("routes.status.active");
  if (value === "inactive") return $t("routes.status.inactive");
  if (value === "suspended") return $t("routes.status.suspended");
  return value || "—";
}

export function failureTypeLabel(value: string) {
  return (
    getFailureTypeOptions().find((item) => item.value === value)?.label || value
  );
}

export function parseSwitchConditionToFailover(
  value: Record<string, unknown> | undefined,
): { failoverEnabled: boolean; failureTypes: string[] } {
  const condition = getRecord(value);
  const hasStandardFields =
    "switch_on_timeout" in condition ||
    "switch_on_bad_gateway" in condition ||
    "switch_on_internal_error" in condition ||
    "switch_on_status_codes" in condition;
  if (hasStandardFields) {
    const types: string[] = [];
    if (condition.switch_on_timeout === true) types.push("timeout");
    if (condition.switch_on_bad_gateway === true) types.push("connection");
    if (condition.switch_on_internal_error === true) types.push("server_error");
    const statusCodes = Array.isArray(condition.switch_on_status_codes)
      ? condition.switch_on_status_codes.filter(
          (code): code is number => typeof code === "number",
        )
      : [];
    if (statusCodes.includes(429)) types.push("rate_limited");
    return { failoverEnabled: types.length > 0, failureTypes: types };
  }
  if (condition.failover_enabled === false) {
    return { failoverEnabled: false, failureTypes: [] };
  }
  const legacyTypes = getStringArray(condition.failure_types).filter((t) =>
    (FAILURE_TYPE_VALUES as readonly string[]).includes(t),
  );
  return {
    failoverEnabled: true,
    failureTypes: legacyTypes.length > 0 ? legacyTypes : [...DEFAULT_FAILURE_TYPES],
  };
}

export function buildSwitchConditionPayload(params: {
  max_retries: number;
  timeout_ms: number;
  failover_enabled: boolean;
  failure_types: string[];
  description?: string;
}): Record<string, unknown> {
  const types = params.failover_enabled ? params.failure_types : [];
  const payload: Record<string, unknown> = {
    max_retries: params.max_retries,
    timeout_ms: params.timeout_ms,
    switch_on_timeout: params.failover_enabled && types.includes("timeout"),
    switch_on_bad_gateway: params.failover_enabled && types.includes("connection"),
    switch_on_internal_error:
      params.failover_enabled && types.includes("server_error"),
    switch_on_status_codes:
      params.failover_enabled && types.includes("rate_limited") ? [429] : [],
  };
  const desc = params.description?.trim();
  if (desc) {
    payload.description = desc;
  }
  return payload;
}

export function switchConditionSummary(
  value: Record<string, unknown> | undefined,
) {
  const condition = getRecord(value);
  const timeoutMs = getNumber(condition.timeout_ms, DEFAULT_TIMEOUT_MS);
  const maxRetries = getNumber(condition.max_retries, DEFAULT_MAX_RETRIES);
  const { failoverEnabled, failureTypes } =
    parseSwitchConditionToFailover(condition);
  const triggerText = failoverEnabled
    ? failureTypes.length
      ? failureTypes.map(failureTypeLabel).join("、")
      : $t("routes.labels.defaultFailureTypes")
    : $t("routes.labels.noSwitch");
  return $t("routes.labels.switchSummary", {
    timeoutMs,
    maxRetries,
    triggerText,
  });
}

export function isEmergencySwitchEnabled(
  value: Record<string, unknown> | undefined,
) {
  const emergencySwitch = value?.emergency_switch;
  return (
    Boolean(emergencySwitch) &&
    typeof emergencySwitch === "object" &&
    !Array.isArray(emergencySwitch) &&
    (emergencySwitch as Record<string, unknown>).enabled === true
  );
}

export function routePurposeLabelFromMetadata(
  value: Record<string, unknown> | undefined,
) {
  const routeConfig = getRecord(value?.route_config);
  return routePurposeLabel(getString(routeConfig.purpose));
}

export function isExampleRoute(row: RouteRule | null | undefined) {
  const routeConfig = getRecord(row?.metadata?.route_config);
  return routeConfig.example === true;
}

export function dedupeTenants(options: TenantRouteOption[]) {
  return Array.from(
    new Map(options.map((item) => [item.tenant_id, item])).values(),
  );
}
