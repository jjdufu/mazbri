import assert from "node:assert/strict";
import test from "node:test";
import type { TraceDetail, TraceSpan } from "@/types/api/traces";
import {
  buildTraceJourney,
  computeLatencyBreakdown,
  computeSpanRanking,
  extractSpanSummary,
  extractTraceBusinessMeta,
  splitSpanAttributes,
} from "../trace-journey";

function makeSpan(
  overrides: Partial<TraceSpan> & { span_id: string; span_name: string },
): TraceSpan {
  const start = overrides.start_ns ?? 0;
  const end = overrides.end_ns ?? start + 100_000;
  const dur = overrides.duration_ns ?? end - start;
  return {
    parent_span_id: null,
    service_name: "mazbri-gateway",
    span_kind: "SPAN_KIND_INTERNAL",
    status_code: "STATUS_CODE_UNSET",
    status_message: "",
    start_ns: start,
    end_ns: end,
    duration_ns: dur,
    self_duration_ns: overrides.self_duration_ns ?? dur,
    transit_req_ns: null,
    transit_resp_ns: null,
    depth: 0,
    child_count: 0,
    critical: false,
    error: false,
    attributes: {},
    resource: {},
    events: [],
    links: [],
    ...overrides,
  };
}

function buildSampleGatewayTrace(): TraceDetail {
  const base = 1_000_000_000;
  const ms = (v: number) => base + Math.round(v * 1e6);

  const spans: TraceSpan[] = [
    makeSpan({
      span_id: "root",
      span_name: "request",
      span_kind: "SPAN_KIND_SERVER",
      start_ns: ms(0),
      end_ns: ms(106.66),
      self_duration_ns: 1_118_000,
      depth: 0,
      child_count: 7,
      critical: true,
      attributes: { method: "POST", path: "/api/v1/gateway" },
    }),
    makeSpan({
      span_id: "auth",
      parent_span_id: "root",
      span_name: "auth",
      start_ns: ms(0.317),
      end_ns: ms(0.51),
      depth: 1,
      critical: true,
      attributes: { tenant_code: "C8YEW4JW" },
    }),
    makeSpan({
      span_id: "rl",
      parent_span_id: "root",
      span_name: "ratelimit",
      start_ns: ms(0.608),
      end_ns: ms(0.647),
      depth: 1,
      critical: true,
    }),
    makeSpan({
      span_id: "prep",
      parent_span_id: "root",
      span_name: "request_prepare",
      start_ns: ms(0.754),
      end_ns: ms(2.096),
      self_duration_ns: 248_000,
      depth: 1,
      child_count: 1,
      critical: true,
      attributes: { product_id: "8000000028", tenant_code: "C8YEW4JW" },
    }),
    makeSpan({
      span_id: "redis",
      parent_span_id: "prep",
      span_name: "redis.set_nx_ex",
      span_kind: "SPAN_KIND_CLIENT",
      start_ns: ms(0.877),
      end_ns: ms(1.752),
      depth: 2,
      critical: true,
      attributes: { "db.system": "redis", "db.operation": "SET NX EX" },
    }),
    makeSpan({
      span_id: "route",
      parent_span_id: "root",
      span_name: "route_match",
      start_ns: ms(2.112),
      end_ns: ms(2.135),
      depth: 1,
      critical: true,
    }),
    makeSpan({
      span_id: "up",
      parent_span_id: "root",
      span_name: "upstream",
      start_ns: ms(2.145),
      end_ns: ms(105.994),
      self_duration_ns: 119_000,
      depth: 1,
      child_count: 1,
      critical: true,
    }),
    makeSpan({
      span_id: "attempt1",
      parent_span_id: "up",
      span_name: "upstream.attempt",
      span_kind: "SPAN_KIND_CLIENT",
      start_ns: ms(2.183),
      end_ns: ms(105.913),
      self_duration_ns: 1_693_000,
      transit_req_ns: 995_000,
      transit_resp_ns: 698_000,
      depth: 2,
      child_count: 1,
      critical: true,
      attributes: {
        attempt_order: "1",
        supplier_code: "UPUPT-REST",
        channel_code: "REST-POSTS-SEARCH-POST",
        "http.status_code": 200,
        mode: "http_json",
        "code.file.path": "mazbri-gateway/src/gateway/execution/channel.rs",
        busy_ns: 194747,
      },
    }),
    makeSpan({
      span_id: "bypass_exec",
      parent_span_id: "attempt1",
      service_name: "mazbri-bypass",
      span_name: "BypassHttpProxyService.Execute",
      span_kind: "SPAN_KIND_SERVER",
      start_ns: ms(3.178),
      end_ns: ms(105.215),
      self_duration_ns: 163_000,
      depth: 3,
      child_count: 1,
      critical: true,
    }),
    makeSpan({
      span_id: "wire1",
      parent_span_id: "bypass_exec",
      service_name: "mazbri-bypass",
      span_name: "upstream_wire",
      span_kind: "SPAN_KIND_CLIENT",
      start_ns: ms(3.576),
      end_ns: ms(105.051),
      self_duration_ns: 101_475_000,
      depth: 4,
      critical: true,
      attributes: { adapter: "http_json", "http.status_code": 200 },
    }),
    makeSpan({
      span_id: "encrypt",
      parent_span_id: "root",
      span_name: "response_encrypt",
      start_ns: ms(106.213),
      end_ns: ms(106.269),
      depth: 1,
      critical: true,
    }),
    makeSpan({
      span_id: "enqueue",
      parent_span_id: "root",
      span_name: "billing.enqueue",
      start_ns: ms(106.319),
      end_ns: ms(106.342),
      depth: 1,
      critical: true,
    }),
  ];

  return {
    trace_id: "bc2fff8adf46fe2ecb8a9df1e979a04b",
    start_ns: ms(0),
    end_ns: ms(106.886),
    duration_ms: 106.886,
    upstream_wire_ns: 101_475_000,
    platform_overhead_ns: 5_411_000,
    services: ["mazbri-bypass", "mazbri-gateway"],
    critical_path: ["root", "up", "attempt1", "bypass_exec", "wire1"],
    spans,
    linked_from: [
      {
        trace_id: "a5aea9c0ac1c50af76a8b2ad7eb342e0",
        span_id: "a84548456ef5b86f",
        service_name: "mazbri-billing",
        span_name: "billing.outbox_batch",
        linked_span_id: "enqueue",
      },
    ],
  };
}

test("computeLatencyBreakdown splits platform vs upstream and detailed buckets", () => {
  const detail = buildSampleGatewayTrace();
  const breakdown = computeLatencyBreakdown(detail);
  const byKey = new Map(breakdown.buckets.map((b) => [b.key, b]));

  assert.equal(breakdown.upstreamNs, 101_475_000);
  assert.equal(breakdown.platformNs, 5_411_000);
  assert.ok(breakdown.upstreamPct > 94);
  assert.ok(breakdown.platformPct > 5);

  assert.equal(byKey.get("upstream")?.ns, 101_475_000);
  assert.equal(byKey.get("transit")?.ns, 1_693_000);
  assert.equal(byKey.get("storage")?.ns, 875_000);
  assert.equal(byKey.get("bypass")?.ns, 163_000);
  assert.ok((byKey.get("gateway")?.ns ?? 0) > 1_000_000);

  const visualSum = breakdown.buckets.reduce((s, b) => s + b.visualPct, 0);
  assert.ok(Math.abs(visualSum - 100) < 0.01);

  assert.ok(breakdown.platformBuckets.every((b) => b.key !== "upstream"));
  assert.equal(breakdown.platformBuckets[0]?.key, "gateway");
  assert.equal(breakdown.platformBuckets[1]?.key, "transit");
  assert.ok(
    (breakdown.platformBuckets[0]?.ns ?? 0) >=
      (breakdown.platformBuckets[1]?.ns ?? 0),
  );
  const platShareSum = breakdown.platformBuckets.reduce(
    (s, b) => s + b.sharePct,
    0,
  );
  assert.ok(Math.abs(platShareSum - 100) < 0.01);
});

test("buildTraceJourney produces a concise 4-step ops timeline with async billing tail", () => {
  const detail = buildSampleGatewayTrace();
  const items = buildTraceJourney(detail);

  assert.deepEqual(
    items.map((it) => (it.type === "step" ? it.kind : it.type)),
    ["ingress", "upstream", "egress", "async"],
  );

  const upstream = items.find(
    (it) => it.type === "step" && it.kind === "upstream",
  );
  assert.ok(upstream && upstream.type === "step");
  assert.equal(upstream.titleSuffix, "UPUPT-REST");
  assert.equal(upstream.subtitle, "REST-POSTS-SEARCH-POST");
  assert.equal(upstream.primarySpanId, "wire1");
  assert.equal(upstream.httpStatus, "200");
  assert.equal(upstream.attemptOrder, undefined);
});

test("buildTraceJourney renders multiple failover attempts sequentially", () => {
  const base = buildSampleGatewayTrace();
  const ms = (v: number) => base.start_ns + Math.round(v * 1e6);
  const failedAttempt = makeSpan({
    span_id: "attempt2",
    parent_span_id: "up",
    span_name: "upstream.attempt",
    span_kind: "SPAN_KIND_CLIENT",
    start_ns: ms(105.92),
    end_ns: ms(106.1),
    depth: 2,
    error: true,
    status_code: "STATUS_CODE_ERROR",
    status_message: "502 Bad Gateway",
    attributes: {
      attempt_order: "2",
      supplier_code: "BACKUP-SUP",
      "http.status_code": 502,
    },
  });
  const detail: TraceDetail = {
    ...base,
    spans: [...base.spans, failedAttempt],
  };

  const items = buildTraceJourney(detail);
  const upstreams = items.filter(
    (it) => it.type === "step" && it.kind === "upstream",
  );
  assert.equal(upstreams.length, 2);
  assert.equal(upstreams[0]?.type === "step" && upstreams[0].attemptOrder, "1");
  assert.equal(upstreams[1]?.type === "step" && upstreams[1].error, true);
  assert.equal(upstreams[1]?.type === "step" && upstreams[1].attemptOrder, "2");
});

test("buildTraceJourney renders flattened top-level upstream.attempt with interleaved check_channel_rate_limit and dual async cards", () => {
  const base = 1_000_000_000;
  const ms = (v: number) => base + Math.round(v * 1e6);
  const detail: TraceDetail = {
    trace_id: "11111111111111111111111111111111",
    start_ns: ms(0),
    end_ns: ms(50),
    duration_ms: 50,
    upstream_wire_ns: 40_000_000,
    platform_overhead_ns: 10_000_000,
    services: ["mazbri-gateway", "mazbri-bypass"],
    critical_path: ["root", "attempt2", "bypass2", "wire2"],
    spans: [
      makeSpan({
        span_id: "root",
        span_name: "request",
        span_kind: "SPAN_KIND_SERVER",
        start_ns: ms(0),
        end_ns: ms(50),
        depth: 0,
        child_count: 5,
        critical: true,
        attributes: { method: "POST", path: "/api/v1/gateway" },
      }),
      makeSpan({
        span_id: "auth",
        parent_span_id: "root",
        span_name: "auth",
        start_ns: ms(0.1),
        end_ns: ms(0.3),
        depth: 1,
      }),
      makeSpan({
        span_id: "attempt1",
        parent_span_id: "root",
        span_name: "upstream.attempt",
        span_kind: "SPAN_KIND_CLIENT",
        start_ns: ms(1),
        end_ns: ms(5),
        depth: 1,
        error: true,
        status_code: "STATUS_CODE_ERROR",
        status_message: "502 Bad Gateway",
        attributes: {
          attempt_order: "1",
          supplier_code: "SUP-A",
          channel_code: "CH-1",
          "http.status_code": 502,
        },
      }),
      makeSpan({
        span_id: "crl",
        parent_span_id: "root",
        span_name: "check_channel_rate_limit",
        start_ns: ms(5.1),
        end_ns: ms(6),
        depth: 1,
        attributes: { channel_code: "CH-2", queue_wait_ms: 1 },
      }),
      makeSpan({
        span_id: "attempt2",
        parent_span_id: "root",
        span_name: "upstream.attempt",
        span_kind: "SPAN_KIND_CLIENT",
        start_ns: ms(6.1),
        end_ns: ms(48),
        depth: 1,
        child_count: 1,
        critical: true,
        attributes: {
          attempt_order: "2",
          supplier_code: "SUP-B",
          channel_code: "CH-2",
          "http.status_code": 200,
        },
      }),
      makeSpan({
        span_id: "bypass2",
        parent_span_id: "attempt2",
        service_name: "mazbri-bypass",
        span_name: "BypassHttpProxyService.Execute",
        span_kind: "SPAN_KIND_SERVER",
        start_ns: ms(7),
        end_ns: ms(47.5),
        depth: 2,
        child_count: 1,
        critical: true,
      }),
      makeSpan({
        span_id: "wire2",
        parent_span_id: "bypass2",
        service_name: "mazbri-bypass",
        span_name: "upstream_wire",
        span_kind: "SPAN_KIND_CLIENT",
        start_ns: ms(7.2),
        end_ns: ms(47.2),
        depth: 3,
        critical: true,
        attributes: { "http.status_code": 200 },
      }),
    ],
    linked_from: [
      {
        trace_id: "22222222222222222222222222222222",
        span_id: "post1",
        service_name: "mazbri-gateway",
        span_name: "post_response",
        linked_span_id: "root",
      },
      {
        trace_id: "33333333333333333333333333333333",
        span_id: "bill1",
        service_name: "mazbri-billing",
        span_name: "billing.outbox_batch",
        linked_span_id: "root",
      },
    ],
  };
  const items = buildTraceJourney(detail);
  assert.deepEqual(
    items.map((it) => (it.type === "step" ? it.kind : `${it.type}:${it.serviceName}`)),
    ["ingress", "upstream", "upstream", "async:mazbri-gateway", "async:mazbri-billing"],
  );
  const upstreams = items.filter(
    (it) => it.type === "step" && it.kind === "upstream",
  );
  assert.equal(upstreams.length, 2);
  assert.equal(upstreams[0]?.type === "step" && upstreams[0].attemptOrder, "1");
  assert.equal(upstreams[1]?.type === "step" && upstreams[1].attemptOrder, "2");
  assert.equal(
    upstreams[1]?.type === "step" &&
      upstreams[1].spanIds.includes("crl"),
    true,
  );
});

test("buildTraceJourney falls back cleanly for non-gateway traces", () => {
  const detail: TraceDetail = {
    trace_id: "00000000000000000000000000000001",
    start_ns: 0,
    end_ns: 5_000_000,
    duration_ms: 5,
    upstream_wire_ns: null,
    platform_overhead_ns: null,
    services: ["mazbri-billing"],
    critical_path: ["b1"],
    spans: [
      makeSpan({
        span_id: "b1",
        service_name: "mazbri-billing",
        span_name: "billing.charge_batch",
        start_ns: 0,
        end_ns: 5_000_000,
      }),
    ],
    linked_from: [],
  };
  const items = buildTraceJourney(detail);
  assert.equal(items.length, 1);
  assert.equal(items[0]?.type, "step");
  if (items[0]?.type === "step") {
    assert.equal(items[0].customTitle, "billing.charge_batch");
  }
});

test("computeSpanRanking excludes upstream wire when toggled and surfaces platform hotspots", () => {
  const detail = buildSampleGatewayTrace();
  const all = computeSpanRanking(detail, false);
  assert.equal(all[0]?.span.span_id, "wire1");

  const platformOnly = computeSpanRanking(detail, true);
  assert.ok(platformOnly.every((r) => r.span.span_id !== "wire1"));
  assert.equal(platformOnly[0]?.span.span_id, "attempt1");
  assert.equal(platformOnly[0]?.bucket, "transit");
});

test("extractTraceBusinessMeta and splitSpanAttributes separate ops fields from code internals", () => {
  const detail = buildSampleGatewayTrace();
  const meta = extractTraceBusinessMeta(detail);
  assert.equal(meta.tenantCode, "C8YEW4JW");
  assert.equal(meta.productId, "8000000028");
  assert.equal(meta.supplierCode, "UPUPT-REST");
  assert.equal(meta.channelCode, "REST-POSTS-SEARCH-POST");
  assert.equal(meta.httpStatus, "200");
  assert.equal(meta.routePath, "POST /api/v1/gateway");

  const attempt = detail.spans.find((s) => s.span_id === "attempt1")!;
  const { business, technical } = splitSpanAttributes(attempt.attributes);
  assert.equal(business.supplier_code, "UPUPT-REST");
  assert.equal(business["code.file.path"], undefined);
  assert.equal(
    technical["code.file.path"],
    "mazbri-gateway/src/gateway/execution/channel.rs",
  );
  assert.equal(technical.busy_ns, 194747);
});

test("extractSpanSummary derives readable inline tags", () => {
  const detail = buildSampleGatewayTrace();
  const redis = detail.spans.find((s) => s.span_id === "redis")!;
  assert.equal(extractSpanSummary(redis).inlineTag, "redis SET NX EX");

  const attempt = detail.spans.find((s) => s.span_id === "attempt1")!;
  assert.equal(
    extractSpanSummary(attempt).inlineTag,
    "UPUPT-REST · HTTP 200 · → 0.99 ms / ← 0.70 ms",
  );
  assert.equal(
    extractSpanSummary(attempt).transitTag,
    "→ 0.99 ms / ← 0.70 ms",
  );

  const journey = buildTraceJourney(detail);
  const ingress = journey.find(
    (it) => it.type === "step" && it.kind === "ingress",
  );
  assert.ok(ingress && ingress.type === "step");
  assert.equal(ingress.topHotspot?.name, "redis.set_nx_ex");
  assert.equal(ingress.topHotspot?.bucket, "storage");
});
