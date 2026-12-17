import assert from "node:assert/strict";
import { test } from "node:test";
import {
  ALERTS_PATH,
  INFRA_PATH,
  PIPELINE_PATH,
  TRACE_DETAIL_BASE_PATH,
  TRAFFIC_PATH,
  buildAlertsRoute,
  buildCallsRoute,
  buildInfraRoute,
  buildPipelineRoute,
  buildTraceSearchRoute,
} from "../opsRoutes";

test("opsRoutes re-exports split IA parent paths", () => {
  assert.equal(INFRA_PATH, "/ops/infra");
  assert.equal(PIPELINE_PATH, "/ops/pipeline");
  assert.equal(ALERTS_PATH, "/ops/alerts");
  assert.equal(TRAFFIC_PATH, "/ops/traffic");
  assert.equal(TRACE_DETAIL_BASE_PATH, "/ops/traces");
});

test("opsRoutes builders write ?tab= and ?service= for deep links", () => {
  assert.deepEqual(buildInfraRoute({ tab: "nodes", service: "gateway" }), {
    path: INFRA_PATH,
    query: { tab: "nodes", service: "gateway" },
  });
  assert.deepEqual(buildInfraRoute({ tab: "hosts" }), {
    path: INFRA_PATH,
    query: { tab: "hosts" },
  });
  assert.deepEqual(buildPipelineRoute({ tab: "billing" }), {
    path: PIPELINE_PATH,
    query: { tab: "billing" },
  });
  assert.deepEqual(buildAlertsRoute({ tab: "rules" }), {
    path: ALERTS_PATH,
    query: { tab: "rules" },
  });
  assert.deepEqual(buildCallsRoute({ tab: "upstream" }), {
    path: TRAFFIC_PATH,
    query: { tab: "upstream" },
  });
  assert.deepEqual(buildTraceSearchRoute(), {
    path: TRAFFIC_PATH,
    query: { tab: "traces" },
  });
});
