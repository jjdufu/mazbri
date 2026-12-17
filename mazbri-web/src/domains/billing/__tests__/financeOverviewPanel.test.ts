import assert from "node:assert/strict";
import { afterEach, mock, test } from "node:test";
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router";
import type { FinanceOverview } from "@/api/billing-ops";
import { getChartThemeTokens } from "@/components/charts";
import httpApi from "@/utils/http";
import {
  FinanceOverviewPanel,
  buildFinanceTrendOption,
} from "../panels/FinanceOverviewPanel";

let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;

afterEach(async () => {
  mock.restoreAll();
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
});

test("FinanceOverviewPanel renders 6 KPI StatCards including cbpro_revenue_total and saved_upstream_cost_total", async () => {
  const overviewPayload: FinanceOverview = {
    window: {
      start: "2026-12-01",
      end: "2026-12-17",
      semantics: "UTC+8",
      label: "近 17 日",
    },
    days: [],
    revenue_total: "120.500000",
    cost_total: "40.000000",
    cost_status: "ok",
    margin_total: "80.500000",
    margin_rate: 66.8,
    cbpro_revenue_total: "30.250000",
    saved_upstream_cost_total: "18.750000",
    inverted_days: [],
  };

  mock.method(httpApi, "get", async (config: { url?: string }) => {
    if (config.url?.includes("/finance/overview")) return overviewPayload;
    if (config.url?.includes("/finance/ranks")) {
      return {
        window: overviewPayload.window,
        by_tenant: [],
        by_product: [],
        by_supplier: [],
      };
    }
    return [];
  });

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  await act(async () => {
    root!.render(
      React.createElement(
        MemoryRouter,
        null,
        React.createElement(FinanceOverviewPanel, { days: 30 }),
      ),
    );
    await new Promise((r) => setTimeout(r, 20));
  });

  const panel = mountEl.querySelector(
    '[data-testid="billing-finance-overview-panel"]',
  );
  assert.ok(panel);
  assert.ok(panel.textContent?.includes("直出收入"));
  assert.ok(panel.textContent?.includes("节约采购成本"));
  assert.ok(panel.textContent?.includes("30.25"));
  assert.ok(panel.textContent?.includes("18.75"));
});

test("buildFinanceTrendOption includes daily cbpro_revenue and saved_upstream_cost series and tooltip formatting", () => {
  const option = buildFinanceTrendOption({
    dayList: [
      {
        day: "2026-12-16",
        revenue: "120.50",
        cost: "40.00",
        cost_status: "ok",
        margin: "80.50",
        margin_rate: 66.8,
        cbpro_revenue: "30.25",
        saved_upstream_cost: "18.75",
      },
    ],
    costUnavailable: false,
    tokens: getChartThemeTokens(false),
    t: (key) => key,
  }) as {
    series: Array<{ name: string; data: number[]; type: string }>;
    tooltip: { formatter: (entries: unknown) => string };
  };

  assert.equal(option.series.length, 5);
  const cbproSeries = option.series.find(
    (s) => s.name === "ops.finance.cbproRevenue",
  );
  const savedSeries = option.series.find(
    (s) => s.name === "ops.finance.savedUpstreamCost",
  );
  assert.deepEqual(cbproSeries?.data, [30.25]);
  assert.deepEqual(savedSeries?.data, [18.75]);

  const html = option.tooltip.formatter([
    {
      axisValueLabel: "2026-12-16",
      seriesName: "ops.finance.cbproRevenue",
      value: 30.25,
    },
    {
      axisValueLabel: "2026-12-16",
      seriesName: "ops.finance.savedUpstreamCost",
      value: 18.75,
    },
  ]);
  assert.ok(html.includes("¥30.25"));
  assert.ok(html.includes("¥18.75"));
});
