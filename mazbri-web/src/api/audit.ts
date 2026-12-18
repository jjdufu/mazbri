import request from "@/utils/http";
import type {
  AuditLogListResponse,
  AuditLogListQuery,
  AuditLogDetail,
} from "@/types/api/audit";
import { API_BASE_PATH, API_PATHS } from "@/config/api";
const BASE_PATH = `${API_BASE_PATH}${API_PATHS.AUDIT_LOGS}`;
export function fetchAuditLogList(
  params?: AuditLogListQuery,
  signal?: AbortSignal,
) {
  return request.get<AuditLogListResponse>({
    url: BASE_PATH,
    params,
    signal,
  });
}
export function fetchAuditLogById(id: string, signal?: AbortSignal) {
  return request.get<AuditLogDetail>({
    url: `${BASE_PATH}/${id}`,
    signal,
  });
}
export function exportAuditLogs(params?: AuditLogListQuery) {
  return request.get<string>({
    url: `${BASE_PATH}/export`,
    params,
  });
}
