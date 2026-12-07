import request from "@/utils/http";
import type {
  AuditLogListResponse,
  AuditLogListQuery,
  AuditLogDetail,
} from "@/types/api/audit";
import type { PasswordPolicy } from "@/types/api/settings";
import { API_BASE_PATH, API_PATHS } from "@/config/api";
const BASE_PATH = `${API_BASE_PATH}${API_PATHS.AUDIT_LOGS}`;
const SETTINGS_PATH = `${API_BASE_PATH}${API_PATHS.SETTINGS}`;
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
export interface UpdatePasswordPolicyRequest {
  min_length?: number;
  max_length?: number;
  require_uppercase?: boolean;
  require_lowercase?: boolean;
  require_digit?: boolean;
  require_special_char?: boolean;
  special_chars?: string;
  max_age_days?: number;
  warning_days?: number;
  prevent_reuse_count?: number;
  max_login_attempts?: number;
  lockout_duration_minutes?: number;
  totp_issuer?: string;
}
export function updatePasswordPolicy(data: UpdatePasswordPolicyRequest) {
  return request.put<{
    data: PasswordPolicy;
  }>({
    url: `${SETTINGS_PATH}/password-policy`,
    params: data,
    showSuccessMessage: true,
  });
}
export interface MfaSettings {
  totp_issuer: string;
  totp_digits: number;
  totp_period: number;
  backup_codes_count: number;
  updated_at?: string;
}
export interface UpdateMfaSettingsRequest {
  totp_issuer?: string;
  totp_digits?: number;
  totp_period?: number;
  backup_codes_count?: number;
}
export function fetchMfaSettings() {
  return request.get<{
    data: MfaSettings;
  }>({
    url: `${SETTINGS_PATH}/mfa`,
  });
}
export function updateMfaSettings(data: UpdateMfaSettingsRequest) {
  return request.put<{
    data: MfaSettings;
  }>({
    url: `${SETTINGS_PATH}/mfa`,
    params: data,
  });
}
