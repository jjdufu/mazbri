import React, { useCallback, useEffect, useMemo, useState } from "react";
import { useNavigate, useSearchParams } from "react-router";
import { Loader2 } from "lucide-react";
import { Badge, Button, Card, CopyableText, cn } from "@/components/ui";
import { fetchServicesHealth } from "@/api/monitoring";
import { useT } from "@/locales";
import type {
  ComponentStatus,
  ServiceHealthRow,
  ServiceNodeInstance,
} from "@/types/api/monitoring";
import { formatBytes, formatDateTime } from "@/utils/format";
import { formatShortVersion } from "@/utils/ops/components-health";
import { buildInfraRoute } from "@/utils/ops/infra-link";
import {
  filterRowsByGroup,
  formatCpuCoresDisplay,
  serviceHasPostgresPool,
  type HealthPanelMode,
} from "@/utils/ops/service-topology";
import type { TimeRangeValue } from "@/utils/ops/time-range";
import { buildTraceSearchRoute } from "@/utils/ops/trace-link";
import { showErrorToast } from "@/utils/ui/message-guard";
import {
  ServiceHexagonGrid,
  type HexagonNode,
  type HexagonStatus,
} from "../shared/ServiceHexagonGrid";
import { toLocationHref, useOpsRole } from "../shared/opsHelpers";

export interface HealthPanelProps {
  mode?: HealthPanelMode;
  timeRange: TimeRangeValue;
  reloadTick: number;
  silentTick?: number;
  selectedService?: string | null;
  onSelectService?: (next: string | null) => void;
  selectedInstance?: string | null;
  onSelectInstance?: (next: string | null) => void;
  onInstancesChange?: (instances: ServiceNodeInstance[]) => void;
  autoSelectDefault?: boolean;
  defaultPreferredService?: string;
}

function mapComponentStatus(status?: ComponentStatus): HexagonStatus {
  switch (status) {
    case "green":
      return "healthy";
    case "yellow":
      return "degraded";
    case "red":
      return "down";
    default:
      return "unknown";
  }
}

function healthStatusOf(row: ServiceHealthRow): HexagonStatus {
  if (row.status) {
    return mapComponentStatus(row.status);
  }
  if (!row.health_ok) return "down";
  if (row.ready === false) return "degraded";
  return "healthy";
}

function statusBadgeVariant(
  row: ServiceHealthRow,
): "success" | "warning" | "danger" | "neutral" {
  const s = healthStatusOf(row);
  if (s === "healthy") return "success";
  if (s === "degraded") return "warning";
  if (s === "down") return "danger";
  return "neutral";
}

const INSTANCE_DOT_CLASS: Record<HexagonStatus, string> = {
  healthy: "bg-success-fg",
  degraded: "bg-warning-fg",
  down: "bg-danger-fg",
  unknown: "bg-muted-foreground",
};

function resolveNodeCounts(row: ServiceHealthRow): {
  healthy: number;
  total: number;
} {
  const instList = row.instances ?? [];
  const total =
    row.total_instances !== undefined && row.total_instances > 0
      ? row.total_instances
      : Math.max(1, instList.length);
  const healthy =
    row.healthy_instances !== undefined
      ? row.healthy_instances
      : instList.length > 0
        ? instList.filter((i) => i.health_ok && i.ready !== false).length
        : row.health_ok
          ? 1
          : 0;
  return { healthy, total };
}

function fallbackHostIp(instance: string): string {
  const trimmed = instance.trim();
  if (!trimmed) return "";
  if (trimmed.startsWith("[")) {
    const end = trimmed.indexOf("]");
    return end > 1 ? trimmed.slice(1, end) : trimmed;
  }
  const colonIdx = trimmed.lastIndexOf(":");
  if (colonIdx > 0 && !trimmed.slice(0, colonIdx).includes(":")) {
    const host = trimmed.slice(0, colonIdx);
    if (/^\d{1,3}(\.\d{1,3}){3}$/.test(host)) {
      return host;
    }
  }
  return "";
}

export function HealthPanel({
  mode = "apps",
  timeRange,
  reloadTick,
  silentTick = 0,
  selectedService: controlledSelected,
  onSelectService,
  selectedInstance = null,
  onSelectInstance,
  onInstancesChange,
  autoSelectDefault = false,
  defaultPreferredService,
}: HealthPanelProps) {
  const { t } = useT();
  const navigate = useNavigate();
  const [searchParams] = useSearchParams();
  const { isAdmin } = useOpsRole();

  const [loading, setLoading] = useState(false);
  const [rows, setRows] = useState<ServiceHealthRow[]>([]);
  const [internalSelected, setInternalSelected] = useState<string | null>(
    () => searchParams.get("service")?.trim() || null,
  );
  const userClearedRef = React.useRef(false);

  const isControlled = controlledSelected !== undefined;
  const selectedService = isControlled ? controlledSelected : internalSelected;
  const setSelectedService = useCallback(
    (next: string | null, fromUserClear = false) => {
      if (fromUserClear) {
        userClearedRef.current = true;
      } else if (next !== null) {
        userClearedRef.current = false;
      }
      if (!isControlled) setInternalSelected(next);
      onSelectService?.(next);
    },
    [isControlled, onSelectService],
  );

  const queryService = searchParams.get("service")?.trim() || null;
  useEffect(() => {
    if (queryService) setSelectedService(queryService);
  }, [queryService, setSelectedService]);

  const filteredRows = useMemo(
    () => filterRowsByGroup(rows, mode),
    [rows, mode],
  );

  const lastSilentTickRef = React.useRef(silentTick);
  const loadingRef = React.useRef(false);
  loadingRef.current = loading;

  const load = useCallback(
    async (silent = false) => {
      if (!silent) setLoading(true);
      try {
        const list = await fetchServicesHealth();
        setRows(list ?? []);
      } catch (error) {
        if (!silent) {
          showErrorToast(
            error instanceof Error
              ? error.message
              : t("ops.services.loadFailed"),
          );
        }
      } finally {
        setLoading(false);
      }
    },
    [t],
  );

  useEffect(() => {
    void load(false);
  }, [load, reloadTick]);

  useEffect(() => {
    if (silentTick === lastSilentTickRef.current) return;
    lastSilentTickRef.current = silentTick;
    if (loadingRef.current) return;
    void load(true);
  }, [silentTick, load]);

  useEffect(() => {
    if (
      selectedService &&
      filteredRows.length > 0 &&
      !filteredRows.some((r) => r.service === selectedService)
    ) {
      setSelectedService(null);
      return;
    }
    if (
      autoSelectDefault &&
      !userClearedRef.current &&
      !selectedService &&
      filteredRows.length > 0
    ) {
      const pref = (defaultPreferredService ?? "").trim().toLowerCase();
      const matched = pref
        ? filteredRows.find((r) => {
            const svc = r.service.toLowerCase();
            return svc === pref || svc.includes(pref) || pref.includes(svc);
          })
        : undefined;
      setSelectedService((matched ?? filteredRows[0])!.service);
    }
  }, [
    filteredRows,
    selectedService,
    setSelectedService,
    autoSelectDefault,
    defaultPreferredService,
  ]);

  const selectedRow = useMemo(
    () => filteredRows.find((r) => r.service === selectedService) ?? null,
    [filteredRows, selectedService],
  );

  useEffect(() => {
    onInstancesChange?.(selectedRow?.instances ?? []);
  }, [selectedRow, onInstancesChange]);

  const statusText = useCallback(
    (row: ServiceHealthRow) => {
      const statusKey = row.status ?? (row.health_ok ? "green" : "red");
      return t(`ops.components.statusName.${statusKey}`);
    },
    [t],
  );

  const instanceStatusText = useCallback(
    (inst: ServiceNodeInstance) =>
      t(`ops.components.statusName.${inst.status}`),
    [t],
  );

  const reasonsText = useCallback(
    (row: ServiceHealthRow) => {
      if (!row.reasons || row.reasons.length === 0) return "—";
      return row.reasons
        .map((r) => t(`ops.components.reason.${r}`))
        .join("、");
    },
    [t],
  );

  const resolveBadge = useCallback(
    (row: ServiceHealthRow) => {
      if (row.reasons && row.reasons.length > 0) {
        return t(`ops.components.reason.${row.reasons[0]}`);
      }
      const shortVer = formatShortVersion(row.version);
      if (shortVer) return shortVer;
      return t(`ops.components.group.${row.group ?? "app"}`);
    },
    [t],
  );

  const buildTooltipLines = useCallback(
    (row: ServiceHealthRow): string[] => {
      const { healthy, total } = resolveNodeCounts(row);
      const lines: string[] = [
        `${row.name || row.service} (${row.service})`,
        `${t("ops.components.status")}：${statusText(row)}`,
        `${t("ops.services.columns.nodeCount")}：${t("ops.services.nodesSummary", { healthy, total })}`,
      ];
      const ips = (row.instances ?? [])
        .map((i) => i.node_ip || fallbackHostIp(i.instance) || i.instance)
        .filter(Boolean);
      if (ips.length > 0) {
        const preview = ips.slice(0, 3).join(", ");
        const suffix = ips.length > 3 ? ` (+${ips.length - 3})` : "";
        lines.push(`${t("ops.services.instanceColumns.nodeIp")}：${preview}${suffix}`);
      }
      if (row.reasons && row.reasons.length > 0) {
        lines.push(reasonsText(row));
      }
      if (row.version) {
        lines.push(`${t("ops.components.version")}：v${row.version}`);
      }
      if (row.cpu_cores !== null && row.cpu_cores !== undefined) {
        lines.push(
          `CPU：${formatCpuCoresDisplay(row.cpu_cores, t("ops.components.cores"))}`,
        );
      }
      if (row.memory_bytes !== null && row.memory_bytes !== undefined) {
        lines.push(
          `${t("ops.components.memory")}：${formatBytes(row.memory_bytes)}`,
        );
      }
      return lines;
    },
    [t, statusText, reasonsText],
  );

  const abnormalCount = useMemo(
    () =>
      filteredRows.filter((r) =>
        r.status ? r.status !== "green" : !r.health_ok || r.ready === false,
      ).length,
    [filteredRows],
  );

  const clusterInstanceTotals = useMemo(() => {
    let healthy = 0;
    let total = 0;
    for (const r of filteredRows) {
      const c = resolveNodeCounts(r);
      healthy += c.healthy;
      total += c.total;
    }
    return { healthy, total };
  }, [filteredRows]);

  const hexagonNodes = useMemo<HexagonNode[]>(
    () =>
      filteredRows.map((row) => {
        const { healthy, total } = resolveNodeCounts(row);
        return {
          id: row.service,
          label: row.name || row.service,
          status: healthStatusOf(row),
          badge: resolveBadge(row),
          meta: `${healthy}/${total}`,
          tooltipLines: buildTooltipLines(row),
        };
      }),
    [filteredRows, resolveBadge, buildTooltipLines],
  );

  const isSelectedApp = (selectedRow?.group ?? "app") === "app";

  const openTraces = useCallback(
    (row: ServiceHealthRow) => {
      if (!isAdmin) return;
      void navigate(
        toLocationHref(
          buildTraceSearchRoute({
            start: timeRange.start,
            end: timeRange.end,
            filters: { service: row.service },
          }),
        ),
      );
    },
    [isAdmin, navigate, timeRange.start, timeRange.end],
  );

  const boolText = (val: boolean | null | undefined) => {
    if (val === null || val === undefined) return "—";
    return val ? t("ops.services.ok") : t("ops.services.down");
  };

  const containerText = (row: ServiceHealthRow) => {
    if (row.container_running === true) return t("ops.services.containerRunning");
    if (row.container_running === false) return t("ops.services.containerStopped");
    if (row.group === "middleware" && row.health_ok) {
      return t("ops.services.containerExternal");
    }
    return "—";
  };

  const cardTitle =
    mode === "apps"
      ? t("ops.services.appHexagonTitle")
      : t("ops.services.infraHexagonTitle");

  const selectedNodeCounts = selectedRow
    ? resolveNodeCounts(selectedRow)
    : { healthy: 0, total: 0 };
  const selectedInstances = selectedRow?.instances ?? [];
  const canFilterByInstance = Boolean(
    isSelectedApp && isAdmin && onSelectInstance,
  );

  const summaryItems = useMemo(() => {
    if (!selectedRow) return [];
    const items: { key: string; label: React.ReactNode; value: React.ReactNode }[] = [];
    const appGroup = (selectedRow.group ?? "app") === "app";

    if (!appGroup) {
      items.push({
        key: "group",
        label: t("ops.services.columns.group"),
        value: t(`ops.components.group.${selectedRow.group ?? "middleware"}`),
      });
    }

    items.push({
      key: "nodes",
      label: t("ops.services.columns.nodeCount"),
      value: (
        <span className="font-mono-tech tabular-nums">
          {t("ops.services.nodesSummary", {
            healthy: selectedNodeCounts.healthy,
            total: selectedNodeCounts.total,
          })}
        </span>
      ),
    });

    items.push({
      key: "health",
      label: t("ops.services.columns.health"),
      value: (
        <span
          className={cn(
            "font-medium",
            selectedRow.health_ok ? "text-success-fg" : "text-danger-fg",
          )}
        >
          {boolText(selectedRow.health_ok)}
        </span>
      ),
    });

    if (appGroup) {
      items.push({
        key: "ready",
        label: t("ops.services.columns.ready"),
        value:
          selectedRow.ready === null || selectedRow.ready === undefined ? (
            <span className="text-muted-foreground">—</span>
          ) : (
            <span
              className={cn(
                "font-medium",
                selectedRow.ready ? "text-success-fg" : "text-warning-fg",
              )}
            >
              {boolText(selectedRow.ready)}
            </span>
          ),
      });
      items.push({
        key: "configCenter",
        label: t("ops.services.columns.configCenter"),
        value: boolText(selectedRow.config_center),
      });
    }

    items.push({
      key: "container",
      label: t("ops.services.columns.container"),
      value: containerText(selectedRow),
    });

    if (appGroup || (selectedRow.cpu_cores !== null && selectedRow.cpu_cores !== undefined)) {
      items.push({
        key: "cpu",
        label: t("ops.services.columns.cpu"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {formatCpuCoresDisplay(
              selectedRow.cpu_cores,
              t("ops.components.cores"),
            )}
          </span>
        ),
      });
    }

    if (appGroup || (selectedRow.memory_bytes !== null && selectedRow.memory_bytes !== undefined)) {
      items.push({
        key: "memory",
        label: t("ops.services.columns.memory"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {selectedRow.memory_bytes !== null &&
            selectedRow.memory_bytes !== undefined
              ? formatBytes(selectedRow.memory_bytes)
              : "—"}
          </span>
        ),
      });
    }

    if (appGroup) {
      items.push({
        key: "fds",
        label: t("ops.services.columns.fds"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {selectedRow.open_fds !== null && selectedRow.open_fds !== undefined
              ? selectedRow.open_fds.toFixed(0)
              : "—"}
          </span>
        ),
      });
      items.push({
        key: "tokio",
        label: t("ops.services.columns.tokio"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {selectedRow.tokio_busy !== null &&
            selectedRow.tokio_busy !== undefined
              ? `${(selectedRow.tokio_busy * 100).toFixed(1)}%`
              : "—"}
          </span>
        ),
      });
      items.push({
        key: "dbPool",
        label: t("ops.services.columns.dbPool"),
        value: !serviceHasPostgresPool(selectedRow.service) ? (
          <span className="text-muted-foreground">
            {t("ops.services.notApplicable")}
          </span>
        ) : selectedRow.db_pool_usage === null ||
          selectedRow.db_pool_usage === undefined ? (
          <span className="text-warning-fg">
            {t("ops.services.unreported")}
          </span>
        ) : (
          <span className="font-mono-tech tabular-nums">
            {(selectedRow.db_pool_usage * 100).toFixed(1)}%
          </span>
        ),
      });
      items.push({
        key: "panic",
        label: t("ops.services.columns.panic"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {selectedRow.panic_count !== null &&
            selectedRow.panic_count !== undefined
              ? selectedRow.panic_count.toFixed(0)
              : "—"}
          </span>
        ),
      });
    }

    if (appGroup || (selectedRow.restarts_1h !== null && selectedRow.restarts_1h !== undefined)) {
      items.push({
        key: "restarts1h",
        label: t("ops.services.columns.restarts1h"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {selectedRow.restarts_1h !== null &&
            selectedRow.restarts_1h !== undefined
              ? selectedRow.restarts_1h.toFixed(0)
              : "—"}
          </span>
        ),
      });
    }

    if (appGroup || selectedRow.last_restart_ts) {
      items.push({
        key: "restart",
        label: t("ops.services.columns.restart"),
        value: (
          <span className="font-mono-tech tabular-nums">
            {selectedRow.last_restart_ts
              ? formatDateTime(selectedRow.last_restart_ts)
              : "—"}
          </span>
        ),
      });
    }

    if (appGroup || selectedRow.version) {
      items.push({
        key: "version",
        label: t("ops.services.columns.version"),
        value: <span className="font-mono-tech">{selectedRow.version || "—"}</span>,
      });
    }

    if (selectedRow.reasons && selectedRow.reasons.length > 0) {
      items.push({
        key: "reasons",
        label: t("ops.services.columns.reasons"),
        value: <span className="text-warning-fg">{reasonsText(selectedRow)}</span>,
      });
    }

    return items;
  }, [selectedRow, selectedNodeCounts, t, reasonsText]);

  return (
    <div className="space-y-4 min-w-0 shrink-0">
      <Card className="overflow-hidden shrink-0">
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle px-4 py-3">
          <div className="flex items-center gap-2">
            <h3 className="text-xs font-semibold text-foreground">{cardTitle}</h3>
            {!selectedRow && filteredRows.length > 0 && (
              <span className="text-[11px] text-muted-foreground">
                · {t("ops.services.clickHexagonHint")}
              </span>
            )}
          </div>
          {filteredRows.length > 0 && (
            <div className="flex flex-wrap items-center gap-3 text-xs">
              <span className="font-mono-tech tabular-nums text-muted-foreground">
                {t("ops.services.topologyInstances", {
                  healthy: clusterInstanceTotals.healthy,
                  total: clusterInstanceTotals.total,
                })}
              </span>
              <span
                className={cn(
                  "font-semibold font-mono-tech tabular-nums",
                  abnormalCount > 0 ? "text-danger-fg" : "text-success-fg",
                )}
              >
                {abnormalCount > 0
                  ? t("ops.components.abnormalOf", {
                      n: abnormalCount,
                      total: filteredRows.length,
                    })
                  : t("ops.components.allHealthy", {
                      total: filteredRows.length,
                    })}
              </span>
            </div>
          )}
        </div>
        <div className="relative px-4 py-3.5">
          {loading && filteredRows.length === 0 ? (
            <div className="flex items-center justify-center gap-2 py-8 text-xs text-muted-foreground">
              <Loader2 className="h-4 w-4 animate-spin text-primary" />
              <span>{t("layout.loading")}</span>
            </div>
          ) : (
            <ServiceHexagonGrid
              nodes={hexagonNodes}
              selectedId={selectedService}
              onSelect={setSelectedService}
              emptyText={t("ops.services.empty")}
            />
          )}
        </div>
      </Card>

      {selectedRow && (
        <Card className="overflow-hidden">
          <div className="flex flex-wrap items-center justify-between gap-3 px-5 pt-4 pb-3">
            <div className="flex flex-wrap items-center gap-2 min-w-0">
              <h3 className="text-sm font-semibold text-foreground">
                {t("ops.services.detailTitle", {
                  name: selectedRow.name || selectedRow.service,
                })}
              </h3>
              <code className="rounded-md bg-muted px-1.5 py-0.5 text-[11px] font-mono-tech text-muted-foreground">
                {selectedRow.service}
              </code>
              <Badge variant={statusBadgeVariant(selectedRow)}>
                {statusText(selectedRow)}
              </Badge>
              <Badge
                variant={
                  selectedNodeCounts.healthy < selectedNodeCounts.total
                    ? "warning"
                    : "xblue"
                }
              >
                {t("ops.services.nodesSummary", {
                  healthy: selectedNodeCounts.healthy,
                  total: selectedNodeCounts.total,
                })}
              </Badge>
            </div>
            <div className="flex flex-wrap items-center gap-2">
              {isSelectedApp && isAdmin && (
                <Button
                  type="button"
                  variant="link"
                  size="xs"
                  onClick={() => openTraces(selectedRow)}
                >
                  {t("ops.services.openTraces")}
                </Button>
              )}
              {!isSelectedApp &&
                selectedRow.service === "cadvisor" &&
                isAdmin && (
                  <Button
                    type="button"
                    variant="link"
                    size="xs"
                    onClick={() =>
                      void navigate(
                        toLocationHref(buildInfraRoute({ tab: "hosts" })),
                      )
                    }
                  >
                    {t("ops.services.openHosts")}
                  </Button>
                )}
              <Button
                type="button"
                variant="ghost"
                size="xs"
                onClick={() => setSelectedService(null, true)}
              >
                {t("ops.services.clearSelection")}
              </Button>
            </div>
          </div>

          <div className="px-5 pb-4 space-y-4">
            <dl className="grid grid-cols-2 gap-x-6 gap-y-3 rounded-lg bg-muted/35 px-4 py-3.5 text-xs sm:grid-cols-3 lg:grid-cols-5">
              {summaryItems.map((item) => (
                <div key={item.key} className="min-w-0 space-y-1">
                  <dt className="text-[11px] text-muted-foreground">
                    {item.label}
                  </dt>
                  <dd className="min-w-0 truncate text-foreground">
                    {item.value}
                  </dd>
                </div>
              ))}
            </dl>

            {selectedInstances.length > 0 && (
              <section className="space-y-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex items-center gap-2">
                    <h4 className="text-xs font-semibold text-foreground">
                      {t("ops.services.instancesTitle")}
                    </h4>
                    <span className="text-[11px] font-mono-tech tabular-nums text-muted-foreground">
                      ({selectedInstances.length})
                    </span>
                  </div>
                  {canFilterByInstance && (
                    <div className="flex items-center gap-2 text-[11px] text-muted-foreground">
                      {selectedInstance && selectedInstance !== "*" ? (
                        <Button
                          type="button"
                          variant="ghost"
                          size="xs"
                          onClick={() => onSelectInstance?.(null)}
                        >
                          {t("ops.services.instanceFilterAll")}
                        </Button>
                      ) : (
                        <span>{t("ops.services.instanceClickHint")}</span>
                      )}
                    </div>
                  )}
                </div>

                <div className="overflow-x-auto rounded-lg bg-muted/25 px-3.5 py-1.5">
                  <table className="w-full border-collapse text-xs text-foreground">
                    <thead>
                      <tr className="border-b border-border-subtle/55 text-[11px] text-muted-foreground">
                        <th className="h-8 pr-3 text-left font-medium whitespace-nowrap">
                          {t("ops.services.instanceColumns.nodeIp")}
                        </th>
                        <th className="h-8 px-3 text-left font-medium whitespace-nowrap">
                          {t("ops.services.instanceColumns.instance")}
                        </th>
                        {!isSelectedApp && (
                          <th className="h-8 px-3 text-left font-medium whitespace-nowrap">
                            {t("ops.services.instanceColumns.endpoint")}
                          </th>
                        )}
                        <th className="h-8 px-3 text-left font-medium whitespace-nowrap">
                          {t("ops.services.instanceColumns.status")}
                        </th>
                        {isSelectedApp && (
                          <th className="h-8 px-3 text-left font-medium whitespace-nowrap">
                            {t("ops.services.instanceColumns.probes")}
                          </th>
                        )}
                        <th className="h-8 px-3 text-right font-medium whitespace-nowrap">
                          {t("ops.services.instanceColumns.cpu")}
                        </th>
                        <th className="h-8 px-3 text-right font-medium whitespace-nowrap">
                          {t("ops.services.instanceColumns.memory")}
                        </th>
                        {isSelectedApp && (
                          <>
                            <th className="h-8 px-3 text-right font-medium whitespace-nowrap">
                              {t("ops.services.instanceColumns.fds")}
                            </th>
                            <th className="h-8 px-3 text-right font-medium whitespace-nowrap">
                              {t("ops.services.instanceColumns.tokio")}
                            </th>
                            <th className="h-8 px-3 text-right font-medium whitespace-nowrap">
                              {t("ops.services.instanceColumns.dbPool")}
                            </th>
                            <th className="h-8 px-3 text-left font-medium whitespace-nowrap">
                              {t("ops.services.instanceColumns.version")}
                            </th>
                          </>
                        )}
                        <th className="h-8 pl-3 text-right font-medium whitespace-nowrap">
                          {t("ops.services.instanceColumns.restart")}
                        </th>
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-border-subtle/45">
                      {selectedInstances.map((inst) => {
                        const hexStatus = mapComponentStatus(inst.status);
                        const resolvedIp =
                          inst.node_ip || fallbackHostIp(inst.instance);
                        const rowSelected =
                          canFilterByInstance &&
                          selectedInstance === inst.instance;
                        return (
                          <tr
                            key={inst.instance}
                            onClick={
                              canFilterByInstance
                                ? (e) => {
                                    if (
                                      (e.target as HTMLElement).closest("button")
                                    ) {
                                      return;
                                    }
                                    onSelectInstance?.(
                                      rowSelected ? null : inst.instance,
                                    );
                                  }
                                : undefined
                            }
                            className={cn(
                              "transition-colors",
                              canFilterByInstance && "cursor-pointer",
                              rowSelected
                                ? "bg-xblue-soft/75"
                                : "hover:bg-hover-bg/60",
                            )}
                          >
                            <td className="py-2 pr-3 whitespace-nowrap">
                              {resolvedIp ? (
                                <CopyableText value={resolvedIp} mono />
                              ) : (
                                <span className="text-muted-foreground">—</span>
                              )}
                            </td>
                            <td className="px-3 py-2 whitespace-nowrap">
                              <CopyableText value={inst.instance} mono />
                            </td>
                            {!isSelectedApp && (
                              <td className="px-3 py-2 whitespace-nowrap text-muted-foreground">
                                {inst.endpoint ? (
                                  <CopyableText value={inst.endpoint} mono />
                                ) : (
                                  "—"
                                )}
                              </td>
                            )}
                            <td className="px-3 py-2 whitespace-nowrap">
                              <span className="inline-flex items-center gap-1.5">
                                <span
                                  className={cn(
                                    "h-1.5 w-1.5 rounded-full shrink-0",
                                    INSTANCE_DOT_CLASS[hexStatus],
                                  )}
                                />
                                <span>{instanceStatusText(inst)}</span>
                              </span>
                            </td>
                            {isSelectedApp && (
                              <td className="px-3 py-2 whitespace-nowrap text-muted-foreground">
                                <span
                                  className={
                                    inst.health_ok
                                      ? "text-foreground"
                                      : "text-danger-fg"
                                  }
                                >
                                  {boolText(inst.health_ok)}
                                </span>
                                <span className="mx-1 text-muted-foreground/60">
                                  /
                                </span>
                                <span
                                  className={
                                    inst.ready === false
                                      ? "text-warning-fg"
                                      : "text-foreground"
                                  }
                                >
                                  {boolText(inst.ready)}
                                </span>
                              </td>
                            )}
                            <td className="px-3 py-2 text-right font-mono-tech tabular-nums whitespace-nowrap">
                              {formatCpuCoresDisplay(
                                inst.cpu_cores,
                                t("ops.components.cores"),
                              )}
                            </td>
                            <td className="px-3 py-2 text-right font-mono-tech tabular-nums whitespace-nowrap">
                              {inst.memory_bytes !== null &&
                              inst.memory_bytes !== undefined
                                ? formatBytes(inst.memory_bytes)
                                : "—"}
                            </td>
                            {isSelectedApp && (
                              <>
                                <td className="px-3 py-2 text-right font-mono-tech tabular-nums whitespace-nowrap">
                                  {inst.open_fds !== null &&
                                  inst.open_fds !== undefined
                                    ? inst.open_fds.toFixed(0)
                                    : "—"}
                                </td>
                                <td className="px-3 py-2 text-right font-mono-tech tabular-nums whitespace-nowrap">
                                  {inst.tokio_busy !== null &&
                                  inst.tokio_busy !== undefined
                                    ? `${(inst.tokio_busy * 100).toFixed(1)}%`
                                    : "—"}
                                </td>
                                <td className="px-3 py-2 text-right font-mono-tech tabular-nums whitespace-nowrap">
                                  {!serviceHasPostgresPool(
                                    selectedRow.service,
                                  ) ? (
                                    <span className="font-sans text-muted-foreground">
                                      {t("ops.services.notApplicable")}
                                    </span>
                                  ) : inst.db_pool_usage !== null &&
                                    inst.db_pool_usage !== undefined ? (
                                    `${(inst.db_pool_usage * 100).toFixed(1)}%`
                                  ) : (
                                    "—"
                                  )}
                                </td>
                                <td className="px-3 py-2 font-mono-tech whitespace-nowrap">
                                  {formatShortVersion(inst.version) ||
                                    inst.version ||
                                    "—"}
                                </td>
                              </>
                            )}
                            <td className="py-2 pl-3 text-right font-mono-tech tabular-nums whitespace-nowrap text-muted-foreground">
                              {inst.last_restart_ts
                                ? formatDateTime(inst.last_restart_ts)
                                : "—"}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              </section>
            )}
          </div>
        </Card>
      )}
    </div>
  );
}
