import request from "@/utils/http";
import { API_BASE_PATH } from "@/config/api";
import type {
  TraceBillingRow,
  TraceDetail,
  TraceSearchQuery,
  TraceSearchResponse,
  TraceServiceCount,
} from "@/types/api/traces";

const BASE_PATH = `${API_BASE_PATH}/stats/traces`;

export function searchTraces(params: TraceSearchQuery) {
  return request.get<TraceSearchResponse>({
    url: `${BASE_PATH}/search`,
    params,
    showErrorMessage: false,
  });
}

export function fetchTrace(
  traceId: string,
  params: { start?: number; end?: number } = {},
  signal?: AbortSignal,
) {
  return request.get<TraceDetail>({
    url: `${BASE_PATH}/${traceId}`,
    params,
    signal,
    showErrorMessage: false,
  });
}


export interface TraceBillingQueryOptions {
  tenantIds?: string[];
  start?: number;
  end?: number;
}

export function fetchTraceBilling(
  requestIds: string[],
  signal?: AbortSignal,
  options?: TraceBillingQueryOptions,
) {
  const params: Record<string, string | number> = {
    request_ids: requestIds.join(","),
  };
  if (options?.tenantIds && options.tenantIds.length > 0) {
    params.tenant_ids = options.tenantIds.join(",");
  }
  if (options?.start !== undefined && options?.end !== undefined) {
    params.start = options.start;
    params.end = options.end;
  }
  return request.get<TraceBillingRow[]>({
    url: `${BASE_PATH}/billing`,
    params,
    signal,
    showErrorMessage: false,
  });
}

export function fetchTraceServices(params: {
  start?: number;
  end?: number;
}) {
  return request.get<TraceServiceCount[]>({
    url: `${BASE_PATH}/services`,
    params,
    showErrorMessage: false,
  });
}
