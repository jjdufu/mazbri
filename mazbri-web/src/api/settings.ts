import request from "@/utils/http";
import type {
  SystemSettings,
  UpdateSystemSettingsRequest,
  PasswordPolicy,
} from "@/types/api";
import { API_BASE_PATH, API_PATHS } from "@/config/api";
const BASE_PATH = `${API_BASE_PATH}${API_PATHS.SETTINGS}`;
const SYSTEM_SETTINGS_TTL_MS = 10_000;
let systemSettingsCache: { data: SystemSettings; at: number } | null = null;
let systemSettingsInflight: Promise<SystemSettings> | null = null;

export function resetSystemSettingsCache(): void {
  systemSettingsCache = null;
  systemSettingsInflight = null;
}

export function fetchSystemSettings(force = false): Promise<SystemSettings> {
  if (!force && systemSettingsInflight) return systemSettingsInflight;
  if (
    !force &&
    systemSettingsCache &&
    Date.now() - systemSettingsCache.at < SYSTEM_SETTINGS_TTL_MS
  ) {
    return Promise.resolve(systemSettingsCache.data);
  }
  systemSettingsInflight = request
    .get<SystemSettings>({
      url: `${BASE_PATH}/system`,
    })
    .then((data) => {
      systemSettingsCache = { data, at: Date.now() };
      return data;
    })
    .finally(() => {
      systemSettingsInflight = null;
    });
  return systemSettingsInflight;
}
export function updateSystemSettings(data: UpdateSystemSettingsRequest) {
  return request
    .put<{ message?: string }>({
      url: `${BASE_PATH}/system`,
      params: data,
    })
    .then((res) => {
      resetSystemSettingsCache();
      return res;
    });
}
export function fetchPasswordPolicy() {
  return request.get<PasswordPolicy>({
    url: `${BASE_PATH}/password-policy`,
  });
}
export interface UpdatePasswordPolicyRequest {
  min_length?: number;
  max_length?: number;
  require_uppercase?: boolean;
  require_lowercase?: boolean;
  require_digit?: boolean;
  require_special_char?: boolean;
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
    url: `${BASE_PATH}/password-policy`,
    params: data,
  });
}
export interface MfaSettings {
  totp_issuer: string;
  totp_digits: number;
  totp_period: number;
  backup_codes_count: number;
  updated_at?: string;
}
export function fetchMfaSettings() {
  return request.get<{
    data: MfaSettings;
  }>({
    url: `${BASE_PATH}/mfa`,
  });
}
