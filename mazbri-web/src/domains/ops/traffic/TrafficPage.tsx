import { useEffect, useMemo, useState } from "react";
import { PageHeaderActions, PageHeaderTabs } from "@/components/layout";
import { Tabs, type TabOption } from "@/components/ui";
import { useT } from "@/locales";
import {
  MERGED_DEFAULT_TAB,
  getMergedRouteTabs,
  type MergedTabId,
} from "@/utils/ops/merged-route-tabs";
import { clampTimeRangeToRetention, sameRange } from "@/utils/ops/time-range";
import { useOpsAutoRefresh } from "@/utils/ops/useSilentPoll";
import { OpsTimeBar } from "../shared/OpsTimeBar";
import { useOpsTabUrl, useOpsTimeRangeUrl } from "../shared/opsHelpers";
import { CallMonitorPanel } from "./CallMonitorPanel";
import { TrafficTracesPanel } from "./TrafficTracesPanel";

type TrafficTabId = MergedTabId<"traffic">;

const LABEL_MAP: Record<TrafficTabId, string> = {
  customer: "ops.calls.tabs.customer",
  upstream: "ops.calls.tabs.upstream",
  traces: "ops.calls.tabs.traces",
};

export function TrafficPage() {
  const { t } = useT();
  const { timeRange, setTimeRange } = useOpsTimeRangeUrl();
  const [reloadTick, setReloadTick] = useState(0);

  const tabDefs = useMemo(
    () =>
      getMergedRouteTabs("traffic").map((seed) => ({
        ...seed,
        label: t(LABEL_MAP[seed.id]),
      })),
    [t],
  );

  const { visibleTabs, activeTab, setActiveTab } = useOpsTabUrl<TrafficTabId>(
    tabDefs,
    MERGED_DEFAULT_TAB.traffic,
  );

  const maxRetentionDays = activeTab === "traces" ? 3 : 7;
  const effectiveTimeRange = useMemo(
    () => clampTimeRangeToRetention(timeRange, maxRetentionDays),
    [timeRange, maxRetentionDays],
  );

  useEffect(() => {
    if (!sameRange(effectiveTimeRange, timeRange)) {
      setTimeRange(effectiveTimeRange);
    }
  }, [effectiveTimeRange, timeRange, setTimeRange]);

  const {
    autoRefresh,
    setAutoRefresh,
    autoRefreshPaused,
    silentTick,
  } = useOpsAutoRefresh(effectiveTimeRange);

  const tabOptions = useMemo<TabOption<TrafficTabId>[]>(
    () =>
      visibleTabs.map((item) => ({
        key: item.id,
        label: item.label ?? item.id,
      })),
    [visibleTabs],
  );

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-3 min-w-0">
      {tabOptions.length > 1 && (
        <PageHeaderTabs>
          <Tabs
            variant="inline"
            items={tabOptions}
            value={activeTab}
            onChange={setActiveTab}
          />
        </PageHeaderTabs>
      )}
      <PageHeaderActions>
        <OpsTimeBar
          value={effectiveTimeRange}
          onChange={setTimeRange}
          maxRetentionDays={maxRetentionDays}
          onRefresh={() => setReloadTick((v) => v + 1)}
          autoRefresh={autoRefresh}
          onAutoRefreshChange={setAutoRefresh}
          autoRefreshPaused={autoRefreshPaused}
        />
      </PageHeaderActions>

      {activeTab === "customer" && (
        <CallMonitorPanel
          mode="customer"
          timeRange={effectiveTimeRange}
          onTimeRangeChange={setTimeRange}
          reloadTick={reloadTick}
          silentTick={silentTick}
        />
      )}

      {activeTab === "upstream" && (
        <CallMonitorPanel
          mode="upstream"
          timeRange={effectiveTimeRange}
          onTimeRangeChange={setTimeRange}
          reloadTick={reloadTick}
          silentTick={silentTick}
        />
      )}

      {activeTab === "traces" && (
        <TrafficTracesPanel
          timeRange={effectiveTimeRange}
          reloadTick={reloadTick}
          silentTick={silentTick}
        />
      )}
    </div>
  );
}
