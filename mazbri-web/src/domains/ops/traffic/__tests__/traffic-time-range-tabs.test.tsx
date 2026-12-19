import assert from "node:assert/strict";
import { afterEach, beforeEach, test } from "node:test";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes, useLocation } from "react-router";
import { SecurityGovSummary } from "@/domains/ops/overview/SecurityGovSummary";
import { TrafficPage } from "@/domains/ops/traffic/TrafficPage";
import { useAuthStore } from "@/stores/auth";
import { useLockScreenStore } from "@/stores/lockscreen";
import httpClient from "@/utils/http";
import { PRESET_SECONDS } from "@/utils/ops/time-range";
import { AUTO_REFRESH_STORAGE_KEY } from "@/utils/ops/useSilentPoll";

interface RecordedGet {
  url: string;
  params: Record<string, unknown> | undefined;
}

interface RecordedPost {
  url: string;
  data: unknown;
}

class StubIntersectionObserver {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
  takeRecords(): IntersectionObserverEntry[] {
    return [];
  }
}

const originalGet = httpClient.get.bind(httpClient);
const originalPost = httpClient.post.bind(httpClient);
const originalDateNow = Date.now;
const originalIntersectionObserver = globalThis.IntersectionObserver;

let currentNowSec = 2_000_000_000;
let savedAutoRefresh: string | null = null;
let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;
let recordedGets: RecordedGet[] = [];
let recordedPosts: RecordedPost[] = [];
let locationHistory: string[] = [];
let pathnameHistory: string[] = [];

async function flushAll(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
  await new Promise((resolve) => {
    setTimeout(resolve, 0);
  });
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
}

function LocationProbe() {
  const location = useLocation();
  if (locationHistory[locationHistory.length - 1] !== location.search) {
    locationHistory.push(location.search);
  }
  if (pathnameHistory[pathnameHistory.length - 1] !== location.pathname) {
    pathnameHistory.push(location.pathname);
  }
  return null;
}

function mountTraffic(initialEntry: string) {
  if (!mountEl) {
    mountEl = document.createElement("div");
    document.body.appendChild(mountEl);
  }
  if (!root) {
    root = createRoot(mountEl);
  }
  const renderWithTick = async (tick: number) => {
    await act(async () => {
      root!.render(
        <div data-render-tick={tick}>
          <MemoryRouter initialEntries={[initialEntry]}>
            <LocationProbe />
            <Routes>
              <Route path="/ops/traffic" element={<TrafficPage />} />
            </Routes>
          </MemoryRouter>
        </div>,
      );
      await flushAll();
    });
  };
  return renderWithTick;
}

function installDefaultHttpStub(
  overrides?: Partial<{
    searchTraces: (
      params: Record<string, unknown> | undefined,
    ) => Promise<unknown>;
  }>,
) {
  httpClient.get = (async <T,>(config: {
    url?: string;
    params?: Record<string, unknown>;
  }): Promise<T> => {
    const url = String(config.url ?? "");
    const params = config.params;
    recordedGets.push({ url, params });

    if (url.endsWith("/stats/traces/services")) {
      assert.equal(
        "preset" in (params ?? {}),
        false,
        "/stats/traces/services must not receive preset (deny_unknown_fields)",
      );
      return [{ service_name: "mazbri-gateway", span_count: 10 }] as T;
    }

    if (url.endsWith("/stats/traces/search")) {
      if (overrides?.searchTraces) {
        return (await overrides.searchTraces(params)) as T;
      }
      return {
        traces: [],
        total: 0,
        page: 1,
        page_size: 20,
        has_more: false,
        resolved_from_logs: 0,
      } as T;
    }

    if (url.includes("/stats/calls/") && url.endsWith("/histogram")) {
      const start = Number(params?.start_time ?? currentNowSec - 900);
      const end = Number(params?.end_time ?? currentNowSec);
      return {
        start,
        end,
        bucket_seconds: 60,
        buckets: [],
      } as T;
    }

    if (url.includes("/stats/calls/")) {
      return {
        data: [],
        total: 0,
        total_pages: 0,
        page: 1,
        page_size: 20,
        query_mode: "latest",
        universe_size: 20000,
      } as T;
    }

    throw new Error(`Unexpected GET ${url}`);
  }) as typeof httpClient.get;

  httpClient.post = (async <T,>(config: {
    url?: string;
    data?: unknown;
    params?: unknown;
  }): Promise<T> => {
    const url = String(config.url ?? "");
    const payload = config.data ?? config.params;
    recordedPosts.push({ url, data: payload });

    if (url.endsWith("/stats/olap/query")) {
      const body = (payload ?? {}) as {
        template?: string;
        params?: { dim?: string };
      };
      if (body.template === "security_top") {
        if (body.params?.dim === "ip") {
          return {
            rows: [{ dim_value: "198.51.100.8", fail_count: 17, req_count: 20 }],
          } as T;
        }
        return {
          rows: [{ dim_value: "ak_demo_1", fail_count: 9, req_count: 12 }],
        } as T;
      }
    }

    throw new Error(`Unexpected POST ${url}`);
  }) as typeof httpClient.post;
}

function lastSearchParams(): URLSearchParams {
  const latest = locationHistory[locationHistory.length - 1] ?? "";
  return new URLSearchParams(latest.startsWith("?") ? latest.slice(1) : latest);
}

beforeEach(() => {
  savedAutoRefresh = window.localStorage.getItem(AUTO_REFRESH_STORAGE_KEY);
  window.localStorage.removeItem(AUTO_REFRESH_STORAGE_KEY);
  Object.defineProperty(globalThis, "IntersectionObserver", {
    configurable: true,
    writable: true,
    value: StubIntersectionObserver,
  });
  currentNowSec = 2_000_000_000;
  Date.now = () => currentNowSec * 1000;
  recordedGets = [];
  recordedPosts = [];
  locationHistory = [];
  pathnameHistory = [];
  useAuthStore.setState({
    isLogin: true,
    isLoggingOut: false,
    sessionVerified: true,
    info: { id: "admin-1", username: "root", role: "R_ADMIN" },
    tokenExpiresAt: 0,
    refreshExpiresAt: 0,
  });
  installDefaultHttpStub();
});

afterEach(async () => {
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
  Date.now = originalDateNow;
  Object.defineProperty(globalThis, "IntersectionObserver", {
    configurable: true,
    writable: true,
    value: originalIntersectionObserver,
  });
  httpClient.get = originalGet;
  httpClient.post = originalPost;
  if (savedAutoRefresh === null) {
    window.localStorage.removeItem(AUTO_REFRESH_STORAGE_KEY);
  } else {
    window.localStorage.setItem(AUTO_REFRESH_STORAGE_KEY, savedAutoRefresh);
  }
  savedAutoRefresh = null;
  useLockScreenStore.getState().reset();
  useAuthStore.setState({
    isLogin: false,
    isLoggingOut: false,
    sessionVerified: false,
    info: {},
    tokenExpiresAt: 0,
    refreshExpiresAt: 0,
  });
});

test("scenario 1: stale 7d preset rolls forward on initial mount and on tab switch to upstream", async () => {
  const T0 = currentNowSec;
  const staleStart = T0 - PRESET_SECONDS["7d"] - 300;
  const staleEnd = T0 - 300;

  const renderTraffic = mountTraffic(
    `/ops/traffic?tab=customer&tr_preset=7d&tr_start=${staleStart}&tr_end=${staleEnd}`,
  );
  await renderTraffic(0);

  const customerHist = recordedGets.filter((r) =>
    r.url.endsWith("/stats/calls/customer/histogram"),
  );
  const customerList = recordedGets.filter((r) =>
    r.url.endsWith("/stats/calls/customer"),
  );
  assert.equal(customerHist.length, 1);
  assert.equal(customerList.length, 1);
  assert.equal(customerHist[0]?.params?.start_time, T0 - PRESET_SECONDS["7d"]);
  assert.equal(customerList[0]?.params?.start_time, T0 - PRESET_SECONDS["7d"]);

  const T1 = T0 + 120;
  currentNowSec = T1;
  recordedGets = [];
  locationHistory = [locationHistory[locationHistory.length - 1] ?? ""];

  const upstreamTab = mountEl?.querySelector(
    '[data-testid="traffic-tab-upstream"]',
  ) as HTMLButtonElement | null;
  assert.ok(upstreamTab, "upstream tab must be rendered");

  await act(async () => {
    upstreamTab.click();
    await flushAll();
  });

  const sp = lastSearchParams();
  assert.equal(sp.get("tab"), "upstream");
  assert.equal(sp.get("tr_preset"), "7d");
  assert.equal(sp.get("tr_start"), String(T1 - PRESET_SECONDS["7d"]));
  assert.equal(sp.get("tr_end"), String(T1));

  const upstreamHist = recordedGets.filter((r) =>
    r.url.endsWith("/stats/calls/upstream/histogram"),
  );
  const upstreamList = recordedGets.filter((r) =>
    r.url.endsWith("/stats/calls/upstream"),
  );
  assert.equal(upstreamHist.length, 1);
  assert.equal(upstreamList.length, 1);
  assert.equal(upstreamHist[0]?.params?.start_time, T1 - PRESET_SECONDS["7d"]);
  assert.equal(upstreamList[0]?.params?.start_time, T1 - PRESET_SECONDS["7d"]);
});

test("scenario 2A: switching from 7d customer to traces(3d) converges in a single navigation across seconds", async () => {
  const T0 = currentNowSec;
  const renderTraffic = mountTraffic(
    `/ops/traffic?tab=customer&tr_preset=7d&tr_start=${T0 - PRESET_SECONDS["7d"]}&tr_end=${T0}`,
  );
  await renderTraffic(0);

  recordedGets = [];
  const startSearch = locationHistory[locationHistory.length - 1] ?? "";
  locationHistory = [startSearch];

  const tracesTab = mountEl?.querySelector(
    '[data-testid="traffic-tab-traces"]',
  ) as HTMLButtonElement | null;
  assert.ok(tracesTab, "traces tab must be rendered for R_ADMIN");

  await act(async () => {
    tracesTab.click();
    await flushAll();
  });

  currentNowSec = T0 + 1;
  await renderTraffic(1);
  currentNowSec = T0 + 2;
  await renderTraffic(2);

  assert.equal(
    locationHistory.length - 1,
    1,
    `expected exactly 1 navigation, got: ${JSON.stringify(locationHistory)}`,
  );
  const sp = lastSearchParams();
  assert.equal(sp.get("tab"), "traces");
  assert.equal(sp.get("tr_preset"), "3d");
  assert.equal(Number(sp.get("tr_end")) - Number(sp.get("tr_start")), PRESET_SECONDS["3d"]);

  const traceSearchCalls = recordedGets.filter((r) =>
    r.url.endsWith("/stats/traces/search"),
  );
  const traceServiceCalls = recordedGets.filter((r) =>
    r.url.endsWith("/stats/traces/services"),
  );
  assert.equal(traceSearchCalls.length, 1);
  assert.equal(traceServiceCalls.length, 1);
  assert.equal(
    Number(traceSearchCalls[0]?.params?.end) -
      Number(traceSearchCalls[0]?.params?.start),
    PRESET_SECONDS["3d"],
  );
  assert.equal(
    Number(traceServiceCalls[0]?.params?.end) -
      Number(traceServiceCalls[0]?.params?.start),
    PRESET_SECONDS["3d"],
  );
});

test("scenario 2B: direct out-of-range traces URL does not revert to 7d when async search resolves next second", async () => {
  const T0 = currentNowSec;
  let resolveSearch!: (val: unknown) => void;
  const searchPromise = new Promise((resolve) => {
    resolveSearch = resolve;
  });

  installDefaultHttpStub({
    searchTraces: () => searchPromise,
  });

  const renderTraffic = mountTraffic(
    `/ops/traffic?tab=traces&tr_preset=7d&tr_start=${T0 - PRESET_SECONDS["7d"]}&tr_end=${T0}`,
  );
  await renderTraffic(0);

  assert.equal(locationHistory.length - 1, 1);
  assert.equal(lastSearchParams().get("tr_preset"), "3d");

  currentNowSec = T0 + 1;
  await act(async () => {
    resolveSearch({
      traces: [],
      total: 0,
      page: 1,
      page_size: 20,
      has_more: false,
      resolved_from_logs: 0,
    });
    await flushAll();
  });
  await renderTraffic(1);

  assert.equal(
    locationHistory.length - 1,
    1,
    `async response must not rewrite clamped URL: ${JSON.stringify(locationHistory)}`,
  );
  assert.equal(lastSearchParams().get("tr_preset"), "3d");
  const traceSearchCalls = recordedGets.filter((r) =>
    r.url.endsWith("/stats/traces/search"),
  );
  assert.equal(traceSearchCalls.length, 1);
});

test("scenario 3: custom range clamps once and remains debounced across seconds", async () => {
  const T0 = currentNowSec;
  const customStart = T0 - 5 * 86400;
  const customEnd = T0 - 86400;

  const renderTraffic = mountTraffic(
    `/ops/traffic?tab=traces&tr_preset=custom&tr_start=${customStart}&tr_end=${customEnd}`,
  );
  await renderTraffic(0);

  assert.equal(locationHistory.length - 1, 1);
  assert.equal(lastSearchParams().get("tr_preset"), "custom");
  assert.equal(lastSearchParams().get("tr_start"), String(T0 - 3 * 86400));
  assert.equal(lastSearchParams().get("tr_end"), String(customEnd));

  currentNowSec = T0 + 1;
  await renderTraffic(1);
  currentNowSec = T0 + 15;
  await renderTraffic(2);

  assert.equal(lastSearchParams().get("tr_start"), String(T0 - 3 * 86400));
  assert.equal(locationHistory.length - 1, 1);
  const traceSearchCalls = recordedGets.filter((r) =>
    r.url.endsWith("/stats/traces/search"),
  );
  assert.equal(traceSearchCalls.length, 1);
});

test("scenario 4: R_VIEWER deep-linking to traces with 30d merges tab fallback and 7d clamp", async () => {
  const T0 = currentNowSec;
  useAuthStore.setState({
    isLogin: true,
    isLoggingOut: false,
    sessionVerified: true,
    info: { id: "viewer-1", username: "viewer", role: "R_VIEWER" },
    tokenExpiresAt: 0,
    refreshExpiresAt: 0,
  });

  const renderTraffic = mountTraffic(
    `/ops/traffic?tab=traces&tr_preset=30d&tr_start=${T0 - PRESET_SECONDS["30d"]}&tr_end=${T0}`,
  );
  await renderTraffic(0);

  const sp = lastSearchParams();
  assert.equal(sp.get("tab"), "customer");
  assert.equal(sp.get("tr_preset"), "7d");
  assert.equal(sp.get("tr_start"), String(T0 - PRESET_SECONDS["7d"]));
  assert.equal(sp.get("tr_end"), String(T0));
  assert.equal(
    mountEl?.querySelector('[data-testid="traffic-tab-traces"]'),
    null,
    "R_VIEWER must not see traces tab",
  );
});

test("scenario 5: dashboard SecurityGovSummary queries 30d security_top and drills down into 7d /ops/traffic after idle", async () => {
  const T0 = currentNowSec;
  const start30d = T0 - PRESET_SECONDS["30d"];
  const range30d = { preset: "30d" as const, start: start30d, end: T0 };

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  const renderTree = async (tick: number) => {
    await act(async () => {
      root!.render(
        <div data-render-tick={tick}>
          <MemoryRouter initialEntries={["/dashboard"]}>
            <LocationProbe />
            <Routes>
              <Route
                path="/dashboard"
                element={
                  <SecurityGovSummary
                    start={start30d}
                    end={T0}
                    timeRange={range30d}
                    reloadTick={0}
                  />
                }
              />
              <Route path="/ops/traffic" element={<TrafficPage />} />
            </Routes>
          </MemoryRouter>
        </div>,
      );
      await flushAll();
    });
  };

  await renderTree(0);

  const olapCalls = recordedPosts.filter((p) =>
    p.url.endsWith("/stats/olap/query"),
  );
  assert.equal(olapCalls.length, 2);
  const dims = olapCalls
    .map((p) => (p.data as { params?: { dim?: string } })?.params?.dim)
    .sort();
  assert.deepEqual(dims, ["ip", "key"]);
  for (const call of olapCalls) {
    const body = call.data as {
      template?: string;
      params?: { start?: number; end?: number };
    };
    assert.equal(body.template, "security_top");
    assert.equal(body.params?.start, start30d);
    assert.equal(body.params?.end, T0);
  }

  const T1 = T0 + 120;
  currentNowSec = T1;
  recordedGets = [];
  locationHistory = [];

  const ipBtn = Array.from(mountEl.querySelectorAll("button")).find((btn) =>
    btn.textContent?.includes("198.51.100.8"),
  );
  assert.ok(ipBtn, "Top IP drill button must render");

  await act(async () => {
    ipBtn.click();
    await flushAll();
  });

  assert.equal(pathnameHistory[pathnameHistory.length - 1], "/ops/traffic");
  const expectedStart = T1 - PRESET_SECONDS["7d"];
  const sp = lastSearchParams();
  assert.equal(sp.get("tab"), "customer");
  assert.equal(sp.get("tr_preset"), "custom");
  assert.equal(sp.get("tr_start"), String(expectedStart));
  assert.equal(sp.get("tr_end"), String(T1));
  assert.equal(sp.get("client_ip"), "198.51.100.8");
  assert.equal(locationHistory.length, 1);

  const customerList = recordedGets.filter((r) =>
    r.url.endsWith("/stats/calls/customer"),
  );
  const customerHist = recordedGets.filter((r) =>
    r.url.endsWith("/stats/calls/customer/histogram"),
  );
  assert.equal(customerList.length, 1);
  assert.equal(customerHist.length, 1);
  assert.equal(customerList[0]?.params?.start_time, expectedStart);
  assert.equal(customerList[0]?.params?.end_time, T1);
  assert.equal(customerHist[0]?.params?.start_time, expectedStart);
  assert.equal(customerHist[0]?.params?.end_time, T1);

  currentNowSec = T1 + 1;
  await renderTree(1);
  assert.equal(
    locationHistory.length,
    1,
    `expected zero secondary URL jump across T1+1, got: ${JSON.stringify(locationHistory)}`,
  );
});
