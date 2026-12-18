import { useCallback, useEffect, useMemo, useState } from "react";
import { useNavigate, useSearchParams } from "react-router";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import { BellOff, X } from "lucide-react";
import {
  DEFAULT_PAGE_SIZE,
  ActionChip,
  Badge,
  Button,
  CopyableText,
  DataTablePage,
  DateRangePicker,
  DetailKeyValueGrid,
  DetailSection,
  Drawer,
  TableRowActions,
  EmptyState,
  FormField,
  FormModal,
  Input,
  ListQueryBar,
  StatusBadge,
  Textarea,
  Tooltip,
  type DataTableColumn,
  type DateRangeValue,
  RefreshButton,
} from "@/components/ui";
import { createAlertSilence, fetchAlertEvents } from "@/api/alerts";
import { fetchOpsChanges, type ChangeEvent } from "@/api/opsChanges";
import { alertEventsCatalog } from "@/list-catalog/common-resources";
import { useT } from "@/locales";
import type {
  AlertEvent,
  AlertSeverity,
  AlertStatus,
} from "@/types/api/alerts";
import type { ListFilter } from "@/types/list-query";
import { getSeverityLabel, getStatusLabel } from "@/utils/display-labels";
import { formatDateTime, parseDisplayWallClockMs } from "@/utils/format";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-dialog-service";
import {
  formatAlertLabels,
  formatAlertTime,
  formatAlertValue,
} from "@/utils/ops/alerts-format";
import {
  computeAlertDrillWindow,
  resolveAlertDrillRoute,
} from "@/utils/ops/alerts-link";
import {
  buildTraceRoute,
  canDrillToTrace,
  isTraceExpired,
} from "@/utils/ops/trace-link";
import { showErrorToast, showSuccessToast } from "@/utils/ui/message-guard";
import {
  useAutoRefreshInterval,
  useSilentPoll,
} from "@/utils/ops/useSilentPoll";
import { toLocationHref, useOpsRole } from "../shared/opsHelpers";

function severityStatusKey(severity: string): string {
  if (severity === "critical") return "ERROR";
  if (severity === "warning") return "WARNING";
  return "DRAFT";
}

function eventStatusKey(status: string): string {
  if (status === "firing") return "ERROR";
  if (status === "resolved") return "ACTIVE";
  return "DRAFT";
}

export function AlertEventsPanel() {
  const { t } = useT();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const { isAdmin, isBiz, isViewer } = useOpsRole();

  const [keyword, setKeyword] = useState("");
  const [listFilters, setListFilters] = useState<ListFilter[]>([]);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(false);
  const [rows, setRows] = useState<AlertEvent[]>([]);

  const [selected, setSelected] = useState<AlertEvent | null>(null);
  const [relatedChanges, setRelatedChanges] = useState<ChangeEvent[]>([]);
  const [changesLoading, setChangesLoading] = useState(false);
  const [changesError, setChangesError] = useState(false);

  const [silenceTarget, setSilenceTarget] = useState<AlertEvent | null>(null);
  const [silenceMatchers, setSilenceMatchers] = useState("");
  const [silenceWindow, setSilenceWindow] = useState<DateRangeValue>({
    start: "",
    end: "",
  });
  const [silenceComment, setSilenceComment] = useState("");
  const [silenceSaving, setSilenceSaving] = useState(false);

  const [filterDropdownOpen, setFilterDropdownOpen] = useState(false);
  const [autoRefresh] = useAutoRefreshInterval();

  const eventIdFilter = searchParams.get("event_id")?.trim() ?? "";
  const listReq = useAbortableRequest();
  const changesReq = useAbortableRequest();

  const statusFilter = useMemo<AlertStatus | "">(() => {
    const f = listFilters.find((item) => item.field === "status" && item.op === "eq");
    return f && (f.value === "firing" || f.value === "resolved") ? f.value : "";
  }, [listFilters]);

  const severityFilter = useMemo<AlertSeverity | "">(() => {
    const f = listFilters.find((item) => item.field === "severity" && item.op === "eq");
    return f && (f.value === "critical" || f.value === "warning" || f.value === "info")
      ? f.value
      : "";
  }, [listFilters]);

  const ruleNameFilters = useMemo(
    () => listFilters.filter((item) => item.field === "rule_name"),
    [listFilters],
  );

  const toggleEnumFilter = (field: "status" | "severity", val: string) => {
    setListFilters((prev) => {
      const exists = prev.some((f) => f.field === field && f.value === val);
      const rest = prev.filter((f) => f.field !== field);
      return exists ? rest : [...rest, { field, op: "eq", value: val }];
    });
    setPage(1);
  };

  const ruleNameQuery = useMemo(() => {
    const first = ruleNameFilters.find((item) => String(item.value ?? "").trim().length > 0);
    return first ? String(first.value ?? "").trim() : "";
  }, [ruleNameFilters]);

  const load = useCallback(
    async (silent = false) => {
      const { signal, isCurrent } = listReq.begin();
      if (!silent) setLoading(true);
      try {
        const res = await fetchAlertEvents(
          {
            status: statusFilter || undefined,
            severity: severityFilter || undefined,
            event_id: eventIdFilter || undefined,
            q: keyword.trim() || undefined,
            rule_name: ruleNameQuery || undefined,
            page,
            page_size: pageSize,
          },
          signal,
        );
        if (!isCurrent()) return;
        setRows(res.data ?? []);
        setTotal(res.total ?? 0);
      } catch (error) {
        if (isRequestCancelled(error) || isMfaStepUpCancelled(error)) return;
        // http layer handles errors
      } finally {
        if (isCurrent()) setLoading(false);
      }
    },
    [
      listReq,
      statusFilter,
      severityFilter,
      eventIdFilter,
      keyword,
      ruleNameQuery,
      page,
      pageSize,
    ],
  );

  useEffect(() => {
    void load(false);
  }, [load]);

  const handleSilentPoll = useCallback(() => load(true), [load]);
  useSilentPoll({
    interval: autoRefresh,
    paused:
      loading ||
      page > 1 ||
      Boolean(selected) ||
      Boolean(silenceTarget) ||
      filterDropdownOpen,
    onTick: handleSilentPoll,
  });

  const loadRelatedChanges = useCallback(
    (row: AlertEvent) => {
      setRelatedChanges([]);
      setChangesError(false);
      if (!isBiz) return;
      const started = Date.parse(row.started_at);
      if (!Number.isFinite(started)) return;
      const { signal, isCurrent } = changesReq.begin();
      setChangesLoading(true);
      fetchOpsChanges(
        {
          start: Math.floor(started / 1000) - 300,
          end: Math.floor(started / 1000) + 300,
          limit: 20,
        },
        signal,
      )
        .then((res) => {
          if (!isCurrent()) return;
          setRelatedChanges(res.events ?? []);
        })
        .catch((error) => {
          if (
            !isCurrent() ||
            isRequestCancelled(error) ||
            isMfaStepUpCancelled(error)
          )
            return;
          setRelatedChanges([]);
          setChangesError(true);
        })
        .finally(() => {
          if (isCurrent()) setChangesLoading(false);
        });
    },
    [isBiz, changesReq],
  );

  const openDetailDrawer = (row: AlertEvent) => {
    setSelected(row);
    loadRelatedChanges(row);
  };

  const openQuickSilence = (row: AlertEvent) => {
    const now = Date.now();
    const end = now + 30 * 60 * 1000;
    const matchers = Object.fromEntries(
      Object.entries(row.labels ?? {}).filter(
        ([k]) => k !== "unit" && k !== "category",
      ),
    );
    setSilenceMatchers(
      JSON.stringify(
        Object.keys(matchers).length > 0 ? matchers : row.labels ?? {},
      ),
    );
    setSilenceWindow({
      start: formatDateTime(now),
      end: formatDateTime(end),
    });
    setSilenceComment(row.rule_name);
    setSilenceTarget(row);
  };

  const submitQuickSilence = async () => {
    setSilenceSaving(true);
    try {
      const parsed = JSON.parse(silenceMatchers || "{}") as unknown;
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
        throw new Error(t("ops.alerts.rules.form.labelsInvalid"));
      }
      const startMs = parseDisplayWallClockMs(silenceWindow.start);
      const endMs = parseDisplayWallClockMs(silenceWindow.end);
      if (!Number.isFinite(startMs) || !Number.isFinite(endMs) || endMs <= startMs) {
        throw new Error(t("ops.alerts.silences.window"));
      }
      await createAlertSilence({
        matchers: parsed as Record<string, string>,
        starts_at: new Date(startMs).toISOString(),
        ends_at: new Date(endMs).toISOString(),
        comment: silenceComment.trim(),
      });
      setSilenceTarget(null);
      showSuccessToast(t("common.success"));
      void load();
    } catch (error) {
      if (isMfaStepUpCancelled(error)) return;
      showErrorToast(
        error instanceof Error ? error.message : t("common.failed"),
      );
    } finally {
      setSilenceSaving(false);
    }
  };

  const drillRouteOf = useCallback(
    (row: AlertEvent) =>
      resolveAlertDrillRoute(
        {
          labels: row.labels,
          startedAt: row.started_at,
          resolvedAt: row.resolved_at,
          forSeconds: row.for_seconds,
        },
        { isAdmin, isBiz, isViewer },
      ),
    [isAdmin, isBiz, isViewer],
  );

  const statusText = useCallback(
    (status: string) => {
      if (status === "firing") return t("ops.alerts.status.firing");
      if (status === "resolved") return t("ops.alerts.status.resolved");
      return getStatusLabel(status);
    },
    [t],
  );

  const severityText = useCallback(
    (sev: string) => {
      if (sev === "critical") return t("ops.alerts.severity.critical");
      if (sev === "warning") return t("ops.alerts.severity.warning");
      if (sev === "info") return t("ops.alerts.severity.info");
      return getSeverityLabel(sev);
    },
    [t],
  );

  const columns = useMemo<DataTableColumn<AlertEvent>[]>(
    () => [
      {
        id: "severity",
        header: t("ops.alerts.columns.severity"),
        width: 84,
        cell: (row) => (
          <StatusBadge
            status={severityStatusKey(row.severity)}
            label={severityText(row.severity)}
          />
        ),
      },
      {
        id: "status",
        header: t("ops.alerts.columns.status"),
        minWidth: 100,
        cell: (row) => (
          <div className="flex flex-wrap items-center gap-1">
            <StatusBadge
              status={eventStatusKey(row.status)}
              label={statusText(row.status)}
            />
            {row.silenced && (
              <Badge variant="neutral">{t("ops.alerts.silenced")}</Badge>
            )}
            {row.inhibited && (
              <Badge variant="warning">{t("ops.alerts.inhibited")}</Badge>
            )}
          </div>
        ),
      },
      {
        id: "rule_name",
        header: t("ops.alerts.columns.rule"),
        minWidth: 128,
        cell: (row) => (
          <span className="font-medium text-foreground">{row.rule_name}</span>
        ),
      },
      {
        id: "labels",
        header: t("ops.alerts.columns.labels"),
        minWidth: 136,
        cell: (row) => (
          <span
            className="block max-w-[180px] truncate font-mono-tech text-muted-foreground"
            title={formatAlertLabels(row.labels)}
          >
            {formatAlertLabels(row.labels)}
          </span>
        ),
      },
      {
        id: "trace_ids",
        header: t("ops.traces.traceIds"),
        minWidth: 116,
        cell: (row) => {
          if (!row.trace_ids?.length) return "—";
          return (
            <div className="flex flex-col gap-1">
              {row.trace_ids.map((tid) => {
                const expired = isTraceExpired(row.started_at);
                const canDrill = canDrillToTrace(row.started_at, isAdmin);
                if (isAdmin && expired) {
                  return (
                    <Tooltip key={tid} content={t("ops.traces.expiredTooltip")}>
                      <span className="text-muted-foreground opacity-70">
                        <CopyableText
                          value={tid}
                          mono
                          truncate
                          maxWidthClass="max-w-[100px]"
                        />
                      </span>
                    </Tooltip>
                  );
                }
                if (canDrill) {
                  const win = computeAlertDrillWindow(
                    row.started_at,
                    row.resolved_at,
                    row.for_seconds,
                  );
                  return (
                    <CopyableText
                      key={tid}
                      value={tid}
                      displayText={tid.slice(0, 12)}
                      mono
                      truncate
                      maxWidthClass="max-w-[108px]"
                      onTextClick={(e) => {
                        e.stopPropagation();
                        void navigate(
                          toLocationHref(
                            buildTraceRoute(tid, {
                              start: win?.start,
                              end: win?.end,
                            }),
                          ),
                        );
                      }}
                    />
                  );
                }
                return (
                  <CopyableText
                    key={tid}
                    value={tid}
                    mono
                    truncate
                    maxWidthClass="max-w-[100px]"
                  />
                );
              })}
            </div>
          );
        },
      },
      {
        id: "value",
        header: t("ops.alerts.columns.value"),
        minWidth: 96,
        align: "right",
        mono: true,
        className: "whitespace-nowrap",
        cell: (row) =>
          `${formatAlertValue(row.value)} ${row.op} ${formatAlertValue(row.threshold)}`,
      },
      {
        id: "started_at",
        header: `${t("ops.alerts.columns.startedAt")} / ${t("ops.alerts.columns.resolvedAt")}`,
        width: 156,
        mono: true,
        className: "whitespace-nowrap",
        textValue: (row) =>
          row.resolved_at
            ? `${formatAlertTime(row.started_at)} / ${formatAlertTime(row.resolved_at)}`
            : formatAlertTime(row.started_at),
        cell: (row) => (
          <div className="leading-tight tabular-nums">
            <div className="text-foreground">{formatAlertTime(row.started_at)}</div>
            <div className="mt-0.5 text-[11px] text-muted-foreground">
              {row.resolved_at ? formatAlertTime(row.resolved_at) : "—"}
            </div>
          </div>
        ),
      },
      {
        id: "actions",
        header: t("ops.alerts.columns.actions"),
        width: 96,
        align: "right",
        className: "whitespace-nowrap",
        cell: (row) => {
          const drillTarget = drillRouteOf(row);
          return (
            <TableRowActions
              primary={{
                key: "details",
                label: t("common.actions.details"),
                onClick: () => openDetailDrawer(row),
              }}
              secondary={[
                drillTarget
                  ? {
                      key: "drill",
                      label: t("ops.alerts.drillDown"),
                      onClick: () => void navigate(toLocationHref(drillTarget)),
                    }
                  : null,
                isAdmin && {
                  key: "silence",
                  label: t("ops.alerts.silences.create"),
                  icon: <BellOff className="h-3.5 w-3.5" />,
                  onClick: () => openQuickSilence(row),
                },
              ]}
            />
          );
        },
      },
    ],
    [t, isAdmin, severityText, statusText, drillRouteOf, navigate],
  );

  const clearEventIdFilter = () => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        next.delete("event_id");
        return next;
      },
      { replace: true },
    );
    setPage(1);
  };

  return (
    <div className="flex flex-col flex-1 min-h-0 gap-4 min-w-0">
      <DataTablePage
        toolbarInHeader
        columns={columns}
        data={rows}
        getRowId={(r) => r.id}
        loading={loading}
        emptyText={t("ops.alerts.empty")}
        page={page}
        pageSize={pageSize}
        total={total}
        onPageChange={(nextPage) => setPage(nextPage)}
        onPageSizeChange={(nextSize) => {
          setPageSize(nextSize);
          setPage(1);
        }}
        filters={
          <div className="flex flex-wrap items-center gap-2">
            <ListQueryBar
              q={keyword}
              onQChange={(next) => {
                setKeyword(next);
                setPage(1);
              }}
              filters={listFilters}
              onFiltersChange={(next) => {
                setListFilters(next);
                setPage(1);
              }}
              catalog={alertEventsCatalog}
              onSearch={() => setPage(1)}
              onDropdownOpenChange={setFilterDropdownOpen}
            />

            <ActionChip
              size="sm"
              active={statusFilter === "firing"}
              onClick={() => toggleEnumFilter("status", "firing")}
            >
              {t("ops.alerts.status.firing")}
            </ActionChip>

            <ActionChip
              size="sm"
              active={severityFilter === "critical"}
              onClick={() => toggleEnumFilter("severity", "critical")}
            >
              {t("ops.alerts.severity.critical")}
            </ActionChip>

            {eventIdFilter && (
              <span className="inline-flex h-8 items-center gap-1.5 rounded-md border border-primary/35 bg-primary-soft px-2.5 text-xs text-primary font-mono-tech">
                <span>
                  {t("ops.alerts.filters.event")} {eventIdFilter.slice(0, 8)}
                </span>
                <button
                  type="button"
                  onClick={clearEventIdFilter}
                  aria-label={t("common.reset")}
                  className="inline-flex h-4 w-4 items-center justify-center rounded-md hover:bg-primary-soft-hover cursor-pointer"
                >
                  <X className="h-3 w-3" />
                </button>
              </span>
            )}
          </div>
        }
        actions={
          <RefreshButton
            onRefresh={() => void load()}
            loading={loading}
          />
        }
      />

      {/* Event detail drawer */}
      <Drawer
        open={Boolean(selected)}
        onClose={() => setSelected(null)}
        title={selected?.rule_name ?? ""}
        subtitle={selected ? formatAlertTime(selected.started_at) : undefined}
        size="md"
        footer={
          selected ? (
            <>
              {isAdmin && (
                <Button
                  type="button"
                  variant="outline"
                  size="md"
                  onClick={() => {
                    const target = selected;
                    setSelected(null);
                    openQuickSilence(target);
                  }}
                >
                  <BellOff className="h-3.5 w-3.5" />
                  <span>{t("ops.alerts.silences.create")}</span>
                </Button>
              )}
              {drillRouteOf(selected) && (
                <Button
                  type="button"
                  variant="primary"
                  size="md"
                  onClick={() => {
                    const target = drillRouteOf(selected);
                    if (target) void navigate(toLocationHref(target));
                  }}
                >
                  {t("ops.alerts.drillDown")}
                </Button>
              )}
            </>
          ) : undefined
        }
      >
        {selected && (
          <div className="space-y-5">
            <DetailKeyValueGrid
              items={[
                {
                  key: "severity",
                  label: t("ops.alerts.columns.severity"),
                  value: (
                    <StatusBadge
                      status={severityStatusKey(selected.severity)}
                      label={severityText(selected.severity)}
                    />
                  ),
                },
                {
                  key: "status",
                  label: t("ops.alerts.columns.status"),
                  value: (
                    <div className="flex flex-wrap gap-1">
                      <StatusBadge
                        status={eventStatusKey(selected.status)}
                        label={statusText(selected.status)}
                      />
                      {selected.silenced && (
                        <Badge variant="neutral">
                          {t("ops.alerts.silenced")}
                        </Badge>
                      )}
                      {selected.inhibited && (
                        <Badge variant="warning">
                          {t("ops.alerts.inhibited")}
                        </Badge>
                      )}
                    </div>
                  ),
                },
                {
                  key: "value",
                  label: t("ops.alerts.columns.value"),
                  mono: true,
                  valueClassName: "tabular-nums",
                  value: `${formatAlertValue(selected.value)} ${selected.op} ${formatAlertValue(selected.threshold)}`,
                },
                {
                  key: "startedAt",
                  label: t("ops.alerts.columns.startedAt"),
                  mono: true,
                  valueClassName: "tabular-nums",
                  value: formatAlertTime(selected.started_at),
                },
                {
                  key: "resolvedAt",
                  label: t("ops.alerts.columns.resolvedAt"),
                  mono: true,
                  valueClassName: "tabular-nums",
                  value: selected.resolved_at
                    ? formatAlertTime(selected.resolved_at)
                    : "—",
                },
                {
                  key: "labels",
                  label: t("ops.alerts.columns.labels"),
                  span: 2,
                  mono: true,
                  valueClassName: "break-all",
                  value: formatAlertLabels(selected.labels),
                },
              ]}
            />

            {isBiz && (
              <DetailSection
                title={t("ops.alerts.relatedChanges")}
                divider
              >
                {changesLoading ? (
                  <div className="text-xs text-muted-foreground">
                    {t("layout.loading")}
                  </div>
                ) : changesError ? (
                  <div className="flex items-center justify-between gap-2 rounded-md border border-border-subtle px-3 py-2 text-xs text-muted-foreground">
                    <span>{t("common.feedback.loadFailed")}</span>
                    <Button
                      type="button"
                      variant="outline"
                      size="xs"
                      onClick={() => selected && loadRelatedChanges(selected)}
                    >
                      {t("common.actions.retry")}
                    </Button>
                  </div>
                ) : relatedChanges.length === 0 ? (
                  <EmptyState title={t("ops.alerts.noRelatedChanges")} />
                ) : (
                  <ol className="space-y-2 border-l border-border pl-3">
                    {relatedChanges.map((c, idx) => (
                      <li key={idx} className="space-y-0.5 text-xs">
                        <div className="font-mono-tech text-[11px] text-muted-foreground">
                          {formatAlertTime(c.ts)}
                        </div>
                        <div className="text-foreground">
                          <span className="font-medium">{c.kind}</span> ·{" "}
                          {c.title}
                          {c.actor ? (
                            <span className="ml-1.5 text-muted-foreground">
                              ({c.actor})
                            </span>
                          ) : null}
                        </div>
                      </li>
                    ))}
                  </ol>
                )}
              </DetailSection>
            )}
          </div>
        )}
      </Drawer>

      {/* Quick Silence Modal */}
      <FormModal
        open={Boolean(silenceTarget)}
        onClose={() => setSilenceTarget(null)}
        onSubmit={submitQuickSilence}
        title={t("ops.alerts.silences.create")}
        size="sm"
        submitting={silenceSaving}
      >
        <FormField label={t("ops.alerts.silences.matchers")} required>
          <Textarea
            rows={3}
            value={silenceMatchers}
            onChange={(e) => setSilenceMatchers(e.target.value)}
            className="font-mono-tech"
            placeholder='{"product_id":"A"}'
          />
        </FormField>
        <FormField label={t("ops.alerts.silences.window")} required>
          <DateRangePicker
            value={silenceWindow}
            onChange={setSilenceWindow}
            presets={[
              { key: "1h", label: `+${t("ops.timeRange.presets.1h")}`, durationMs: 3_600_000, direction: "future" },
              { key: "6h", label: `+${t("ops.timeRange.presets.6h")}`, durationMs: 6 * 3_600_000, direction: "future" },
              { key: "24h", label: `+${t("ops.timeRange.presets.24h")}`, durationMs: 86_400_000, direction: "future" },
              { key: "7d", label: `+${t("ops.timeRange.presets.7d")}`, durationMs: 7 * 86_400_000, direction: "future" },
            ]}
            className="w-full justify-between"
          />
        </FormField>
        <FormField label={t("ops.alerts.silences.comment")}>
          <Input
            value={silenceComment}
            onChange={(e) => setSilenceComment(e.target.value)}
            placeholder={t("ops.alerts.silences.commentPlaceholder")}
          />
        </FormField>
      </FormModal>
    </div>
  );
}
