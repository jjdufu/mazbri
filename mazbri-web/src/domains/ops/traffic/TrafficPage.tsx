import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createPayloadExportTicket } from "@/api/call-monitor";
import { PageHeaderActions, PageHeaderTabs } from "@/components/layout";
import { Tabs, type TabOption } from "@/components/ui";
import { useT } from "@/locales";
import type { PayloadVaultLookupRequest } from "@/types/api/call-monitor";
import {
  MERGED_DEFAULT_TAB,
  getMergedRouteTabs,
  type MergedTabId,
} from "@/utils/ops/merged-route-tabs";
import { clampTimeRangeToRetention, sameRange } from "@/utils/ops/time-range";
import { useOpsAutoRefresh } from "@/utils/ops/useSilentPoll";
import { showErrorToast } from "@/utils/ui/message-guard";
import { OpsTimeBar } from "../shared/OpsTimeBar";
import { useOpsTabUrl, useOpsTimeRangeUrl } from "../shared/opsHelpers";
import { CallMonitorPanel } from "./CallMonitorPanel";
import {
  PayloadVaultExportModal,
  PayloadVaultStepUpModal,
} from "./PayloadVaultSection";
import {
  getHttpStatusFromError,
  matchVaultKeySequence,
  shouldIgnoreVaultKeyEvent,
  type KeystrokeEntry,
} from "./payload-vault-helpers";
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
  const [stepUpModalOpen, setStepUpModalOpen] = useState(false);
  const [vaultDeadlineMs, setVaultDeadlineMs] = useState<number | null>(null);
  const [vaultEpoch, setVaultEpoch] = useState(0);
  const [exportingVaultTicket, setExportingVaultTicket] = useState(false);
  const [exportModalState, setExportModalState] = useState<{
    ticket: string;
    requestId: string;
    attemptOrder: number;
  } | null>(null);
  const keyBufferRef = useRef<KeystrokeEntry[]>([]);

  const vaultActive = vaultDeadlineMs !== null;

  useEffect(() => {
    if (typeof window === "undefined") return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (shouldIgnoreVaultKeyEvent(event)) {
        return;
      }
      const { matched, nextBuffer } = matchVaultKeySequence(
        keyBufferRef.current,
        event.code,
        Date.now(),
      );
      keyBufferRef.current = nextBuffer;
      if (matched) {
        setStepUpModalOpen(true);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
    };
  }, []);

  useEffect(() => {
    if (vaultDeadlineMs === null) return;
    const remainingMs = Math.max(0, vaultDeadlineMs - Date.now());
    const timer = window.setTimeout(() => {
      setVaultDeadlineMs(null);
    }, remainingMs);
    return () => {
      window.clearTimeout(timer);
    };
  }, [vaultDeadlineMs]);

  const handleVaultUnlocked = useCallback((remainingSecs: number) => {
    const clampedSecs = Math.max(0, remainingSecs);
    if (clampedSecs <= 0) {
      setVaultDeadlineMs(null);
      return;
    }
    setVaultDeadlineMs(Date.now() + clampedSecs * 1000);
    setVaultEpoch((prev) => prev + 1);
  }, []);

  const handleVaultExpired = useCallback(() => {
    setVaultDeadlineMs(null);
  }, []);

  const handleStartEncryptedExport = useCallback(
    async (lookup: PayloadVaultLookupRequest) => {
      if (exportingVaultTicket) return;
      setExportingVaultTicket(true);
      try {
        const res = await createPayloadExportTicket(lookup);
        setExportModalState({
          ticket: res.export_ticket,
          requestId: lookup.request_id,
          attemptOrder: lookup.attempt_order,
        });
      } catch (error) {
        if (getHttpStatusFromError(error) === 403) {
          setVaultDeadlineMs(null);
          return;
        }
        showErrorToast(t("operations.monitoring.messages.exportFailed"));
      } finally {
        setExportingVaultTicket(false);
      }
    },
    [exportingVaultTicket, t],
  );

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
          vaultActive={vaultActive}
          vaultEpoch={vaultEpoch}
          exportingVaultTicket={exportingVaultTicket}
          onVaultExpired={handleVaultExpired}
          onStartEncryptedExport={(lookup) => {
            void handleStartEncryptedExport(lookup);
          }}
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

      <PayloadVaultStepUpModal
        open={stepUpModalOpen}
        onClose={() => setStepUpModalOpen(false)}
        onUnlocked={handleVaultUnlocked}
      />

      <PayloadVaultExportModal
        open={exportModalState !== null}
        exportTicket={exportModalState?.ticket ?? null}
        requestId={exportModalState?.requestId ?? ""}
        attemptOrder={exportModalState?.attemptOrder ?? 0}
        onClose={() => setExportModalState(null)}
      />
    </div>
  );
}
