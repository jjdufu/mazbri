import type { ListFilter } from "@/types/list-query";

export type CallMonitorQueryMode = "latest" | "ranged" | "selective";

export interface CallMonitorQuery {
  start_time?: number;
  end_time?: number;

  q?: string;

  filters?: string;
  duration_us_gt?: number;
  duration_us_gte?: number;
  duration_us_lt?: number;
  duration_us_lte?: number;
  duration_us_eq?: number;
  status_code_gt?: number;
  status_code_gte?: number;
  status_code_lt?: number;
  status_code_lte?: number;
  status_code_neq?: number;
  upstream_service_time_us_gt?: number;
  upstream_service_time_us_gte?: number;
  serial_no?: string;
  tenant_name?: string;
  supplier?: string;
  channel_name?: string;
  request_ip?: string;
  status_code?: number;
  page?: number;
  page_size?: number;
  trace_id?: string;

  structuredFilters?: ListFilter[];
}
export interface CallMonitorItem {
  timestamp: string | number | null;
  serial_no: string;
  trace_id: string;
  tenant_id: string;
  tenant_name: string;
  supplier: string;
  channel_id?: string;
  channel_code?: string;
  channel_name: string;
  client_ip?: string;
  duration_us: number;
  upstream_service_time_us: number;
  dependency_wait_us?: number;
  internal_us: number;
  post_response_us: number;
  status_code: number;
  /** 业务成功（后端 SSOT） */
  success: boolean;


  response_flags?: string;
  /** 失败规范化码；成功为 null */
  error_code?: string | null;
  error_stage?: string;
  /** 失败归因：client | gateway | upstream；成功为空串 */
  error_source?: string;
  /** 请求级内部重试次数 */
  retry_count?: number;
  /** 调用方 API Key 凭证 ID */
  api_key_id?: string;
  /** 上游返回的流水号 */
  upstream_request_id?: string;
  timestamp_ns?: string;
  event_id?: string;
  biz_fingerprint?: string;
  request_body_sha256?: string;
  response_body_sha256?: string;
  payload_stored?: boolean;
  served_by?: string;
  detail: Record<string, unknown>;
}
export interface CallMonitorResponse {
  total: number;
  page: number;
  page_size: number;
  total_pages: number;

  query_mode?: CallMonitorQueryMode | string;

  universe_size?: number;

  browse_capped?: boolean;
  data: CallMonitorItem[];
}

export type CallMonitorMode = "customer" | "upstream";

export type CallHistogramQuery = Omit<CallMonitorQuery, "page" | "page_size">;

export interface CallHistogramBucket {
  ts: number;
  calls: number;
  errors: number;
  avg_duration_ms?: number;
  p95_duration_ms?: number;
}

export interface CallHistogramResponse {
  start: number;
  end: number;
  bucket_seconds: number;
  total: number;
  errors: number;
  buckets: CallHistogramBucket[];
}

export interface CallStageQuery {
  request_id?: string;
  trace_id?: string;
}

export interface CallStageAccessRow {
  timestamp: string;
  service: string;
  target: string;
  request_id: string;
  trace_id: string;
  tenant_id?: string;
  tenant_code: string;
  supplier_code: string;
  channel_code: string;
  attempt_order: number;
  path: string;
  status_code: number;
  duration_us: number;
  upstream_service_time_us: number;
  internal_us: number;
  dependency_wait_us?: number;
  error_code: string;
  timestamp_ns?: string;
  event_id?: string;
  biz_fingerprint?: string;
  request_body_sha256?: string;
  response_body_sha256?: string;
  payload_stored?: boolean;
  served_by?: string;
}

export interface CallStageEntry {
  timestamp: string;
  service: string;
  target: string;
  request_id: string;
  attempt_order: number;
  stage_name: string;
  stage_us: number;
  status_code: number;
  error_code: string;
  error_stage: string;
  upstream_mode: string;
  result: string;
}

export interface CallStageResponse {
  calls: CallStageAccessRow[];
  stages: CallStageEntry[];
}

export interface PayloadVaultStepUpRequest {
  code: string;
}

export interface PayloadVaultStepUpResponse {
  active: boolean;
  expires_at: number;
  remaining_secs: number;
}

export interface PayloadVaultLookupRequest {
  tenant_id: string;
  product_id: string;
  timestamp_ns: string;
  request_id: string;
  event_id: string;
  attempt_order: number;
}

export interface PayloadVaultPreviewResponse {
  request_body: string;
  response_body: string;
  request_body_sha256?: string;
  response_body_sha256?: string;
  biz_fingerprint?: string;
  served_by?: string;
  truncated: boolean;
  original_bytes: number;
  omitted_base64_paths: string[];
}

export interface PayloadExportTicketResponse {
  export_ticket: string;
  expires_in_secs: number;
}

export interface PayloadExportRequest {
  export_ticket: string;
  password: string;
}
