import type { LicenseStatus } from "./authorizations";
import type { ISODateString, DecimalString, ListPagination } from "./common";
import type { CreateTenantRequest as GeneratedCreateTenantRequest } from "./generated/tenant";
import type { ListParams as GeneratedListParams } from "./generated/list_params";

type NullableToOptional<T> = {
  [K in keyof T as null extends T[K] ? never : K]: T[K];
} & {
  [K in keyof T as null extends T[K] ? K : never]?: Exclude<T[K], null> | null;
};

export interface Tenant {
  /** tenants.id：加密 AAD 用的租户 UUID */
  uuid: string;
  tenant_code: string;
  tenant_id: string;
  name: string;
  enabled: boolean;
  contact_person?: string;
  contact_email?: string;
  contact_phone?: string;
  token_expiration_secs?: number;
  created_at: ISODateString;
  updated_at: ISODateString;
}
export interface TenantListResponse {
  tenants: Tenant[];
  pagination: {
    page: number;
    page_size: number;
    total: number;
    total_pages: number;
  };
}
export type TenantListQuery = Partial<
  Omit<NullableToOptional<GeneratedListParams>, "status">
>;
export type CreateTenantRequest =
  NullableToOptional<GeneratedCreateTenantRequest>;
export interface UpdateTenantRequest {
  name?: string;
  contact_person?: string;
  contact_email?: string;
  contact_phone?: string;
}
export interface SetTenantEnabledRequest {
  enabled: boolean;
  reason?: string;
}
export interface TenantAccount {
  tenant_id: string;
  balance: DecimalString;
  credit_limit?: DecimalString;
  available_balance?: DecimalString;
  status: "active" | "suspended" | "closed";

  credit_tier?: string;

  billing_cycle?: string;
  currency: string;
  created_at: ISODateString;
  updated_at: ISODateString;
  actions?: {
    recharge: boolean;
    refund: boolean;
  };
}
export interface RechargeRequest {
  amount: number;
  description?: string;
}
export interface RechargeResponse {
  transaction_id: string;
  new_balance: DecimalString;
}
export interface RefundRequest {
  amount: number;
  reason?: string;
  bill_id?: string;
}
export interface RefundResponse {
  success: boolean;
  transaction_id: string;
  balance_before: DecimalString;
  balance_after: DecimalString;
}
export interface Transaction {
  id: string;
  transaction_type: "credit" | "refund" | "charge" | "adjustment" | "payment";
  amount: DecimalString;
  balance_before: DecimalString;
  balance_after: DecimalString;
  description?: string;
  payment_method?: string;
  operator_id?: string;
  operator_name?: string;
  created_at: ISODateString;
}
export interface TransactionListQuery {
  page?: number;
  page_size?: number;
  transaction_type?: "credit" | "refund" | "charge" | "adjustment" | "payment";
}
export interface TransactionListResponse {
  transactions: Transaction[];
  pagination: ListPagination;
}

export interface ApiLimitOverride {
  qps: number;
  burst: number;
}

export interface TenantRateLimitConfig {
  tenant_id: string;

  max_concurrent: number;
  max_bandwidth_mbps: number;

  api_limits: Record<string, ApiLimitOverride>;
  burst_size: number;
  client_ip_qps: number;
  client_ip_burst: number;
  enabled: boolean;

  enforcement_model?: string;

  cluster_note?: string;
  created_at?: ISODateString;
  updated_at?: ISODateString;
  message?: string;
}

export type RateLimitCommandType =
  | "deny_until"
  | "quota_correction"
  | "refresh_policy";

export interface RateLimitControlCommand {
  id: string;
  tenant_id: string;
  tenant_code: string;
  policy_version: number;
  command_type: RateLimitCommandType | string;
  command_payload: Record<string, unknown>;
  effective_at: ISODateString;
  expires_at?: ISODateString | null;
  created_by?: string | null;
  created_at: ISODateString;
  acknowledged_by: Record<string, unknown>;
  status: "active" | "expired" | string;
}

export interface CreateRateLimitCommandRequest {
  command_type: RateLimitCommandType;
  deny_until_unix?: number;
  deny_for_secs?: number;
  quota_multiplier?: number;
  expires_in_secs?: number;
  reason?: string;
}

export interface RateLimitCommandListResponse {
  commands: RateLimitControlCommand[];
  total: number;
}

export interface UpdateTenantRateLimitConfigRequest {
  max_concurrent: number;
  max_bandwidth_mbps: number;

  api_limits: Record<string, ApiLimitOverride>;
  burst_size: number;
  client_ip_qps: number;
  client_ip_burst: number;
  enabled: boolean;
  expected_updated_at?: ISODateString;
}
export interface TenantCacheConfig {
  tenant_id: string;
  enabled: boolean;
  default_ttl: number;
  max_cache_size: number;
  api_ttl: Record<string, number>;
  tenant_isolated: boolean;
  created_at?: ISODateString;
  updated_at?: ISODateString;
  message?: string;
}
export interface UpdateTenantCacheConfigRequest {
  enabled: boolean;
  default_ttl: number;
  max_cache_size: number;
  api_ttl: Record<string, number>;
  tenant_isolated: boolean;
  expected_updated_at?: ISODateString;
}
export interface CBProLatencySimulation {
  latency_simulation_enabled: boolean;
  default_simulated_latency_ms: number;
  latency_jitter_min_ms: number;
  latency_jitter_max_ms: number;
  max_simulated_delay_ms: number;
}
export type VaultCaptureMode = "off" | "audit_only" | "audit_and_cbpro";
export type VaultEncryptionMode =
  | "plain"
  | "tenant_sealed"
  | "platform_sealed";
export type SimDelayMode = "off" | "auto_quantile" | "manual_range";

export interface BodyMatchRule {
  path: string;
  equals: Array<string | number | boolean | null>;
}

export interface CBProPolicyConfig {
  mode: "disabled" | "fallback_only" | "cost_saving";
  base_ttl_secs: number;
  min_ttl_secs: number;
  max_ttl_secs: number;
  ttl_extend_step_secs: number;
  ttl_extend_multiplier: number;
  validate_every_hits: number;
  max_validate_interval_secs: number;
  prevalidate_before_expiry_secs: number;
  latency: CBProLatencySimulation;
  cacheable_methods: string[];
  allow_body_cache: boolean;
  ignore_query_keys: string[];
  ignore_json_paths: string[];
  shadow_validate_enabled: boolean;
  background_analysis_enabled: boolean;
  vault_capture_mode: VaultCaptureMode;
  vault_encryption: VaultEncryptionMode;
  tenant_isolated: boolean;
  fingerprint_fields: string[];
  cacheable_biz_rule: BodyMatchRule | null;
  pdf_cache_url_jsonpath: string | null;
  sim_delay_mode: SimDelayMode;
}
export interface TenantProductConfig {
  unit_price: DecimalString;
  currency: string;
  cb_pro_fallback: boolean;
  cbpro: CBProPolicyConfig;
}
export interface UpdateTenantProductConfigRequest {
  config: TenantProductConfig;
  expected_updated_at?: ISODateString;
}
export interface TenantProduct {
  product_id: string;
  name: string;
  description?: string;
  cb_pro_enabled?: boolean;
  config: TenantProductConfig;
  granted_at: ISODateString;
  updated_at?: ISODateString;
}
export interface TenantProductListQuery {
  page?: number;
  page_size?: number;
  q?: string;
}
export interface TenantProductListResponse {
  tenant_id: string;
  products: TenantProduct[];
  pagination: ListPagination;
  actions?: {
    grant: boolean;
    revoke: boolean;
  };
}
export interface WhitelistEntry {
  id: string;
  ip_address: string;
  cidr: number;
  description?: string;
  is_active: boolean;
  created_at: ISODateString;
  updated_at: ISODateString;
}
export interface WhitelistListResponse {
  entries: WhitelistEntry[];
}
export interface AddToWhitelistRequest {
  ip_addresses: string[];
  description?: string;
}
export interface AddToWhitelistResponse {
  added: Array<{
    id: string;
    ip_address: string;
    cidr: number;
    description?: string;
    created_at: ISODateString;
  }>;
  errors: Array<{
    ip_address: string;
    error: string;
  }>;
  total_added: number;
  total_errors: number;
}
export interface RemoveFromWhitelistResponse {
  message: string;
  tenant_id: string;
  ip_address: string;
}
export type TenantEncryptionMode = "none" | "request" | "full";

export interface TenantCryptoProfile {
  tenant_id: string;
  encryption_mode: TenantEncryptionMode;
  suite?: string | null;
  data_alg?: string | null;
  mac_alg?: string | null;
  require_signature: boolean;
  allow_insecure: boolean;
  nonce_ttl_seconds: number;
  clock_skew_seconds: number;
  config: Record<string, unknown>;
  created_at: ISODateString;
  updated_at: ISODateString;
}

export interface UpdateTenantCryptoProfileRequest {
  encryptionMode: TenantEncryptionMode;
  suite?: string | null;
  dataAlg?: string | null;
  macAlg?: string | null;
  allowInsecure?: boolean;
  requireSignature?: boolean;
  nonceTtlSeconds: number;
  clockSkewSeconds: number;
}

export interface TenantCryptoKey {
  id: string;
  tenant_id: string;
  secret_key_digest: string;
  wrapping_key_id: string;
  wrapping_algorithm: string;
  last_used_at?: ISODateString | null;
  created_at: ISODateString;
  updated_at: ISODateString;
  metadata: Record<string, unknown>;
}

export interface TenantCryptoActions {
  update_profile: boolean;
  create_key: boolean;
  rotate_key: boolean;
  delete_key: boolean;
  allow_insecure: boolean;
  manage_root_package: boolean;
}

/** GET /tenants/{code}/crypto 统一无版本单密钥契约。 */
export interface TenantCryptoBundle {
  profile: TenantCryptoProfile;
  key: TenantCryptoKey | null;
  license_status: LicenseStatus;
  actions: TenantCryptoActions;
}

export interface TenantCryptoKeyCreateResponse {
  id: string;
  tenantSecretKey: string;
  shownOnce: boolean;
  createdAt: ISODateString;
  updatedAt: ISODateString;
}
