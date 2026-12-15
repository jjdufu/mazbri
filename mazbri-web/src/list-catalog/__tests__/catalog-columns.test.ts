import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  callMonitorCatalog,
  customerCallMonitorCatalog,
  upstreamCallMonitorCatalog,
} from "../call-monitor";
import {
  callbackDeliveriesCatalog,
  callbackSubscriptionsCatalog,
} from "../callbacks";
import { certificatesCatalog } from "../certificates";
import { tenantsCatalog } from "../tenants";
import {
  alertEventsCatalog,
  alertRulesCatalog,
  auditLogsCatalog,
  authorizationsCatalog,
  billsCatalog,
  channelsCatalog,
  configCenterCatalog,
  productsCatalog,
  reconciliationCatalog,
  routesCatalog,
  suppliersCatalog,
  usersCatalog,
} from "../common-resources";
import type { ResourceFilterCatalog } from "@/types/list-query";

function fieldNames(catalog: ResourceFilterCatalog): string[] {
  return catalog.fields.map((f) => f.field);
}

describe("list-catalog visible-column contract", () => {
  it("excludes hidden contact columns from tenants catalog", () => {
    const names = fieldNames(tenantsCatalog);
    assert.deepEqual(names, [
      "name",
      "tenant_id",
      "tenant_code",
      "enabled",
      "created_at",
    ]);
    assert.equal(names.includes("contact_person"), false);
    assert.equal(names.includes("contact_phone"), false);
    assert.equal(names.includes("contact_email"), false);
  });

  it("excludes non-visible columns from trimmed resource catalogs", () => {
    assert.equal(fieldNames(productsCatalog).includes("channel_code"), false);
    assert.equal(fieldNames(channelsCatalog).includes("path_prefix"), false);
    assert.equal(fieldNames(billsCatalog).includes("id"), false);
    assert.equal(fieldNames(billsCatalog).includes("created_at"), false);
    assert.equal(fieldNames(reconciliationCatalog).includes("id"), false);
    assert.equal(fieldNames(reconciliationCatalog).includes("scope_type"), false);
    assert.equal(fieldNames(reconciliationCatalog).includes("scope_id"), false);
    assert.equal(fieldNames(reconciliationCatalog).includes("created_at"), false);
    assert.equal(fieldNames(usersCatalog).includes("created_at"), false);
    assert.equal(fieldNames(auditLogsCatalog).includes("service"), false);
    assert.equal(fieldNames(auditLogsCatalog).includes("failure_reason"), false);
    assert.equal(fieldNames(auditLogsCatalog).includes("request_id"), false);
    assert.equal(fieldNames(alertRulesCatalog).includes("kind"), false);
  });

  it("keeps in_q fields strictly as a subset of declared catalog fields", () => {
    const catalogs = [
      tenantsCatalog,
      productsCatalog,
      channelsCatalog,
      billsCatalog,
      reconciliationCatalog,
      usersCatalog,
      auditLogsCatalog,
      alertRulesCatalog,
    ];
    for (const catalog of catalogs) {
      const qFields = catalog.fields.filter((f) => f.in_q).map((f) => f.field);
      assert.ok(qFields.length > 0, `${catalog.resource} should have in_q fields`);
      const all = new Set(fieldNames(catalog));
      for (const f of qFields) {
        assert.ok(all.has(f), `${catalog.resource}.${f} must exist in fields`);
      }
    }
  });

  it("includes visible latency and operational columns in aligned catalogs", () => {
    const customerFields = fieldNames(customerCallMonitorCatalog);
    assert.ok(customerFields.includes("internal_us"));
    assert.ok(customerFields.includes("upstream_service_time_us"));
    assert.equal(customerFields.includes("client_ip"), false);
    assert.equal(fieldNames(upstreamCallMonitorCatalog).includes("client_ip"), false);
    assert.equal(fieldNames(callMonitorCatalog).includes("client_ip"), false);
    assert.ok(fieldNames(callMonitorCatalog).includes("internal_us"));

    const productFields = fieldNames(productsCatalog);
    assert.ok(productFields.includes("timeout_secs"));
    assert.ok(productFields.includes("cb_pro_enabled"));

    assert.ok(fieldNames(authorizationsCatalog).includes("cb_pro_fallback"));
    assert.ok(fieldNames(suppliersCatalog).includes("upstream_type"));
    assert.ok(fieldNames(channelsCatalog).includes("cost_price"));
    assert.ok(fieldNames(callbackDeliveriesCatalog).includes("created_at"));
  });

  it("has no duplicate label_key values within any single catalog", () => {
    const allCatalogs: ResourceFilterCatalog[] = [
      callMonitorCatalog,
      customerCallMonitorCatalog,
      upstreamCallMonitorCatalog,
      callbackSubscriptionsCatalog,
      callbackDeliveriesCatalog,
      certificatesCatalog,
      tenantsCatalog,
      productsCatalog,
      suppliersCatalog,
      channelsCatalog,
      authorizationsCatalog,
      billsCatalog,
      reconciliationCatalog,
      usersCatalog,
      routesCatalog,
      configCenterCatalog,
      auditLogsCatalog,
      alertEventsCatalog,
      alertRulesCatalog,
    ];
    for (const catalog of allCatalogs) {
      const seen = new Set<string>();
      for (const field of catalog.fields) {
        assert.equal(
          seen.has(field.label_key),
          false,
          `${catalog.resource} has duplicate label_key ${field.label_key} on field ${field.field}`,
        );
        seen.add(field.label_key);
      }
    }
  });
});
