import type {
  LinkedSpan,
  TraceDetail,
  TraceSpan,
} from "@/types/api/traces";
import { formatTraceMs } from "./waterfall-layout";

export type AttributionBucketKey =
  | "upstream"
  | "transit"
  | "storage"
  | "gateway"
  | "bypass"
  | "other";

export interface AttributionBucket {
  readonly key: AttributionBucketKey;
  readonly ns: number;
  /** Exact share of trace duration (0..100). */
  readonly sharePct: number;
  /** Visual segment width percentage ensuring tiny non-zero buckets remain visible. */
  readonly visualPct: number;
  readonly spanIds: readonly string[];
}

export interface LatencyBreakdown {
  readonly totalNs: number;
  readonly upstreamNs: number;
  readonly platformNs: number;
  readonly upstreamPct: number;
  readonly platformPct: number;
  readonly buckets: readonly AttributionBucket[];
  /** Non-upstream buckets normalized to 100% of platform overhead, sorted descending by duration. */
  readonly platformBuckets: readonly AttributionBucket[];
}

export interface TraceBusinessMeta {
  readonly tenantCode: string;
  readonly productId: string;
  readonly supplierCode: string;
  readonly channelCode: string;
  readonly httpStatus: string;
  readonly routePath: string;
}

export interface SpanInlineSummary {
  readonly supplierCode: string;
  readonly channelCode: string;
  readonly httpStatus: string;
  readonly adapter: string;
  readonly dbSystem: string;
  readonly dbOperation: string;
  readonly attemptOrder: string;
  readonly routePath: string;
  readonly transitTag: string;
  readonly inlineTag: string;
}

export interface JourneyStepHotspot {
  readonly spanId: string;
  readonly name: string;
  readonly durationNs: number;
  readonly bucket: AttributionBucketKey;
}

export type JourneyStepKind =
  | "ingress"
  | "cache"
  | "upstream"
  | "egress"
  | "service";

export interface JourneyStepItem {
  readonly type: "step";
  readonly id: string;
  readonly kind: JourneyStepKind;
  readonly titleKey?: JourneyStepKind;
  readonly customTitle?: string;
  readonly titleSuffix?: string;
  readonly subtitle?: string;
  readonly serviceName: string;
  readonly bucket: AttributionBucketKey;
  readonly primarySpanId: string;
  readonly spanIds: readonly string[];
  readonly spans: readonly TraceSpan[];
  readonly durationNs: number;
  readonly sharePct: number;
  /** Full attempt wall-clock duration when durationNs shows upstream wire time separately. */
  readonly totalAttemptNs?: number;
  /** Dominant non-upstream sub-span inside a multi-span step (e.g. redis.hsetnx_nonce). */
  readonly topHotspot?: JourneyStepHotspot;
  readonly attemptOrder?: string;
  readonly httpStatus?: string;
  readonly transitReqNs?: number | null;
  readonly transitRespNs?: number | null;
  readonly error: boolean;
  readonly errorMessage?: string;
  readonly critical: boolean;
}

export interface JourneyAsyncItem {
  readonly type: "async";
  readonly id: string;
  readonly serviceName: string;
  readonly sourceSpanId: string;
  readonly links: readonly LinkedSpan[];
}

export type JourneyItem = JourneyStepItem | JourneyAsyncItem;

export interface SpanRankRow {
  readonly span: TraceSpan;
  readonly bucket: AttributionBucketKey;
  readonly effectiveSelfNs: number;
  readonly transitNs: number;
  readonly durationNs: number;
  readonly shareOfTotalPct: number;
  readonly shareOfScopePct: number;
  readonly inlineTag: string;
}

const PRE_UPSTREAM_STAGES = new Set([
  "auth",
  "ratelimit",
  "ratelimit_inner",
  "request_prepare",
  "transport",
  "balance_check",
  "product_detail_lookup",
  "idempotency",
  "route_match",
]);

const EGRESS_STAGES = new Set([
  "response_serialize",
  "response_encrypt",
  "billing.enqueue",
  "post_response",
]);

const BUSINESS_ATTR_KEYS = new Set([
  "tenant_code",
  "product_id",
  "supplier_code",
  "channel_code",
  "http.status_code",
  "method",
  "path",
  "request_id",
  "adapter",
  "mode",
  "attempt_order",
  "db.system",
  "db.operation",
  "error",
  "error_code",
  "status_code",
]);

function attrString(
  attrs: Record<string, unknown> | undefined,
  key: string,
): string {
  const val = attrs?.[key];
  if (val === null || val === undefined) return "";
  if (typeof val === "string") return val.trim();
  if (typeof val === "number" || typeof val === "boolean") return String(val);
  return "";
}

export function isStorageSpan(span: TraceSpan): boolean {
  const name = span.span_name ?? "";
  if (
    name.startsWith("redis.") ||
    name.startsWith("db.") ||
    name.startsWith("cache.")
  ) {
    return true;
  }
  return Boolean(attrString(span.attributes, "db.system"));
}

export function isUpstreamWireSpan(span: TraceSpan): boolean {
  if (
    span.span_name === "upstream_wire" ||
    span.span_name === "upstream_wire#retry"
  ) {
    return true;
  }
  return (
    span.service_name === "mazbri-bypass" &&
    span.span_kind === "SPAN_KIND_CLIENT" &&
    !isStorageSpan(span)
  );
}

export function classifySpanBucket(span: TraceSpan): AttributionBucketKey {
  if (isUpstreamWireSpan(span)) return "upstream";
  if (isStorageSpan(span)) return "storage";
  if (span.service_name === "mazbri-gateway") return "gateway";
  if (span.service_name === "mazbri-bypass") return "bypass";
  return "other";
}

export function extractSpanSummary(span: TraceSpan): SpanInlineSummary {
  const attrs = span.attributes;
  const supplierCode = attrString(attrs, "supplier_code");
  const channelCode = attrString(attrs, "channel_code");
  const httpStatus = attrString(attrs, "http.status_code");
  const adapter = attrString(attrs, "adapter") || attrString(attrs, "mode");
  const dbSystem = attrString(attrs, "db.system");
  const dbOperation = attrString(attrs, "db.operation");
  const attemptOrder = attrString(attrs, "attempt_order");
  const method = attrString(attrs, "method");
  const path = attrString(attrs, "path");
  const routePath = method && path ? `${method} ${path}` : path;

  const transitReq = Math.max(0, span.transit_req_ns ?? 0);
  const transitResp = Math.max(0, span.transit_resp_ns ?? 0);
  const transitTag =
    span.transit_req_ns !== null &&
    span.transit_resp_ns !== null &&
    transitReq + transitResp > 0
      ? `→ ${formatTraceMs(transitReq)} / ← ${formatTraceMs(transitResp)}`
      : "";

  const parts: string[] = [];
  if (supplierCode) parts.push(supplierCode);
  if (dbSystem && dbOperation) {
    parts.push(`${dbSystem} ${dbOperation}`);
  } else if (dbOperation) {
    parts.push(dbOperation);
  }
  if (httpStatus) parts.push(`HTTP ${httpStatus}`);
  if (transitTag) parts.push(transitTag);
  if (!parts.length && routePath) parts.push(routePath);

  return {
    supplierCode,
    channelCode,
    httpStatus,
    adapter,
    dbSystem,
    dbOperation,
    attemptOrder,
    routePath,
    transitTag,
    inlineTag: parts.join(" · "),
  };
}

export function extractTraceBusinessMeta(
  detail: TraceDetail,
): TraceBusinessMeta {
  let tenantCode = "";
  let productId = "";
  let supplierCode = "";
  let channelCode = "";
  let httpStatus = "";
  let routePath = "";

  for (const span of detail.spans) {
    const attrs = span.attributes;
    if (!tenantCode) tenantCode = attrString(attrs, "tenant_code");
    if (!productId) productId = attrString(attrs, "product_id");
    if (!supplierCode) supplierCode = attrString(attrs, "supplier_code");
    if (!channelCode) channelCode = attrString(attrs, "channel_code");
    if (!httpStatus) httpStatus = attrString(attrs, "http.status_code");
    if (!routePath) {
      const m = attrString(attrs, "method");
      const p = attrString(attrs, "path");
      if (m && p) routePath = `${m} ${p}`;
      else if (p) routePath = p;
    }
  }

  return {
    tenantCode,
    productId,
    supplierCode,
    channelCode,
    httpStatus,
    routePath,
  };
}

export function splitSpanAttributes(
  attrs: Record<string, unknown> | undefined,
): {
  business: Record<string, unknown>;
  technical: Record<string, unknown>;
} {
  const business: Record<string, unknown> = {};
  const technical: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(attrs ?? {})) {
    if (BUSINESS_ATTR_KEYS.has(k)) {
      business[k] = v;
    } else {
      technical[k] = v;
    }
  }
  return { business, technical };
}

export function getBucketColorMap(
  isDark: boolean,
): Record<AttributionBucketKey, string> {
  return isDark
    ? {
        upstream: "#facc15",
        transit: "#c084fc",
        storage: "#38bdf8",
        gateway: "#60a5fa",
        bypass: "#67e8f9",
        other: "#94a3b8",
      }
    : {
        upstream: "#d97706",
        transit: "#7c3aed",
        storage: "#0284c7",
        gateway: "#2563eb",
        bypass: "#0d9488",
        other: "#64748b",
      };
}

const BUCKET_ORDER: readonly AttributionBucketKey[] = [
  "upstream",
  "transit",
  "storage",
  "gateway",
  "bypass",
  "other",
];

const MIN_VISUAL_BUCKET_PCT = 3;

export function computeLatencyBreakdown(detail: TraceDetail): LatencyBreakdown {
  const totalNs = Math.max(1, detail.end_ns - detail.start_ns);
  const acc: Record<AttributionBucketKey, { ns: number; ids: Set<string> }> = {
    upstream: { ns: 0, ids: new Set() },
    transit: { ns: 0, ids: new Set() },
    storage: { ns: 0, ids: new Set() },
    gateway: { ns: 0, ids: new Set() },
    bypass: { ns: 0, ids: new Set() },
    other: { ns: 0, ids: new Set() },
  };

  for (const span of detail.spans) {
    const selfNs = Math.max(0, span.self_duration_ns);
    const transitReq = Math.max(0, span.transit_req_ns ?? 0);
    const transitResp = Math.max(0, span.transit_resp_ns ?? 0);
    const transitNs = Math.min(selfNs, transitReq + transitResp);
    const remainderNs = Math.max(0, selfNs - transitNs);

    if (transitNs > 0) {
      acc.transit.ns += transitNs;
      acc.transit.ids.add(span.span_id);
    }

    const bucket = classifySpanBucket(span);
    if (remainderNs > 0 || (transitNs === 0 && span.duration_ns > 0)) {
      acc[bucket].ns += remainderNs;
      acc[bucket].ids.add(span.span_id);
    }
  }

  const rawBuckets = BUCKET_ORDER.filter((key) => acc[key].ns > 0).map(
    (key) => {
      const ns = acc[key].ns;
      const sharePct = Math.min(100, (ns / totalNs) * 100);
      return {
        key,
        ns,
        sharePct,
        spanIds: Array.from(acc[key].ids),
      };
    },
  );

  const sumRaw = rawBuckets.reduce((sum, b) => sum + b.ns, 0);
  const visualRaw = rawBuckets.map((b) =>
    sumRaw > 0 ? (b.ns / sumRaw) * 100 : 0,
  );
  const clamped = visualRaw.map((pct) =>
    pct > 0 ? Math.max(MIN_VISUAL_BUCKET_PCT, pct) : 0,
  );
  const clampedSum = clamped.reduce((sum, v) => sum + v, 0) || 1;

  const buckets: AttributionBucket[] = rawBuckets.map((b, i) => ({
    ...b,
    visualPct: (clamped[i]! / clampedSum) * 100,
  }));

  const upstreamNs =
    detail.upstream_wire_ns !== null
      ? Math.max(0, Math.min(totalNs, detail.upstream_wire_ns))
      : acc.upstream.ns;
  const platformNs =
    detail.platform_overhead_ns !== null
      ? Math.max(0, Math.min(totalNs, detail.platform_overhead_ns))
      : Math.max(0, totalNs - upstreamNs);

  const upstreamPct = Math.min(100, (upstreamNs / totalNs) * 100);
  const platformPct = Math.max(0, 100 - upstreamPct);

  const rawPlatform = BUCKET_ORDER.filter(
    (key) => key !== "upstream" && acc[key].ns > 0,
  )
    .map((key) => ({
      key,
      ns: acc[key].ns,
      spanIds: Array.from(acc[key].ids),
    }))
    .sort((a, b) => b.ns - a.ns);
  const platTotalNs = Math.max(
    1,
    rawPlatform.reduce((sum, b) => sum + b.ns, 0),
  );
  const platClamped = rawPlatform.map((b) =>
    Math.max(2, (b.ns / platTotalNs) * 100),
  );
  const platClampedSum = platClamped.reduce((sum, v) => sum + v, 0) || 1;
  const platformBuckets: AttributionBucket[] = rawPlatform.map((b, i) => ({
    key: b.key,
    ns: b.ns,
    sharePct: Math.min(100, (b.ns / platTotalNs) * 100),
    visualPct: (platClamped[i]! / platClampedSum) * 100,
    spanIds: b.spanIds,
  }));

  return {
    totalNs,
    upstreamNs,
    platformNs,
    upstreamPct,
    platformPct,
    buckets,
    platformBuckets,
  };
}

function collectSubtree(
  root: TraceSpan,
  childrenMap: Map<string, TraceSpan[]>,
): TraceSpan[] {
  const out: TraceSpan[] = [];
  const stack: TraceSpan[] = [root];
  const seen = new Set<string>();
  while (stack.length) {
    const cur = stack.pop()!;
    if (seen.has(cur.span_id)) continue;
    seen.add(cur.span_id);
    out.push(cur);
    const kids = childrenMap.get(cur.span_id) ?? [];
    for (let i = kids.length - 1; i >= 0; i -= 1) {
      stack.push(kids[i]!);
    }
  }
  return out;
}

function intervalSpanNs(spans: readonly TraceSpan[]): number {
  if (!spans.length) return 0;
  let minStart = spans[0]!.start_ns;
  let maxEnd = spans[0]!.end_ns;
  for (const s of spans) {
    if (s.start_ns < minStart) minStart = s.start_ns;
    if (s.end_ns > maxEnd) maxEnd = s.end_ns;
  }
  return Math.max(0, maxEnd - minStart);
}

function pickPrimarySpan(spans: readonly TraceSpan[]): TraceSpan {
  const firstErr = spans.find((s) => s.error);
  if (firstErr) return firstErr;
  const wire = spans.find((s) => isUpstreamWireSpan(s));
  if (wire) return wire;
  const storage = spans.find((s) => isStorageSpan(s));
  if (storage) return storage;
  return spans.reduce((best, cur) =>
    cur.duration_ns > best.duration_ns ? cur : best,
  );
}

function isGatewayStructuredTrace(
  root: TraceSpan | undefined,
  rootChildren: readonly TraceSpan[],
): boolean {
  if (!root || root.service_name !== "mazbri-gateway") return false;
  return rootChildren.some(
    (c) =>
      PRE_UPSTREAM_STAGES.has(c.span_name) ||
      c.span_name === "upstream" ||
      c.span_name === "upstream.attempt" ||
      c.span_name === "check_channel_rate_limit" ||
      c.span_name === "response_cache" ||
      EGRESS_STAGES.has(c.span_name),
  );
}

function appendAsyncItems(
  items: JourneyItem[],
  linkedFrom: TraceDetail["linked_from"],
  idPrefix: string,
) {
  if (linkedFrom.length === 0) return;
  const groups = new Map<string, TraceDetail["linked_from"]>();
  for (const link of linkedFrom) {
    const existing = groups.get(link.service_name);
    if (existing) existing.push(link);
    else groups.set(link.service_name, [link]);
  }
  for (const [serviceName, links] of groups.entries()) {
    const first = links[0]!;
    items.push({
      type: "async",
      id: `${idPrefix}-${serviceName}-${first.linked_span_id}`,
      serviceName,
      sourceSpanId: first.linked_span_id,
      links,
    });
  }
}

function buildGenericJourney(detail: TraceDetail): JourneyItem[] {
  const totalNs = Math.max(1, detail.end_ns - detail.start_ns);
  const items: JourneyItem[] = [];
  let groupIdx = 0;

  let current: TraceSpan[] = [];
  const flush = () => {
    if (!current.length) return;
    const primary = pickPrimarySpan(current);
    const durNs = intervalSpanNs(current);
    const serviceName = current[0]!.service_name;
    const summary = extractSpanSummary(primary);
    const errSpan = current.find((s) => s.error && s.status_message);
    items.push({
      type: "step",
      id: `svc-${groupIdx++}-${primary.span_id}`,
      kind: "service",
      customTitle: primary.span_name,
      subtitle: summary.inlineTag || serviceName,
      serviceName,
      bucket: classifySpanBucket(primary),
      primarySpanId: primary.span_id,
      spanIds: current.map((s) => s.span_id),
      spans: [...current],
      durationNs: durNs,
      sharePct: Math.min(100, (durNs / totalNs) * 100),
      httpStatus: summary.httpStatus || undefined,
      error: current.some((s) => s.error),
      errorMessage: errSpan?.status_message || undefined,
      critical: current.some((s) => s.critical),
    });
    current = [];
  };

  for (const span of detail.spans) {
    if (
      current.length > 0 &&
      current[0]!.service_name !== span.service_name
    ) {
      flush();
    }
    current.push(span);
  }
  flush();

  appendAsyncItems(items, detail.linked_from, "async");
  return items;
}

export function buildTraceJourney(detail: TraceDetail): JourneyItem[] {
  if (!detail.spans.length) return [];

  const childrenMap = new Map<string, TraceSpan[]>();
  for (const span of detail.spans) {
    if (!span.parent_span_id) continue;
    const list = childrenMap.get(span.parent_span_id);
    if (list) list.push(span);
    else childrenMap.set(span.parent_span_id, [span]);
  }

  const root = detail.spans.find((s) => s.depth === 0) ?? detail.spans[0]!;
  const rootChildren = childrenMap.get(root.span_id) ?? [];

  if (!isGatewayStructuredTrace(root, rootChildren)) {
    return buildGenericJourney(detail);
  }

  const totalNs = Math.max(1, detail.end_ns - detail.start_ns);
  const items: JourneyItem[] = [];
  const rootSummary = extractSpanSummary(root);

  const pickStepHotspot = (
    spans: readonly TraceSpan[],
  ): JourneyStepHotspot | undefined => {
    if (spans.length <= 1) return undefined;
    let best: TraceSpan | null = null;
    let bestSelf = 0;
    for (const sp of spans) {
      if (isUpstreamWireSpan(sp)) continue;
      const selfNs = Math.max(0, sp.self_duration_ns);
      if (selfNs > bestSelf) {
        bestSelf = selfNs;
        best = sp;
      }
    }
    if (!best || bestSelf <= 0) return undefined;
    const transitNs =
      Math.max(0, best.transit_req_ns ?? 0) +
      Math.max(0, best.transit_resp_ns ?? 0);
    const bucket: AttributionBucketKey =
      transitNs > 0 && transitNs >= bestSelf * 0.5
        ? "transit"
        : classifySpanBucket(best);
    return {
      spanId: best.span_id,
      name: best.span_name,
      durationNs: bestSelf,
      bucket,
    };
  };

  const pushStageStep = (
    id: string,
    kind: JourneyStepKind,
    spans: TraceSpan[],
    opts?: {
      subtitle?: string;
      primarySpan?: TraceSpan;
      bucket?: AttributionBucketKey;
    },
  ) => {
    if (!spans.length) return;
    const durNs = intervalSpanNs(spans);
    const primary = opts?.primarySpan ?? pickPrimarySpan(spans);
    const errSpan = spans.find((s) => s.error && s.status_message);
    const topHotspot = pickStepHotspot(spans);

    items.push({
      type: "step",
      id,
      kind,
      titleKey: kind,
      subtitle: opts?.subtitle,
      serviceName: primary.service_name,
      bucket: opts?.bucket ?? classifySpanBucket(primary),
      primarySpanId: primary.span_id,
      spanIds: spans.map((s) => s.span_id),
      spans,
      durationNs: durNs,
      sharePct: Math.min(100, (durNs / totalNs) * 100),
      topHotspot,
      error: spans.some((s) => s.error),
      errorMessage: errSpan?.status_message || undefined,
      critical: spans.some((s) => s.critical),
    });
  };

  const pushUpstreamAttemptCards = (
    attempts: TraceSpan[],
    extraSpansByAttemptIndex?: Map<number, TraceSpan[]>,
  ) => {
    attempts.forEach((attempt, aIdx) => {
      const prefixSpans = extraSpansByAttemptIndex?.get(aIdx) ?? [];
      const attemptSubtree = [
        ...prefixSpans,
        ...collectSubtree(attempt, childrenMap),
      ];
      const attemptSummary = extractSpanSummary(attempt);
      const remoteServer = (childrenMap.get(attempt.span_id) ?? []).find(
        (s) => s.service_name !== attempt.service_name,
      );
      const downstreamService = remoteServer?.service_name ?? "mazbri-bypass";

      const wireSpan = attemptSubtree.find((s) => isUpstreamWireSpan(s));
      const wireSummary = wireSpan
        ? extractSpanSummary(wireSpan)
        : attemptSummary;
      const httpStatus = wireSummary.httpStatus || attemptSummary.httpStatus;
      const supplier = attemptSummary.supplierCode;
      const channel = attemptSummary.channelCode;

      const primary =
        attemptSubtree.find((s) => s.error) ?? wireSpan ?? attempt;
      const displayDurNs = wireSpan
        ? wireSpan.duration_ns
        : remoteServer
          ? remoteServer.duration_ns
          : attempt.duration_ns;

      const attemptError = attemptSubtree.some((s) => s.error);
      const errorSpan = attemptSubtree.find(
        (s) => s.error && s.status_message,
      );

      items.push({
        type: "step",
        id: `upstream-${seq++}-${attempt.span_id}`,
        kind: "upstream",
        titleKey: "upstream",
        titleSuffix: supplier || undefined,
        subtitle: channel || undefined,
        serviceName: wireSpan?.service_name ?? downstreamService,
        bucket: wireSpan ? "upstream" : "bypass",
        primarySpanId: primary.span_id,
        spanIds: attemptSubtree.map((s) => s.span_id),
        spans: attemptSubtree,
        durationNs: displayDurNs,
        sharePct: Math.min(100, (displayDurNs / totalNs) * 100),
        totalAttemptNs:
          wireSpan && attempt.duration_ns > displayDurNs
            ? attempt.duration_ns
            : undefined,
        topHotspot: pickStepHotspot(attemptSubtree),
        attemptOrder:
          attempts.length > 1
            ? attemptSummary.attemptOrder || String(aIdx + 1)
            : undefined,
        httpStatus: httpStatus || undefined,
        transitReqNs: attempt.transit_req_ns,
        transitRespNs: attempt.transit_resp_ns,
        error: attemptError,
        errorMessage: errorSpan?.status_message || undefined,
        critical: attemptSubtree.some((s) => s.critical),
      });
    });
  };

  let idx = 0;
  let seq = 0;
  while (idx < rootChildren.length) {
    const child = rootChildren[idx]!;

    // 1. Merge all pre-upstream gateway stages (auth, ratelimit, prepare, transport/redis, balance, route)
    if (PRE_UPSTREAM_STAGES.has(child.span_name)) {
      const group: TraceSpan[] = [];
      while (
        idx < rootChildren.length &&
        PRE_UPSTREAM_STAGES.has(rootChildren[idx]!.span_name)
      ) {
        group.push(...collectSubtree(rootChildren[idx]!, childrenMap));
        idx += 1;
      }
      pushStageStep(`ingress-${seq++}`, "ingress", group, {
        subtitle: rootSummary.routePath || undefined,
        bucket: "gateway",
      });
      continue;
    }

    // 2. Response cache hit/check
    if (child.span_name === "response_cache") {
      const group = collectSubtree(child, childrenMap);
      pushStageStep(`cache-${seq++}`, "cache", group, {
        bucket: "storage",
      });
      idx += 1;
      continue;
    }

    // 3a. Flattened top-level upstream.attempt (and interleaved check_channel_rate_limit)
    if (
      child.span_name === "upstream.attempt" ||
      child.span_name === "check_channel_rate_limit"
    ) {
      const attempts: TraceSpan[] = [];
      const extraByIdx = new Map<number, TraceSpan[]>();
      let pendingChannelRl: TraceSpan[] = [];
      while (
        idx < rootChildren.length &&
        (rootChildren[idx]!.span_name === "upstream.attempt" ||
          rootChildren[idx]!.span_name === "check_channel_rate_limit")
      ) {
        const cur = rootChildren[idx]!;
        if (cur.span_name === "check_channel_rate_limit") {
          pendingChannelRl.push(...collectSubtree(cur, childrenMap));
        } else {
          if (pendingChannelRl.length > 0) {
            extraByIdx.set(attempts.length, pendingChannelRl);
            pendingChannelRl = [];
          }
          attempts.push(cur);
        }
        idx += 1;
      }
      if (attempts.length > 0) {
        if (pendingChannelRl.length > 0) {
          const lastIdx = attempts.length - 1;
          extraByIdx.set(lastIdx, [
            ...(extraByIdx.get(lastIdx) ?? []),
            ...pendingChannelRl,
          ]);
        }
        pushUpstreamAttemptCards(attempts, extraByIdx);
      } else if (pendingChannelRl.length > 0) {
        pushStageStep(`upstream-${seq++}`, "upstream", pendingChannelRl, {
          bucket: "gateway",
        });
      }
      continue;
    }

    // 3b. Legacy upstream wrapper (3-day TTL backwards compatibility)
    if (child.span_name === "upstream") {
      const directKids = childrenMap.get(child.span_id) ?? [];
      const cacheKids = directKids.filter(
        (k) => k.span_name === "response_cache",
      );
      for (const ck of cacheKids) {
        pushStageStep(
          `cache-${seq++}`,
          "cache",
          collectSubtree(ck, childrenMap),
          { bucket: "storage" },
        );
      }

      const attempts = directKids.filter(
        (k) => k.span_name === "upstream.attempt",
      );
      if (attempts.length > 0) {
        pushUpstreamAttemptCards(attempts);
      } else {
        const subtree = collectSubtree(child, childrenMap);
        pushStageStep(`upstream-${seq++}`, "upstream", subtree, {
          bucket: subtree.some((s) => isUpstreamWireSpan(s))
            ? "upstream"
            : "gateway",
        });
      }
      idx += 1;
      continue;
    }

    // 4. Egress stages (response_serialize, response_encrypt, billing.enqueue, post_response)
    if (EGRESS_STAGES.has(child.span_name)) {
      const group: TraceSpan[] = [];
      while (
        idx < rootChildren.length &&
        EGRESS_STAGES.has(rootChildren[idx]!.span_name)
      ) {
        group.push(...collectSubtree(rootChildren[idx]!, childrenMap));
        idx += 1;
      }
      pushStageStep(`egress-${seq++}`, "egress", group, {
        bucket: "gateway",
      });
      continue;
    }

    // 5. Any unrecognized top-level gateway child
    const subtree = collectSubtree(child, childrenMap);
    const primary = pickPrimarySpan(subtree);
    const summary = extractSpanSummary(primary);
    const durNs = intervalSpanNs(subtree);
    const errSpan = subtree.find((s) => s.error && s.status_message);
    items.push({
      type: "step",
      id: `other-${seq++}-${child.span_id}`,
      kind: "service",
      customTitle: child.span_name,
      subtitle: summary.inlineTag || undefined,
      serviceName: child.service_name,
      bucket: classifySpanBucket(primary),
      primarySpanId: primary.span_id,
      spanIds: subtree.map((s) => s.span_id),
      spans: subtree,
      durationNs: durNs,
      sharePct: Math.min(100, (durNs / totalNs) * 100),
      error: subtree.some((s) => s.error),
      errorMessage: errSpan?.status_message || undefined,
      critical: subtree.some((s) => s.critical),
    });
    idx += 1;
  }

  // 6. Async linked tasks (billing / post_response)
  appendAsyncItems(items, detail.linked_from, "async");

  return items;
}

export function computeSpanRanking(
  detail: TraceDetail,
  excludeUpstream: boolean,
): SpanRankRow[] {
  const totalNs = Math.max(1, detail.end_ns - detail.start_ns);
  const candidates = detail.spans
    .filter((s) => !(excludeUpstream && isUpstreamWireSpan(s)))
    .map((span) => {
      const selfNs = Math.max(0, span.self_duration_ns);
      const transitNs =
        Math.max(0, span.transit_req_ns ?? 0) +
        Math.max(0, span.transit_resp_ns ?? 0);
      const bucket: AttributionBucketKey =
        transitNs > 0 && transitNs >= selfNs * 0.5
          ? "transit"
          : classifySpanBucket(span);
      return {
        span,
        bucket,
        effectiveSelfNs: selfNs,
        transitNs,
        durationNs: Math.max(0, span.duration_ns),
        inlineTag: extractSpanSummary(span).inlineTag,
      };
    })
    .filter((row) => row.effectiveSelfNs > 0 || row.span.error);

  const scopeNs = Math.max(
    1,
    candidates.reduce((sum, r) => sum + r.effectiveSelfNs, 0),
  );

  return candidates
    .map((r) => ({
      ...r,
      shareOfTotalPct: Math.min(100, (r.effectiveSelfNs / totalNs) * 100),
      shareOfScopePct: Math.min(100, (r.effectiveSelfNs / scopeNs) * 100),
    }))
    .sort(
      (a, b) =>
        b.effectiveSelfNs - a.effectiveSelfNs ||
        b.durationNs - a.durationNs,
    );
}
