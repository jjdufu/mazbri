/**
 * Workbench 鉴权矩阵：会话 / 换票 / 注入凭证。
 *
 * 与业务体加解密的边界：
 * - 本模块只管 auth.profile 与 sign_form 等凭证字段；
 * - 业务体 order / 算法 / 槽位由 `cryptoProfileHelpers` → `egress.crypto` 负责；
 * - 禁止在此再挂一套 HMAC/算法下拉，避免与 CryptoProfileEditor 双 UI。
 */
export type AuthFlowLike = {
  credentials: { key: string; value: string }[];
  method: string;
  token_jsonpath: string;
  expiry_jsonpath: string;
  inject_to: string;
  inject_value_format: string;
  jwt?: { algorithm: string; ttl_secs: number; claims_tpl: string; kid: string };
  digest?: { algorithm: string; realm: string };
  aws?: { region: string; service: string };
  hawk?: { algorithm: string; ext: string };
};

export const AUTH_PROFILES = [
  "none",
  "api_key",
  "oauth_cc_form",
  "gettoken",
  "basic",
  "sign_form",
  "grpc_metadata",
  "bearer",
  "jwt",
  "digest",
  "aws_sigv4",
  "hawk",
] as const;

export const AUTH_PICKER_IDS = ["inherit", "skip", ...AUTH_PROFILES] as const;

export type AuthPickerId = (typeof AUTH_PICKER_IDS)[number];
export type AuthProfileId = (typeof AUTH_PROFILES)[number];

export type AuthFieldGroup =
  | "empty"
  | "basic"
  | "api_key"
  | "ticket"
  | "sign_form"
  | "grpc_metadata"
  | "bearer"
  | "jwt"
  | "digest"
  | "aws_sigv4"
  | "hawk";

export function authFieldGroup(picker: AuthPickerId): AuthFieldGroup {
  switch (picker) {
    case "none":
    case "inherit":
    case "skip":
      return "empty";
    case "basic":
      return "basic";
    case "api_key":
      return "api_key";
    case "oauth_cc_form":
    case "gettoken":
      return "ticket";
    case "sign_form":
      return "sign_form";
    case "grpc_metadata":
      return "grpc_metadata";
    case "bearer":
      return "bearer";
    case "jwt":
      return "jwt";
    case "digest":
      return "digest";
    case "aws_sigv4":
      return "aws_sigv4";
    case "hawk":
      return "hawk";
    default:
      return "empty";
  }
}

export function sessionProfileLabel(profile: string | undefined | null): string {
  const p = String(profile || "").trim();
  if (!p || p === "none" || p === "skip") return "";
  return p;
}

export function isSessionHttpAuthActive(
  flowEnabled: boolean,
  sessionProfile?: string | null,
): boolean {
  if (!flowEnabled) return false;
  if (sessionProfile === undefined) return true;
  return Boolean(sessionProfileLabel(sessionProfile));
}

export function visibleAuthPickers(
  flowEnabled: boolean,
  sessionProfile?: string | null,
): AuthPickerId[] {
  const active = isSessionHttpAuthActive(flowEnabled, sessionProfile);
  return AUTH_PICKER_IDS.filter((id) => {
    if (id === "inherit" || id === "skip") return active;
    if (id === "none") return !active;
    return true;
  });
}

export function authPickerFromState(
  profile: string | undefined | null,
  flowEnabled: boolean,
  sessionProfile?: string | null,
): AuthPickerId {
  const active = isSessionHttpAuthActive(flowEnabled, sessionProfile);
  const p = String(profile || "none").trim() || "none";
  if (p === "skip") return active ? "skip" : "none";
  if (p === "none") return active ? "inherit" : "none";
  if ((AUTH_PROFILES as readonly string[]).includes(p) && p !== "none") {
    return p as AuthPickerId;
  }
  return active ? "inherit" : "none";
}

export function authProfileFromPicker(picker: AuthPickerId): string {
  if (picker === "inherit" || picker === "none") return "none";
  if (picker === "skip") return "skip";
  return picker;
}

export function ensureCredentialKeys(
  flow: AuthFlowLike,
  keys: string[],
): void {
  if (!Array.isArray(flow.credentials)) flow.credentials = [];
  for (const key of keys) {
    if (!flow.credentials.some((c) => c.key === key)) {
      flow.credentials.push({ key, value: "" });
    }
  }
}

export function credValue(flow: AuthFlowLike, key: string): string {
  const row = (flow.credentials || []).find((c) => c.key === key);
  return row ? String(row.value ?? "") : "";
}

export function setCredValue(flow: AuthFlowLike, key: string, value: string): void {
  ensureCredentialKeys(flow, [key]);
  const row = flow.credentials.find((c) => c.key === key);
  if (row) row.value = value;
}

export function namedKeysForPicker(picker: AuthPickerId): string[] {
  switch (picker) {
    case "basic":
    case "digest":
      return ["username", "password"];
    case "api_key":
      return ["api_key"];
    case "oauth_cc_form":
      return ["client_id", "client_secret"];
    case "gettoken":
      return ["app_id", "secret"];
    case "sign_form":
      return ["app_id", "client_secret"];
    case "grpc_metadata":
      return ["api_key", "secret"];
    case "bearer":
      return ["token"];
    case "jwt":
      return ["jwt_secret", "jwt_private_key"];
    case "aws_sigv4":
      return ["access_key_id", "secret_access_key", "session_token"];
    case "hawk":
      return ["hawk_id", "hawk_key"];
    default:
      return [];
  }
}

export function pruneUnusedEmptyCredentials(
  flow: AuthFlowLike,
  prevKeys: readonly string[],
  keepKeys: readonly string[],
): void {
  if (!Array.isArray(flow.credentials) || !prevKeys.length) return;
  const removable = new Set(prevKeys);
  const keep = new Set(keepKeys);
  flow.credentials = flow.credentials.filter((row) => {
    const key = String(row.key || "").trim();
    if (!removable.has(key) || keep.has(key)) return true;
    return Boolean(String(row.value ?? "").trim());
  });
}

export function applyPickerDefaults(picker: AuthPickerId, flow: AuthFlowLike): void {
  ensureCredentialKeys(flow, namedKeysForPicker(picker));
  const leavingGrpcMetadata =
    picker !== "grpc_metadata" && String(flow.inject_to || "").trim() === "metadata";
  if (leavingGrpcMetadata) {
    flow.inject_to = "header";
  }
  if (picker === "oauth_cc_form") {
    if (!String(flow.method || "").trim()) flow.method = "POST";
    if (!String(flow.token_jsonpath || "").trim()) flow.token_jsonpath = "$.access_token";
    if (!String(flow.expiry_jsonpath || "").trim()) flow.expiry_jsonpath = "$.expires_in";
    if (!String(flow.inject_to || "").trim()) flow.inject_to = "header";
    if (
      !String(flow.inject_value_format || "").trim() ||
      (leavingGrpcMetadata && String(flow.inject_value_format).trim() === "{}")
    ) {
      flow.inject_value_format = "Bearer {}";
    }
  }
  if (picker === "gettoken") {
    if (!String(flow.method || "").trim()) flow.method = "GET";
    if (!String(flow.token_jsonpath || "").trim()) flow.token_jsonpath = "$.token";
    if (!String(flow.inject_to || "").trim()) flow.inject_to = "header";
    if (
      !String(flow.inject_value_format || "").trim() ||
      (leavingGrpcMetadata && String(flow.inject_value_format).trim() === "{}")
    ) {
      flow.inject_value_format = "Bearer {}";
    }
  }
  if (picker === "api_key" || picker === "bearer" || picker === "jwt") {
    if (!String(flow.inject_to || "").trim()) flow.inject_to = "header";
    if (
      !String(flow.inject_value_format || "").trim() ||
      (leavingGrpcMetadata && String(flow.inject_value_format).trim() === "{}")
    ) {
      flow.inject_value_format = "Bearer {}";
    }
  }
  if (picker === "grpc_metadata") {
    flow.inject_to = "metadata";
    if (!String(flow.inject_value_format || "").trim()) flow.inject_value_format = "{}";
  }
  if (picker === "jwt") {
    if (!flow.jwt) flow.jwt = { algorithm: "HS256", ttl_secs: 300, claims_tpl: '{"sub":"mazbri"}', kid: "" };
    if (!flow.jwt.algorithm) flow.jwt.algorithm = "HS256";
  }
  if (picker === "digest") {
    if (!flow.digest) flow.digest = { algorithm: "MD5", realm: "" };
  }
  if (picker === "aws_sigv4") {
    if (!flow.aws) flow.aws = { region: "", service: "" };
  }
  if (picker === "hawk") {
    if (!flow.hawk) flow.hawk = { algorithm: "sha256", ext: "" };
  }
}

export type AuthSpecDraft = Record<string, unknown>;

function emptyStr(v: unknown): boolean {
  return v == null || String(v).trim() === "";
}

export function sanitizeAuthSpec(spec: AuthSpecDraft | null | undefined): AuthSpecDraft | null {
  if (!spec || typeof spec !== "object") return null;
  const profile = String(spec.profile || "none").trim() || "none";
  if (profile === "none" || profile === "") return null;
  const out: AuthSpecDraft = { profile };
  if (profile === "skip") {
    if (spec.invalidation && typeof spec.invalidation === "object") {
      out.invalidation = spec.invalidation;
    }
    return out;
  }
  const copyIf = (key: string) => {
    if (spec[key] != null && !emptyStr(spec[key])) out[key] = spec[key];
  };
  switch (profile) {
    case "basic":
      if (spec.headers && typeof spec.headers === "object") out.headers = spec.headers;
      break;
    case "api_key":
    case "bearer":
      if (spec.inject) out.inject = spec.inject;
      if (spec.credential_keys) out.credential_keys = spec.credential_keys;
      break;
    case "oauth_cc_form":
    case "gettoken":
      copyIf("token_path");
      copyIf("token_url");
      copyIf("token_method");
      copyIf("token_jsonpath");
      copyIf("expiry_jsonpath");
      copyIf("request_body_tpl");
      if (spec.headers) out.headers = spec.headers;
      if (spec.inject) out.inject = spec.inject;
      if (spec.credential_keys) out.credential_keys = spec.credential_keys;
      break;
    case "sign_form":
      break;
    case "grpc_metadata": {
      const inject = (spec.inject && typeof spec.inject === "object"
        ? { ...(spec.inject as Record<string, unknown>) }
        : {}) as Record<string, unknown>;
      inject.to = "metadata";
      out.inject = inject;
      break;
    }
    case "jwt":
      if (spec.jwt) out.jwt = spec.jwt;
      if (spec.inject) out.inject = spec.inject;
      break;
    case "digest":
      if (spec.digest) out.digest = spec.digest;
      break;
    case "aws_sigv4":
      if (spec.aws) out.aws = spec.aws;
      break;
    case "hawk":
      if (spec.hawk) out.hawk = spec.hawk;
      break;
    default:
      return { ...spec, profile };
  }
  // 渠道级认证失效规则与 profile 无关，原样保留，由后端按适配器校验。
  if (spec.invalidation && typeof spec.invalidation === "object") {
    out.invalidation = spec.invalidation;
  }
  return out;
}

export function usesTicket(profile: string): boolean {
  return profile === "oauth_cc_form" || profile === "gettoken";
}

export const INJECT_TO_OPTIONS = ["header", "query", "metadata", "first_frame"] as const;
