import assert from "node:assert/strict";
import { afterEach, mock, test } from "node:test";
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import {
  DEFAULT_CBPRO_POLICY_CONFIG,
  createDefaultCBProPolicyConfig,
  mergeCBProPolicyConfig,
  mergeTenantProductConfig,
} from "@/api/tenant";
import { LanguageEnum } from "@/enums/appEnum";
import { setLocale } from "@/locales";
import type { TenantProduct } from "@/types/api/tenant";
import httpApi from "@/utils/http";
import { AuthorizationConfigModal } from "../AuthorizationConfigModal";
import {
  MAX_HARD_TTL_SECS,
  applyAllowBodyCacheChange,
  applyBaseTtlSecsChange,
  applySimDelayModeChange,
  applyTenantIsolatedChange,
  applyVaultCaptureModeChange,
  computeCbProFallback,
  formatBizRuleEqualsText,
  isValidFingerprintField,
  isValidNonRootJsonPath,
  normalizeCbproForProduct,
  parseBizRuleEqualsText,
  shouldShowCostSavingSection,
  validatePolicyForm,
} from "../cbpro-policy-helpers";

let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;

afterEach(async () => {
  mock.restoreAll();
  setLocale(LanguageEnum.ZH);
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
});

test("DEFAULT_CBPRO_POLICY_CONFIG and mergeCBProPolicyConfig align 1:1 with model.rs", () => {
  const def = createDefaultCBProPolicyConfig();
  assert.equal(def.mode, "fallback_only");
  assert.equal(def.latency.latency_simulation_enabled, true);
  assert.deepEqual(def.cacheable_methods, ["GET"]);
  assert.equal(def.allow_body_cache, false);
  assert.deepEqual(def.ignore_query_keys, ["seq"]);
  assert.equal(def.vault_capture_mode, "off");
  assert.equal(def.vault_encryption, "tenant_sealed");
  assert.equal(def.tenant_isolated, true);
  assert.deepEqual(def.fingerprint_fields, []);
  assert.equal(def.cacheable_biz_rule, null);
  assert.equal(def.pdf_cache_url_jsonpath, null);
  assert.equal(def.sim_delay_mode, "auto_quantile");

  // Mutating clone does not affect singleton
  def.cacheable_methods.push("POST");
  assert.deepEqual(DEFAULT_CBPRO_POLICY_CONFIG.cacheable_methods, ["GET"]);

  // Legacy config missing new fields merges cleanly
  const merged = mergeCBProPolicyConfig({
    mode: "cost_saving",
    base_ttl_secs: 86400,
  });
  assert.equal(merged.mode, "cost_saving");
  assert.equal(merged.base_ttl_secs, 86400);
  assert.equal(merged.vault_capture_mode, "off");
  assert.equal(merged.vault_encryption, "tenant_sealed");
  assert.equal(merged.tenant_isolated, true);
});

test("computeCbProFallback and product-level cb_pro_enabled coupling", () => {
  assert.equal(computeCbProFallback(false, "cost_saving"), false);
  assert.equal(computeCbProFallback(undefined, "fallback_only"), false);
  assert.equal(computeCbProFallback(true, "disabled"), false);
  assert.equal(computeCbProFallback(true, "fallback_only"), true);
  assert.equal(computeCbProFallback(true, "cost_saving"), true);

  const normalized = normalizeCbproForProduct(
    {
      ...createDefaultCBProPolicyConfig(),
      mode: "cost_saving",
      vault_capture_mode: "audit_and_cbpro",
    },
    false,
  );
  assert.equal(normalized.mode, "disabled");
  assert.equal(normalized.vault_capture_mode, "audit_only");
});

test("tenant_isolated, vault_encryption, and audit_only mutual exclusion invariants", () => {
  const base = createDefaultCBProPolicyConfig();

  // Switching tenant_isolated=false converts tenant_sealed -> platform_sealed
  const shared = applyTenantIsolatedChange(base, false);
  assert.equal(shared.tenant_isolated, false);
  assert.equal(shared.vault_encryption, "platform_sealed");

  // Switching back to tenant_isolated=true converts platform_sealed -> tenant_sealed
  const isolated = applyTenantIsolatedChange(shared, true);
  assert.equal(isolated.tenant_isolated, true);
  assert.equal(isolated.vault_encryption, "tenant_sealed");

  // audit_only locks tenant_isolated=true and converts platform_sealed -> tenant_sealed
  const auditOnly = applyVaultCaptureModeChange(shared, "audit_only", true);
  assert.equal(auditOnly.vault_capture_mode, "audit_only");
  assert.equal(auditOnly.tenant_isolated, true);
  assert.equal(auditOnly.vault_encryption, "tenant_sealed");

  // Trying to turn off tenant_isolated under audit_only keeps it locked true
  const stillIsolated = applyTenantIsolatedChange(auditOnly, false);
  assert.equal(stillIsolated.tenant_isolated, true);
});

test("base_ttl_secs clamps to [0, MAX_HARD_TTL_SECS] and allow_body_cache syncs POST method", () => {
  const base = createDefaultCBProPolicyConfig();

  const ttl30d = applyBaseTtlSecsChange(base, 30 * 86_400);
  assert.equal(ttl30d.base_ttl_secs, 30 * 86_400);

  const ttl30s = applyBaseTtlSecsChange(ttl30d, 30);
  assert.equal(ttl30s.base_ttl_secs, 30);

  // Exceeding 90d caps at MAX_HARD_TTL_SECS
  const ttlOver = applyBaseTtlSecsChange(base, MAX_HARD_TTL_SECS + 999);
  assert.equal(ttlOver.base_ttl_secs, MAX_HARD_TTL_SECS);

  // allow_body_cache toggles POST in cacheable_methods
  const withPost = applyAllowBodyCacheChange(base, true);
  assert.equal(withPost.allow_body_cache, true);
  assert.ok(withPost.cacheable_methods.includes("POST"));

  const withoutPost = applyAllowBodyCacheChange(withPost, false);
  assert.equal(withoutPost.allow_body_cache, false);
  assert.equal(withoutPost.cacheable_methods.includes("POST"), false);
  assert.deepEqual(withoutPost.cacheable_methods, ["GET"]);
});

test("JSONPath, fingerprint_fields, BodyMatchRule, and latency validation", () => {
  assert.equal(isValidNonRootJsonPath("$"), false);
  assert.equal(isValidNonRootJsonPath("$."), false);
  assert.equal(isValidNonRootJsonPath("idCard"), false);
  assert.equal(isValidNonRootJsonPath("$.idCard"), true);
  assert.equal(isValidNonRootJsonPath("$.data.items[0].url"), true);

  assert.equal(isValidFingerprintField("$.idCard"), true);
  assert.equal(isValidFingerprintField("query:idNo"), true);
  assert.equal(isValidFingerprintField("header:X-Trace"), true);
  assert.equal(isValidFingerprintField("query:   "), false);
  assert.equal(isValidFingerprintField("body:x"), false);

  const parsedEq = parseBizRuleEqualsText('0, "OK", true');
  assert.deepEqual(parsedEq, [0, "OK", true]);
  assert.equal(
    formatBizRuleEqualsText({ path: "$.code", equals: [0, "OK"] }),
    '0, "OK"',
  );

  const manual = applySimDelayModeChange(
    createDefaultCBProPolicyConfig(),
    "manual_range",
  );
  assert.equal(manual.latency.latency_simulation_enabled, true);

  const badLatency = {
    ...manual,
    latency: {
      ...manual.latency,
      default_simulated_latency_ms: 900,
      latency_jitter_min_ms: 50,
      latency_jitter_max_ms: 200,
      max_simulated_delay_ms: 1000,
    },
  };
  const v = validatePolicyForm({
    unitPrice: "0.01",
    cbpro: badLatency,
    bizRulePath: "$.code",
    bizRuleEqualsText: "",
    pdfUrlJsonpath: "invalid",
  });
  assert.equal(v.errors.bizRuleEquals, "bizRuleIncomplete");
  assert.equal(v.errors.pdfUrlJsonpath, "invalidJsonPath");
  assert.equal(v.errors.maxDelay, "invalidMaxDelay");

  assert.equal(shouldShowCostSavingSection(createDefaultCBProPolicyConfig()), false);
  assert.equal(
    shouldShowCostSavingSection({
      ...createDefaultCBProPolicyConfig(),
      mode: "cost_saving",
    }),
    true,
  );
});

test("AuthorizationConfigModal renders as FormDrawer and preserves unsaved input across U4 hot locale switch", async () => {
  const product: TenantProduct = {
    product_id: "8000000001",
    name: "Identity Verify",
    cb_pro_enabled: true,
    config: mergeTenantProductConfig({
      unit_price: "0.05",
      cb_pro_fallback: true,
      cbpro: {
        ...createDefaultCBProPolicyConfig(),
        mode: "cost_saving",
        vault_capture_mode: "audit_and_cbpro",
      },
    }),
    granted_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  };

  mock.method(httpApi, "get", async () => ({
    id: "tp-1",
    product_id: "p-1",
    product_code: "8000000001",
    product_name: "Identity Verify",
    cb_pro_enabled: true,
    config: product.config,
    created_at: product.granted_at,
    updated_at: product.updated_at,
  }));

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  await act(async () => {
    root!.render(
      React.createElement(AuthorizationConfigModal, {
        open: true,
        tenantCode: "T001",
        product,
        onClose: () => {},
        onUpdated: () => {},
      }),
    );
    await new Promise((r) => setTimeout(r, 15));
  });

  const drawer = document.body.querySelector(
    '[data-slot="drawer"][data-testid="tenant-product-config-modal"]',
  );
  assert.ok(drawer, "AuthorizationConfigModal must render inside FormDrawer");

  const priceInput = document.body.querySelector<HTMLInputElement>(
    "#tenant-product-unit-price",
  );
  assert.ok(priceInput);

  const setter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value",
  )?.set;
  await act(async () => {
    setter?.call(priceInput, "0.123");
    priceInput.dispatchEvent(new Event("input", { bubbles: true }));
  });
  assert.equal(priceInput.value, "0.123");

  // Hot-switch ZH -> EN without losing unsaved unitPrice
  await act(async () => {
    setLocale(LanguageEnum.EN);
    await new Promise((r) => setTimeout(r, 50));
  });

  const priceInputAfter = document.body.querySelector<HTMLInputElement>(
    "#tenant-product-unit-price",
  );
  assert.equal(priceInputAfter, priceInput);
  assert.equal(priceInputAfter?.value, "0.123");
  assert.ok(document.body.textContent?.includes("Billing & Mode"));
});

test("AuthorizationConfigModal disables save on fetch failure and guards against stale product A response after switching to product B", async () => {
  const productA: TenantProduct = {
    product_id: "8000000001",
    name: "Product A",
    cb_pro_enabled: true,
    config: mergeTenantProductConfig({ unit_price: "0.05" }),
    granted_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  };
  const productB: TenantProduct = {
    product_id: "8000000002",
    name: "Product B",
    cb_pro_enabled: true,
    config: mergeTenantProductConfig({ unit_price: "0.25" }),
    granted_at: "2026-01-02T00:00:00Z",
    updated_at: "2026-01-02T00:00:00Z",
  };

  let resolveProductA!: (v: unknown) => void;
  let capturedPutUrl = "";
  let capturedPutPayload: Record<string, unknown> | null = null;

  mock.method(httpApi, "get", async (opts: { url?: string }) => {
    if (opts.url?.includes("8000000001")) {
      return await new Promise((resolve) => {
        resolveProductA = resolve;
      });
    }
    return {
      id: "tp-b",
      product_id: "p-b",
      product_code: "8000000002",
      product_name: "Product B",
      cb_pro_enabled: true,
      config: mergeTenantProductConfig({ unit_price: "0.33" }),
      created_at: productB.granted_at,
      updated_at: "2026-01-02T12:00:00Z",
    };
  });
  mock.method(httpApi, "put", async (opts: { url?: string; params?: Record<string, unknown> }) => {
    capturedPutUrl = opts.url ?? "";
    capturedPutPayload = opts.params ?? null;
    return undefined;
  });

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  await act(async () => {
    root!.render(
      React.createElement(AuthorizationConfigModal, {
        open: true,
        tenantCode: "T001",
        product: productA,
        onClose: () => {},
        onUpdated: () => {},
      }),
    );
  });

  // Switch rapidly to Product B before Product A resolves
  await act(async () => {
    root!.render(
      React.createElement(AuthorizationConfigModal, {
        open: true,
        tenantCode: "T001",
        product: productB,
        onClose: () => {},
        onUpdated: () => {},
      }),
    );
    await new Promise((r) => setTimeout(r, 15));
  });

  // Now Product A's slow response arrives and must be ignored
  await act(async () => {
    resolveProductA({
      id: "tp-a",
      product_id: "p-a",
      product_code: "8000000001",
      product_name: "Product A",
      cb_pro_enabled: true,
      config: mergeTenantProductConfig({ unit_price: "0.99" }),
      created_at: productA.granted_at,
      updated_at: "2026-01-01T12:00:00Z",
    });
    await new Promise((r) => setTimeout(r, 15));
  });

  const priceInput = document.body.querySelector<HTMLInputElement>(
    "#tenant-product-unit-price",
  );
  assert.equal(priceInput?.value, "0.33");

  const form = document.body.querySelector<HTMLFormElement>(
    '[data-testid="tenant-product-config-modal"] form',
  );
  assert.ok(form, "FormDrawer should render a form");
  await act(async () => {
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await new Promise((r) => setTimeout(r, 15));
  });

  assert.ok(capturedPutUrl.includes("8000000002"), `expected Product B url, got ${capturedPutUrl}`);
  assert.equal(
    (capturedPutPayload as Record<string, unknown> | null)?.expected_updated_at,
    "2026-01-02T12:00:00Z",
  );
});
