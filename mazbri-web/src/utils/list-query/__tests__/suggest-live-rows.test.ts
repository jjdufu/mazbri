import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { tenantsCatalog } from "@/list-catalog/tenants";
import { buildSuggestItems } from "../suggest";

const t = (key: string) => key;

describe("buildSuggestItems live table row data source", () => {
  it("extracts deduplicated candidate values from current table rows for string/code fields", () => {
    const rows = [
      { tenant_code: "ACME-01", name: "Acme Corp", enabled: true },
      { tenant_code: "BETA-02", name: "Beta Labs", enabled: false },
      { tenant_code: "ACME-01", name: "Acme Corp", enabled: true },
    ];

    const items = buildSuggestItems({
      catalog: tenantsCatalog,
      t,
      draftText: "tenant_code : ",
      rows,
    });

    const labels = items.map((i) => i.label);
    assert.deepEqual(labels, ["ACME-01", "BETA-02"]);
  });

  it("filters live table candidate values by user-typed partial prefix", () => {
    const rows = [
      { tenant_code: "ACME-01", name: "Acme Corp" },
      { tenant_code: "BETA-02", name: "Beta Labs" },
    ];

    const items = buildSuggestItems({
      catalog: tenantsCatalog,
      t,
      draftText: "name contains Beta",
      rows,
    });

    assert.equal(items.length, 1);
    assert.equal(items[0]?.label, "Beta Labs");
    assert.deepEqual(items[0]?.apply, {
      type: "set_draft",
      draft: 'name contains "Beta Labs"',
    });
  });
});
