import { useCallback, useMemo, useState } from "react";
import { useSearchParams } from "react-router";
import { PageHeaderActions, PageHeaderTabs } from "@/components/layout";
import { Tabs, type TabOption } from "@/components/ui";
import { useT } from "@/locales";
import type { ServiceNodeInstance } from "@/types/api/monitoring";
import {
  MERGED_DEFAULT_TAB,
  getMergedRouteTabs,
  type MergedTabId,
} from "@/utils/ops/merged-route-tabs";
import { useOpsAutoRefresh } from "@/utils/ops/useSilentPoll";
import { OpsTimeBar } from "../shared/OpsTimeBar";
import {
  useOpsRole,
  useOpsTabUrl,
  useOpsTimeRangeUrl,
} from "../shared/opsHelpers";
import { AppNodeMetricsPanel } from "./AppNodeMetricsPanel";
import { HealthPanel } from "./HealthPanel";
import { InfraMetricsPanel } from "./InfraMetricsPanel";

type InfraTabId = MergedTabId<"infra">;

const LABEL_MAP: Record<InfraTabId, string> = {
  nodes: "menus.mazbri.opsNodes",
  middleware: "menus.mazbri.infraMiddleware",
  hosts: "menus.mazbri.infraHosts",
};

export function InfraPage() {
  const { t } = useT();
  const [searchParams] = useSearchParams();
  const { isAdmin } = useOpsRole();
  const { timeRange, setTimeRange } = useOpsTimeRangeUrl();
  const {
    autoRefresh,
    setAutoRefresh,
    autoRefreshPaused,
    silentTick,
  } = useOpsAutoRefresh(timeRange);
  const [reloadTick, setReloadTick] = useState(0);
  const initialTab = searchParams.get("tab")?.trim() || null;
  const initialService = searchParams.get("service")?.trim() || null;
  const [selectedNode, setSelectedNodeState] = useState<string | null>(() =>
    initialTab === "middleware" ? null : initialService,
  );
  const [selectedInstance, setSelectedInstance] = useState<string | null>(null);
  const [nodeInstances, setNodeInstances] = useState<ServiceNodeInstance[]>([]);
  const [selectedMiddleware, setSelectedMiddleware] = useState<string | null>(
    () => (initialTab === "middleware" ? initialService : null),
  );

  const setSelectedNode = useCallback((next: string | null) => {
    setSelectedNodeState(next);
    setSelectedInstance(null);
  }, []);

  const tabDefs = useMemo(
    () =>
      getMergedRouteTabs("infra").map((seed) => ({
        ...seed,
        label: t(LABEL_MAP[seed.id]),
      })),
    [t],
  );

  const { visibleTabs, activeTab, setActiveTab } = useOpsTabUrl<InfraTabId>(
    tabDefs,
    MERGED_DEFAULT_TAB.infra,
  );

  const tabOptions = useMemo<TabOption<InfraTabId>[]>(
    () =>
      visibleTabs.map((item) => ({
        key: item.id,
        label: item.label ?? item.id,
      })),
    [visibleTabs],
  );

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-4 min-w-0">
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
          value={timeRange}
          onChange={setTimeRange}
          onRefresh={() => setReloadTick((v) => v + 1)}
          autoRefresh={autoRefresh}
          onAutoRefreshChange={setAutoRefresh}
          autoRefreshPaused={autoRefreshPaused}
        />
      </PageHeaderActions>

      {activeTab === "nodes" && (
        <div className="space-y-4 min-w-0">
          <HealthPanel
            mode="apps"
            timeRange={timeRange}
            reloadTick={reloadTick}
            silentTick={silentTick}
            selectedService={selectedNode}
            onSelectService={setSelectedNode}
            selectedInstance={selectedInstance}
            onSelectInstance={setSelectedInstance}
            onInstancesChange={setNodeInstances}
            autoSelectDefault
            defaultPreferredService="mazbri-gateway"
          />
          <AppNodeMetricsPanel
            selectedService={selectedNode}
            selectedInstance={selectedInstance}
            onSelectInstance={setSelectedInstance}
            instances={nodeInstances}
            timeRange={timeRange}
            reloadTick={reloadTick}
            silentTick={silentTick}
          />
        </div>
      )}

      {activeTab === "middleware" && isAdmin && (
        <div className="space-y-4 min-w-0">
          <HealthPanel
            mode="infra"
            timeRange={timeRange}
            reloadTick={reloadTick}
            silentTick={silentTick}
            selectedService={selectedMiddleware}
            onSelectService={setSelectedMiddleware}
            autoSelectDefault
            defaultPreferredService="postgresql"
          />
          <InfraMetricsPanel
            tab="middleware"
            noteKey="ops.infra.middlewareNote"
            timeRange={timeRange}
            reloadTick={reloadTick}
            silentTick={silentTick}
            selectedService={selectedMiddleware}
          />
        </div>
      )}

      {activeTab === "hosts" && isAdmin && (
        <InfraMetricsPanel
          tab="hosts"
          noteKey="ops.infra.hostsNote"
          timeRange={timeRange}
          reloadTick={reloadTick}
          silentTick={silentTick}
        />
      )}
    </div>
  );
}
