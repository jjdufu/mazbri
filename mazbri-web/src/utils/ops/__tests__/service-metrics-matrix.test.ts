import assert from "node:assert/strict";
import { test } from "node:test";
import {
  getServiceMetricCapabilities,
  shouldFetchServiceRed,
} from "../service-metrics-matrix";

test("HTTP and protocol-native services declare RED while async/tarpc-only services hide it", () => {
  for (const svc of [
    "mazbri-gateway",
    "mazbri-mgmt",
    "mazbri-cert",
    "mazbri-analytics",
    "mazbri-bypass",
    "mazbri-auth",
  ]) {
    assert.equal(getServiceMetricCapabilities(svc).redMode, "always", svc);
    assert.equal(shouldFetchServiceRed(svc), true, svc);
  }

  assert.equal(
    getServiceMetricCapabilities("mazbri-cache").redMode,
    "on_traffic",
  );
  assert.equal(shouldFetchServiceRed("mazbri-cache"), true);

  for (const svc of [
    "mazbri-billing",
    "mazbri-ratelimit",
    "mazbri-cbpro",
    "mazbri-cbpro-ext",
  ]) {
    assert.equal(getServiceMetricCapabilities(svc).redMode, "none", svc);
    assert.equal(shouldFetchServiceRed(svc), false, svc);
  }
});

test("ratelimit and cbpro-ext do not inherit cross-service gateway or cbpro specific charts", () => {
  const rl = getServiceMetricCapabilities("mazbri-ratelimit");
  assert.deepEqual(rl.alwaysOnSpecific, []);
  assert.deepEqual(rl.sparseSpecific, []);

  const ext = getServiceMetricCapabilities("mazbri-cbpro-ext");
  assert.deepEqual(ext.alwaysOnSpecific, []);
  assert.deepEqual(ext.sparseSpecific, []);
});

test("billing separates always-on backlog gauges from sparse charge rate metrics", () => {
  const billing = getServiceMetricCapabilities("mazbri-billing");
  assert.ok(billing.alwaysOnSpecific.includes("billing_outbox_pending"));
  assert.ok(billing.alwaysOnSpecific.includes("billing_dead_letters"));
  assert.ok(billing.sparseSpecific.includes("billing_charge_items"));
  assert.ok(!billing.alwaysOnSpecific.includes("billing_charge_failures"));
});
