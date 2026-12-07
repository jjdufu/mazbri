/**
 * 应用服务节点指标能力矩阵（/ops/infra 节点详情面板）。
 *
 * 按三分法收口各服务应展示的信号：
 * - `redMode`:
 *   - `always`: 具备常驻入站 HTTP/协议 RED 的服务（空序列视为无流量/抓取异常，不隐藏）
 *   - `on_traffic`: 可选特性服务（如响应缓存未启用时无操作序列，有流量时再展示 RED）
 *   - `none`: 无同步 HTTP/RPC RED 的服务（不请求、不渲染 RED 占位框）
 * - `alwaysOnSpecific`: 常驻健康指标（空序列保留空态，避免掩盖抓取故障）
 * - `sparseSpecific`: 稀疏事件/按需指标（仅在窗口内有数据时渲染，无数据时不渲染空占位框）
 */

export type ServiceRedMode = "always" | "on_traffic" | "none";

export interface ServiceMetricCapabilities {
  readonly redMode: ServiceRedMode;
  readonly alwaysOnSpecific: readonly string[];
  readonly sparseSpecific: readonly string[];
}

const DEFAULT_CAPABILITIES: ServiceMetricCapabilities = {
  redMode: "none",
  alwaysOnSpecific: [],
  sparseSpecific: [],
};

const SERVICE_CAPABILITIES: Record<string, ServiceMetricCapabilities> = {
  "mazbri-gateway": {
    redMode: "always",
    alwaysOnSpecific: [
      "gateway_platform_local_ms",
      "gateway_quota_usage_ratio",
      "gateway_crypto_cache",
      "balance_precheck",
    ],
    sparseSpecific: [
      "gateway_upstream_timeouts",
      "gateway_retries",
      "ratelimit_decisions",
      "ratelimit_channel_decisions",
    ],
  },
  "mazbri-mgmt": {
    redMode: "always",
    alwaysOnSpecific: [],
    sparseSpecific: [],
  },
  "mazbri-cert": {
    redMode: "always",
    alwaysOnSpecific: ["cert_min_expiry_days", "cert_active_count"],
    sparseSpecific: ["cert_issuance"],
  },
  "mazbri-analytics": {
    redMode: "always",
    alwaysOnSpecific: [],
    sparseSpecific: [],
  },
  "mazbri-bypass": {
    redMode: "always",
    alwaysOnSpecific: ["bypass_upstream_qps", "bypass_config_cache"],
    sparseSpecific: [],
  },
  "mazbri-auth": {
    redMode: "always",
    alwaysOnSpecific: ["auth_key_validation", "auth_token_issuance"],
    sparseSpecific: ["auth_failures"],
  },
  "mazbri-cache": {
    redMode: "on_traffic",
    alwaysOnSpecific: ["cache_entries", "cache_memory_mb"],
    sparseSpecific: [
      "cache_hit_ratio",
      "cache_operations",
      "cache_operation_p95_ms",
    ],
  },
  "mazbri-billing": {
    redMode: "none",
    alwaysOnSpecific: [
      "billing_outbox_pending",
      "billing_oldest_pending_age",
      "billing_dead_letters",
    ],
    sparseSpecific: [
      "billing_charge_batches",
      "billing_charge_items",
      "billing_charge_lag_p50_ms",
      "billing_charge_lag_p99_ms",
      "billing_deductions",
      "billing_charge_failures",
    ],
  },
  "mazbri-ratelimit": {
    redMode: "none",
    alwaysOnSpecific: [],
    sparseSpecific: [],
  },
  "mazbri-cbpro": {
    redMode: "none",
    alwaysOnSpecific: ["cbpro_state"],
    sparseSpecific: ["cbpro_transitions", "cbpro_protection_triggers"],
  },
  "mazbri-cbpro-ext": {
    redMode: "none",
    alwaysOnSpecific: [],
    sparseSpecific: [],
  },
};

export function getServiceMetricCapabilities(
  serviceKey: string | null | undefined,
): ServiceMetricCapabilities {
  const normalized = (serviceKey ?? "").trim().toLowerCase();
  if (!normalized) return DEFAULT_CAPABILITIES;
  return SERVICE_CAPABILITIES[normalized] ?? DEFAULT_CAPABILITIES;
}

export function shouldFetchServiceRed(
  serviceKey: string | null | undefined,
): boolean {
  return getServiceMetricCapabilities(serviceKey).redMode !== "none";
}
