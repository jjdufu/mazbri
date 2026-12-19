import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useSearchParams } from "react-router";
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
import {
  clampTimeRangeToRetention,
  rangeFromQuery,
  resolveRetentionRange,
  sameRange,
  shouldSyncTimeRangeUrl,
} from "@/utils/ops/time-range";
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
  const [searchParams, setSearchParams] = useSearchParams();
  const searchParamsRef = useRef(searchParams);
  searchParamsRef.current = searchParams;
  const setSearchParamsRef = useRef(setSearchParams);
  setSearchParamsRef.current = setSearchParams;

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

  const { visibleTabs, activeTab } = useOpsTabUrl<TrafficTabId>(
    tabDefs,
    MERGED_DEFAULT_TAB.traffic,
  );

  const handleTabChange = useCallback(
    (nextTab: TrafficTabId) => {
      const nextMaxDays = nextTab === "traces" ? 3 : 7;
      const current = searchParamsRef.current;
      const next = new URLSearchParams(current);
      next.set("tab", nextTab);
      const prevQueryRange = rangeFromQuery({
        tr_preset: current.get("tr_preset"),
        tr_start: current.get("tr_start"),
        tr_end: current.get("tr_end"),
      });
      const baseRange = prevQueryRange ?? timeRange;
      const nextRange = resolveRetentionRange(baseRange, nextMaxDays);
      if (
        prevQueryRange !== null ||
        shouldSyncTimeRangeUrl(baseRange, nextMaxDays)
      ) {
        next.set("tr_preset", nextRange.preset);
        next.set("tr_start", String(Math.floor(nextRange.start)));
        next.set("tr_end", String(Math.floor(nextRange.end)));
      }
      if (next.toString() === current.toString()) {
        return;
      }
      setSearchParamsRef.current(next, { replace: true });
    },
    [timeRange],
  );

  const maxRetentionDays = activeTab === "traces" ? 3 : 7;
  const { needsUrlClamp, effectiveTimeRange } = useMemo(() => {
    const nowSec = Math.floor(Date.now() / 1000);
    const clampNeeded = shouldSyncTimeRangeUrl(
      timeRange,
      maxRetentionDays,
      nowSec,
    );
    return {
      needsUrlClamp: clampNeeded,
      effectiveTimeRange: clampNeeded
        ? clampTimeRangeToRetention(timeRange, maxRetentionDays, nowSec)
        : timeRange,
    };
  }, [timeRange, maxRetentionDays]);

  useEffect(() => {
    if (!needsUrlClamp || sameRange(effectiveTimeRange, timeRange)) return;
    const current = searchParamsRef.current;
    const next = new URLSearchParams(current);
    if (current.get("tab") && current.get("tab") !== activeTab) {
      next.set("tab", activeTab);
    }
    next.set("tr_preset", effectiveTimeRange.preset);
    next.set("tr_start", String(Math.floor(effectiveTimeRange.start)));
    next.set("tr_end", String(Math.floor(effectiveTimeRange.end)));
    if (next.toString() === current.toString()) return;
    setSearchParamsRef.current(next, { replace: true });
  }, [needsUrlClamp, effectiveTimeRange, timeRange, activeTab]);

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
        testId: `traffic-tab-${item.id}`,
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
            onChange={handleTabChange}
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
