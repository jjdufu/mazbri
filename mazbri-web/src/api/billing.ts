import request from "@/utils/http";
import type {
  BillDetailResponse,
  BillListResponse,
  BillListQuery,
  GenerateBillRequest,
  GenerateBillResponse,
} from "@/types/api/billing";
import { API_BASE_PATH, API_PATHS } from "@/config/api";

export interface ListRequestOptions {
  showErrorMessage?: boolean;
  signal?: AbortSignal;
}

export async function fetchBillList(
  params?: BillListQuery,
  options?: ListRequestOptions,
) {
  return request.get<BillListResponse>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills`,
    params,
    showErrorMessage: options?.showErrorMessage ?? false,
    signal: options?.signal,
  });
}
export async function fetchBillById(
  id: string,
  signal?: AbortSignal,
): Promise<BillDetailResponse> {
  return request.get<BillDetailResponse>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills/${id}`,
    showErrorMessage: false,
    signal,
  });
}
export async function deleteBill(id: string) {
  await request.del<void>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills/${id}`,
    showSuccessMessage: true,
  });
}

export interface ReconciliationDiscrepancy {
  id: string;
  reconciliation_date: string;
  scope_type: string;
  scope_id: string;
  billable_call_count: number;
  gateway_call_count: number;
  upstream_preagg_call_count: number;
  discrepancy_ratio: string;
  status: "ok" | "flagged" | "error" | "acknowledged" | "resolved";
  details?: Record<string, unknown> | null;
  resolution_note?: string | null;
  resolved_at?: string | null;
  resolved_by?: string | null;
  created_at: string;
}

export interface ReconciliationDiscrepancyListQuery {
  from?: string;
  to?: string;
  status?: string;
  scope_type?: string;
  scope_id?: string;

  q?: string;

  filters?: string;
  page?: number;
  page_size?: number;
}

export interface ReconciliationDiscrepancyListResponse {
  items: ReconciliationDiscrepancy[];
  total: number;
  page: number;
  page_size: number;
  total_pages: number;
}

export interface ReconciliationAuditResult {
  discrepancy_id: string;
  reconciliation_date: string;
  scope_type: string;
  scope_id: string;
  billable_call_count: number;
  gateway_call_count: number;
  upstream_preagg_call_count: number;
  error?: string | null;
  loss_ratio: string;
  loss_ratio_threshold: string;
  status: string;
}
export function generateBill(data: GenerateBillRequest) {
  return request.post<GenerateBillResponse>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills/generate`,
    data,
    showSuccessMessage: false,
    showErrorMessage: false,
  });
}

export function generateBillAsync(data: GenerateBillRequest) {
  return request.post<{ bill_id: string; total_channels?: number; total_calls?: number; total_amount?: string }>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills/generate-async`,
    data,
    showSuccessMessage: false,
    showErrorMessage: false,
  });
}

export function runReconciliationAudit(data: {
  reconciliation_date: string;
  scope_type?: string;
  scope_id?: string;
}) {
  return request.post<ReconciliationAuditResult>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/reconciliation/audit`,
    data,
  });
}

export function fetchReconciliationDiscrepancies(
  params?: ReconciliationDiscrepancyListQuery,
  signal?: AbortSignal,
) {
  return request.get<ReconciliationDiscrepancyListResponse>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/reconciliation/discrepancies`,
    params,
    signal,
  });
}


export interface ReconciliationSchedule {
  enabled: boolean;
  interval_secs: number;
  use_previous_day: boolean;
}

export interface ReconciliationAlert {
  on_flagged: boolean;
  webhook_url: string;
}

export interface ReconciliationSources {
  include_amount_recon: boolean;
}

export interface ReconciliationSettings {
  schedule: ReconciliationSchedule;
  alert: ReconciliationAlert;
  sources: ReconciliationSources;
  loss_ratio_threshold: number;
  default_scope_type: string;
  default_scope_id: string;
  warn_on_open_discrepancies_before_bill: boolean;
  last_scheduled_run_at?: string | null;
}

export type UpdateReconciliationSettingsRequest = Omit<
  ReconciliationSettings,
  "last_scheduled_run_at"
>;

export function fetchReconciliationSettings(signal?: AbortSignal) {
  return request.get<ReconciliationSettings>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/reconciliation/settings`,
    signal,
  });
}

export function updateReconciliationSettings(
  data: UpdateReconciliationSettingsRequest,
) {
  return request.put<ReconciliationSettings>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/reconciliation/settings`,
    data,
    showSuccessMessage: true,
  });
}

export function updateReconciliationDiscrepancy(
  id: string,
  data: { status: "acknowledged" | "resolved"; resolution_note?: string },
) {
  return request.patch<ReconciliationDiscrepancy>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/reconciliation/discrepancies/${id}`,
    data,
    showSuccessMessage: true,
  });
}


export async function deleteReconciliationDiscrepancy(id: string) {
  await request.del<{ id: string; message: string }>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/reconciliation/discrepancies/${id}`,
    showSuccessMessage: true,
  });
}


export interface BillAdjustment {
  id: string;
  bill_id?: string | null;
  tenant_id?: string | null;
  adjustment_type: string;
  amount: string;
  reason: string;
  reference_period_start: string;
  reference_period_end: string;
  status: "posted" | "void" | string;
  operator_id?: string | null;
  created_at: string;
}

export function fetchBillAdjustments(billId: string, signal?: AbortSignal) {
  return request.get<{ items: BillAdjustment[] }>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills/${billId}/adjustments`,
    signal,
  });
}

export function createBillAdjustment(
  billId: string,
  data: { adjustment_type: string; amount: string; reason: string },
) {
  return request.post<BillAdjustment>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills/${billId}/adjustments`,
    data,
    showSuccessMessage: true,
  });
}

export function voidBillAdjustment(adjustmentId: string) {
  return request.post<BillAdjustment>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/adjustments/${adjustmentId}/void`,
    showSuccessMessage: true,
  });
}

export function updateBillStatus(
  id: string,
  status: "pending" | "processing" | "paid" | "overdue" | "cancelled",
) {
  return request.post<BillDetailResponse>({
    url: `${API_BASE_PATH}${API_PATHS.BILLING}/bills/${id}/status`,
    data: { status },
    showSuccessMessage: true,
  });
}

