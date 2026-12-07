import axios, {
  type AxiosRequestConfig,
  type AxiosResponse,
  type InternalAxiosRequestConfig,
} from "axios";
import { useAuthStore } from "@/stores/auth";
import { useLockScreenStore } from "@/stores/lockscreen";
import { ApiStatus } from "./status";
import {
  HttpError,
  createBackendHttpError,
  createSafeHttpError,
  handleError,
  showError,
  showSuccess,
} from "./error";
import {
  ensureCategory,
  isMfaStepUpCancelled,
  MfaDialogService,
} from "./mfa-dialog-service";
import {
  classifyMfaError,
  parseJsonBlob,
  shouldInterceptCategory,
  type MfaInterceptConfig,
} from "./mfa-error";
import { getMfaNotEnabledSetupPath } from "./mfa-setup-path";
import {
  isBaseResponse,
  isMgmtApiResponse,
  unwrapResponsePayload,
} from "./response";
import { $t } from "@/locales";
import type { BaseResponse } from "@/types";
import {
  isGenericUnauthorizedMessage,
  shouldAttemptSessionRefreshOn401,
} from "./auth-route-policy";

const REQUEST_TIMEOUT = 15000;
const LOGOUT_DELAY = 500;
const UNAUTHORIZED_DEBOUNCE_TIME = 3000;
const VITE_API_URL = import.meta.env?.VITE_API_URL;
const WITH_CREDENTIALS = import.meta.env?.VITE_WITH_CREDENTIALS !== "false";

let isUnauthorizedErrorShown = false;
let unauthorizedTimer: ReturnType<typeof setTimeout> | null = null;
let isRefreshing = false;
let failedQueue: Array<{
  resolve: () => void;
  reject: (error: unknown) => void;
}> = [];

interface UnauthorizedRuntimeBoundary {
  scheduleLogout: () => void;
  presentUnauthorizedError: (error: HttpError) => void;
}

function scheduleStoreLogout(): void {
  setTimeout(() => {
    void useAuthStore.getState().logOut({ skipRemote: true });
  }, LOGOUT_DELAY);
}

const defaultUnauthorizedRuntimeBoundary: UnauthorizedRuntimeBoundary = {
  scheduleLogout: scheduleStoreLogout,
  presentUnauthorizedError: (error) => showError(error, true),
};

let unauthorizedRuntimeBoundary: UnauthorizedRuntimeBoundary =
  defaultUnauthorizedRuntimeBoundary;

const CSRF_HEADER_NAME = "X-Mazbri-Requested-With";
const CSRF_HEADER_VALUE = "XMLHttpRequest";

const refreshClient = axios.create({
  timeout: REQUEST_TIMEOUT,
  baseURL: VITE_API_URL,
  withCredentials: WITH_CREDENTIALS,
  headers: {
    [CSRF_HEADER_NAME]: CSRF_HEADER_VALUE,
  },
  validateStatus: (status) => status >= 200 && status < 300,
  transformResponse: [
    (data, headers) => {
      const contentType = headers["content-type"];
      if (
        typeof contentType === "string" &&
        contentType.includes("application/json")
      ) {
        try {
          return JSON.parse(data);
        } catch {
          return data;
        }
      }
      return data;
    },
  ],
});

function processQueue(error: unknown, ok = false): void {
  failedQueue.forEach((prom) => {
    if (error) {
      prom.reject(error);
    } else if (ok) {
      prom.resolve();
    } else {
      prom.reject(error);
    }
  });
  failedQueue = [];
}

export async function refreshAccessToken(): Promise<string | null> {
  const authStore = useAuthStore.getState();
  try {
    const res = await refreshClient.post<
      | BaseResponse<{
          token?: string;
          expires_in?: number;
          refresh_expires_in?: number;
          cookie_auth?: boolean;
        }>
      | unknown
    >("/api/v1/mgmt/auth/refresh", {});
    const payload = unwrapResponsePayload<{
      token?: string;
      expires_in?: number;
      refresh_expires_in?: number;
      cookie_auth?: boolean;
    }>(
      res.data as
        | BaseResponse<{
            token?: string;
            expires_in?: number;
            refresh_expires_in?: number;
            cookie_auth?: boolean;
          }>
        | {
            token?: string;
            expires_in?: number;
            refresh_expires_in?: number;
            cookie_auth?: boolean;
          },
    );

    if (
      payload.cookie_auth ||
      payload.token ||
      typeof payload.expires_in === "number"
    ) {
      authStore.setToken(
        payload.token,
        payload.expires_in,
        undefined,
        payload.refresh_expires_in,
      );
      authStore.setLoginStatus(true);
      return payload.token || "cookie";
    }
    return null;
  } catch {
    return null;
  }
}

export function configureUnauthorizedRuntimeBoundary(
  boundary: Partial<UnauthorizedRuntimeBoundary>,
): void {
  unauthorizedRuntimeBoundary = {
    ...defaultUnauthorizedRuntimeBoundary,
    ...boundary,
  };
}

export function resetHttpRuntimeBoundaryForTest(): void {
  unauthorizedRuntimeBoundary = defaultUnauthorizedRuntimeBoundary;
  resetUnauthorizedError();
  isRefreshing = false;
  failedQueue = [];
}

export function triggerUnauthorizedFlowForTest(message?: string): HttpError {
  try {
    handleUnauthorizedError(message);
  } catch (error) {
    return error as HttpError;
  }
  throw new Error("Unauthorized flow should always throw");
}

export interface ExtendedAxiosRequestConfig extends AxiosRequestConfig {
  showErrorMessage?: boolean;
  showSuccessMessage?: boolean;
  suppressUnauthorizedToast?: boolean;
  signal?: AbortSignal;
  _mfaRetry?: boolean;
}

export function isSessionLockedPayload(data: unknown): boolean {
  if (!data || typeof data !== "object") return false;
  const rec = data as Record<string, unknown>;
  return rec.code === "SESSION_LOCKED" || rec.error === "session_locked";
}

export function isSessionLockedError(error: unknown): boolean {
  return (
    error instanceof HttpError &&
    error.code === ApiStatus.forbidden &&
    isSessionLockedPayload(error.data)
  );
}

interface MfaAwareRequestConfig
  extends InternalAxiosRequestConfig, MfaInterceptConfig {
  _retry?: boolean;
  _mfaRetry?: boolean;
}

function readContentType(headers: unknown): string {
  if (!headers || typeof headers !== "object") return "";
  const candidate = headers as { get?: (name: string) => unknown };
  if (typeof candidate.get === "function") {
    const value = candidate.get("content-type");
    if (typeof value === "string") return value;
  }
  const record = headers as Record<string, unknown>;
  const value = record["content-type"] ?? record["Content-Type"];
  return typeof value === "string" ? value : "";
}

async function hydrateJsonBlobBody(error: {
  response?: { data?: unknown; headers?: unknown };
}): Promise<void> {
  try {
    const data = error.response?.data;
    if (!(data instanceof Blob) || !error.response) return;
    const header = readContentType(error.response.headers);
    const looksJson =
      data.type.toLowerCase().includes("json") ||
      header.toLowerCase().includes("json");
    if (!looksJson) return;
    const blob = data.type.toLowerCase().includes("json")
      ? data
      : new Blob([await data.text()], { type: "application/json" });
    const parsed = await parseJsonBlob(blob);
    if (parsed !== null) {
      error.response.data = parsed;
    }
  } catch {
    // 解析失败时保留原始 Blob，交给后续普通错误处理。
  }
}

const axiosInstance = axios.create({
  timeout: REQUEST_TIMEOUT,
  baseURL: VITE_API_URL,
  withCredentials: WITH_CREDENTIALS,
  validateStatus: (status) => status >= 200 && status < 300,
  transformResponse: [
    (data, headers) => {
      const contentType = headers["content-type"];
      if (
        typeof contentType === "string" &&
        contentType.includes("application/json")
      ) {
        try {
          return JSON.parse(data);
        } catch {
          return data;
        }
      }
      return data;
    },
  ],
});

axiosInstance.interceptors.request.use(
  (request: InternalAxiosRequestConfig) => {
    request.headers.set(CSRF_HEADER_NAME, CSRF_HEADER_VALUE);
    if (
      request.data &&
      !(request.data instanceof FormData) &&
      !request.headers["Content-Type"]
    ) {
      request.headers.set("Content-Type", "application/json");
      request.data = JSON.stringify(request.data);
    }
    return request;
  },
  (error) => {
    showError(
      createSafeHttpError($t("httpMsg.requestConfigError"), ApiStatus.error),
    );
    return Promise.reject(error);
  },
);

axiosInstance.interceptors.response.use(
  (response: AxiosResponse<BaseResponse | unknown>) => {
    const payload = response.data;
    if (isBaseResponse(payload)) {
      const { code, msg } = payload;
      if (code === ApiStatus.success) return response;
      if (code === ApiStatus.unauthorized) {
        const authStore = useAuthStore.getState();
        if (
          authStore.isLogin &&
          !authStore.isLoggingOut &&
          shouldAttemptSessionRefreshOn401(response.config.url)
        ) {
          handleUnauthorizedError(msg);
        }
        throw createBackendHttpError(msg, code, {
          data: payload,
        });
      }
      throw createBackendHttpError(msg, code, {
        data: payload,
      });
    }
    if (isMgmtApiResponse(payload)) {
      if (payload.success) {
        return response;
      }
      throw createBackendHttpError(
        payload.error || payload.message,
        ApiStatus.error,
        {
          data: payload,
        },
      );
    }
    return response;
  },
  async (error) => {
    await hydrateJsonBlobBody(error);
    const originalRequest = error.config as MfaAwareRequestConfig | undefined;
    const status = error.response?.status;
    const authStore = useAuthStore.getState();
    const canRefreshSession =
      status === ApiStatus.unauthorized &&
      originalRequest !== undefined &&
      !originalRequest._retry &&
      authStore.isLogin &&
      !authStore.isLoggingOut &&
      shouldAttemptSessionRefreshOn401(originalRequest.url);

    if (!canRefreshSession && status === ApiStatus.unauthorized) {
      return Promise.reject(handleError(error));
    }

    if (canRefreshSession && originalRequest) {
      originalRequest._retry = true;
      if (isRefreshing) {
        return new Promise<void>((resolve, reject) => {
          failedQueue.push({ resolve, reject });
        }).then(() => axiosInstance(originalRequest));
      }
      isRefreshing = true;
      let refreshed: string | null = null;
      try {
        refreshed = await refreshAccessToken();
      } finally {
        isRefreshing = false;
      }
      if (refreshed) {
        processQueue(null, true);
        return axiosInstance(originalRequest);
      }
      const normalizedRefreshError = createBackendHttpError(
        undefined,
        ApiStatus.unauthorized,
        {
          displayMessage: $t("httpMsg.unauthorized"),
          handledBySessionBoundary: true,
        },
      );
      processQueue(normalizedRefreshError, false);
      handleUnauthorizedError();
    }
    if (
      status === ApiStatus.serviceUnavailable ||
      status === ApiStatus.unauthorized
    ) {
      return Promise.reject(handleError(error));
    }
    if (
      status === ApiStatus.forbidden &&
      isSessionLockedPayload(error.response?.data)
    ) {
      useLockScreenStore.getState().setLocked(true);
      const lockedError = createBackendHttpError(
        $t("lockScreen.sessionLocked"),
        ApiStatus.forbidden,
        {
          data: error.response?.data,
          handledBySessionBoundary: true,
        },
      );
      return Promise.reject(lockedError);
    }
    const classified = classifyMfaError(error.response?.data);
    if (
      status === ApiStatus.forbidden &&
      classified?.kind === "category" &&
      originalRequest &&
      shouldInterceptCategory(originalRequest)
    ) {
      try {
        await ensureCategory(classified.category);
      } catch (cause) {
        if (isMfaStepUpCancelled(cause)) return Promise.reject(cause);
        return Promise.reject(cause);
      }
      originalRequest._mfaRetry = true;
      return axiosInstance(originalRequest);
    }
    return Promise.reject(handleError(error));
  },
);

function handleUnauthorizedError(message?: string): never {
  const error = createBackendHttpError(message, ApiStatus.unauthorized, {
    displayMessage: $t("httpMsg.unauthorized"),
    handledBySessionBoundary: true,
  });
  if (!isUnauthorizedErrorShown) {
    isUnauthorizedErrorShown = true;
    unauthorizedRuntimeBoundary.scheduleLogout();
    unauthorizedTimer = setTimeout(
      resetUnauthorizedError,
      UNAUTHORIZED_DEBOUNCE_TIME,
    );
    unauthorizedRuntimeBoundary.presentUnauthorizedError(error);
    throw error;
  }
  throw error;
}

function resetUnauthorizedError(): void {
  isUnauthorizedErrorShown = false;
  if (unauthorizedTimer) clearTimeout(unauthorizedTimer);
  unauthorizedTimer = null;
}

async function request<T = unknown>(
  config: ExtendedAxiosRequestConfig,
): Promise<T> {
  if (
    ["POST", "PUT"].includes(config.method?.toUpperCase() || "") &&
    config.params &&
    !config.data
  ) {
    config.data = config.params;
    config.params = undefined;
  }
  try {
    const res = await axiosInstance.request<BaseResponse<T> | unknown>(config);
    if (isBaseResponse(res.data)) {
      if (config.showSuccessMessage && (res.data.msg || res.data.message)) {
        showSuccess((res.data.msg || res.data.message)!);
      }
      return res.data.data as T;
    }
    return unwrapResponsePayload<T>(res.data as BaseResponse<T> | T);
  } catch (error) {
    const mfaSetupPath = getMfaNotEnabledSetupPath(error);
    if (mfaSetupPath !== null) {
      void MfaDialogService.promptSetup(mfaSetupPath);
      return Promise.reject(error);
    }
    if (isMfaStepUpCancelled(error)) {
      return Promise.reject(error);
    }
    if (
      error instanceof HttpError &&
      !error.handledBySessionBoundary &&
      !error.cancelled
    ) {
      const suppress401 =
        error.code === ApiStatus.unauthorized &&
        config.suppressUnauthorizedToast === true;
      const showMsg = config.showErrorMessage !== false && !suppress401;
      const visible =
        showMsg &&
        error.code === ApiStatus.unauthorized &&
        isGenericUnauthorizedMessage(error.message)
          ? new HttpError($t("errorPolicy.auth"), error.code, {
              data: error.data,
              url: error.url,
              method: error.method,
              rawMessage: error.rawMessage,
            })
          : error;
      showError(visible, showMsg);
    }
    return Promise.reject(error);
  }
}

const api = {
  get<T>(config: ExtendedAxiosRequestConfig) {
    return request<T>({ ...config, method: "GET" });
  },
  post<T>(config: ExtendedAxiosRequestConfig) {
    return request<T>({ ...config, method: "POST" });
  },
  put<T>(config: ExtendedAxiosRequestConfig) {
    return request<T>({ ...config, method: "PUT" });
  },
  patch<T>(config: ExtendedAxiosRequestConfig) {
    return request<T>({ ...config, method: "PATCH" });
  },
  del<T>(config: ExtendedAxiosRequestConfig) {
    return request<T>({ ...config, method: "DELETE" });
  },
  request<T>(config: ExtendedAxiosRequestConfig) {
    return request<T>(config);
  },
};

export default api;
