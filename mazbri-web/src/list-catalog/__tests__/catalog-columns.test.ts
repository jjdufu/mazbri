import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { tenantsCatalog } from "../tenants";
import {
  alertRulesCatalog,
  auditLogsCatalog,
  billsCatalog,
  channelsCatalog,
  productsCatalog,
  reconciliationCatalog,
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
});
