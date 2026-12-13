import { useState } from "react";
import { PageHeaderActions } from "@/components/layout";
import { useOpsAutoRefresh } from "@/utils/ops/useSilentPoll";
import { OpsTimeBar } from "../shared/OpsTimeBar";
import { useOpsRole, useOpsTimeRangeUrl } from "../shared/opsHelpers";
import { BillingPipelinePanel } from "./BillingPipelinePanel";

export function PipelinePage() {
  const { isBiz } = useOpsRole();
  const { timeRange, setTimeRange } = useOpsTimeRangeUrl();
  const {
    autoRefresh,
    setAutoRefresh,
    autoRefreshPaused,
    silentTick,
  } = useOpsAutoRefresh(timeRange);
  const [reloadTick, setReloadTick] = useState(0);

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-4 min-w-0">
      <PageHeaderActions>
        <OpsTimeBar
          className="ml-auto"
          value={timeRange}
          onChange={setTimeRange}
          onRefresh={() => setReloadTick((v) => v + 1)}
          autoRefresh={autoRefresh}
          onAutoRefreshChange={setAutoRefresh}
          autoRefreshPaused={autoRefreshPaused}
        />
      </PageHeaderActions>

      {isBiz && (
        <BillingPipelinePanel
          timeRange={timeRange}
          reloadTick={reloadTick}
          silentTick={silentTick}
        />
      )}
    </div>
  );
}
