import request from "@/utils/http";
import { API_BASE_PATH } from "@/config/api";
import type {
  CallHistogramQuery,
  CallHistogramResponse,
  CallMonitorMode,
  CallStageQuery,
  CallStageResponse,
  CallMonitorQuery,
  CallMonitorResponse,
  PayloadExportRequest,
  PayloadExportTicketResponse,
  PayloadVaultLookupRequest,
  PayloadVaultPreviewResponse,
  PayloadVaultStepUpResponse,
} from "@/types/api/call-monitor";
const BASE_PATH = `${API_BASE_PATH}/stats/calls`;
export async function fetchCustomerCallLogs(
  params: CallMonitorQuery,
  signal?: AbortSignal,
) {
  return request.get<CallMonitorResponse>({
    url: `${BASE_PATH}/customer`,
    params,
    signal,
    showErrorMessage: false,
  });
}
export async function fetchUpstreamCallLogs(
  params: CallMonitorQuery,
  signal?: AbortSignal,
) {
  return request.get<CallMonitorResponse>({
    url: `${BASE_PATH}/upstream`,
    params,
    signal,
    showErrorMessage: false,
  });
}
export async function fetchCallHistogram(
  mode: CallMonitorMode,
  params: CallHistogramQuery,
  signal?: AbortSignal,
) {
  return request.get<CallHistogramResponse>({
    url: `${BASE_PATH}/${mode}/histogram`,
    params,
    signal,
    showErrorMessage: false,
  });
}
export async function fetchCallStages(
  params: CallStageQuery,
  signal?: AbortSignal,
) {
  return request.get<CallStageResponse>({
    url: `${BASE_PATH}/stages`,
    params,
    signal,
    showErrorMessage: false,
  });
}

export async function stepUpPayloadVault(code: string) {
  return request.post<PayloadVaultStepUpResponse>({
    url: `${BASE_PATH}/payload/step-up`,
    data: { code },
    showErrorMessage: false,
  });
}

export async function fetchCallPayloadVault(
  req: PayloadVaultLookupRequest,
  signal?: AbortSignal,
) {
  return request.post<PayloadVaultPreviewResponse>({
    url: `${BASE_PATH}/payload`,
    data: req,
    signal,
    showErrorMessage: false,
  });
}

export async function createPayloadExportTicket(
  req: PayloadVaultLookupRequest,
  signal?: AbortSignal,
) {
  return request.post<PayloadExportTicketResponse>({
    url: `${BASE_PATH}/payload/export-ticket`,
    data: req,
    signal,
    showErrorMessage: false,
  });
}

export async function exportEncryptedPayloadZip(
  req: PayloadExportRequest,
  signal?: AbortSignal,
) {
  return request.post<Blob>({
    url: `${BASE_PATH}/payload/export`,
    data: req,
    responseType: "blob",
    timeout: 120_000,
    signal,
    showErrorMessage: false,
  });
}
