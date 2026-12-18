import { useCallback, useEffect, useMemo, useState } from "react";
import {
  Download,
  RotateCcw,
} from "lucide-react";
import {
  exportAuditLogs,
  fetchAuditLogById,
  fetchAuditLogList,
} from "@/api/audit";
import {
  DEFAULT_PAGE_SIZE,
  Badge,
  Button,
  CopyableText,
  DataTablePage,
  DateRangePicker,
  ListQueryBar,
  Popover,
  StatusBadge,
  type DataTableColumn,
  type DateRangeValue,
  RefreshButton,
} from "@/components/ui";
import { auditLogsCatalog } from "@/list-catalog/common-resources";
import { useT } from "@/locales";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import type {
  AuditLog,
  AuditLogDetail,
  AuditLogListQuery,
} from "@/types/api/audit";
import type { ListFilter } from "@/types/list-query";
import { downloadCsv, generateCsv } from "@/utils/csv";
import {
  EMPTY_PLACEHOLDER,
  formatDateTime,
  parseDisplayWallClockMs,
} from "@/utils/format";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { encodeFilters } from "@/utils/list-query/serialize";
import { logger } from "@/utils/sys/logger";
import {
  AuditDetailDrawer,
  formatAuditAction,
  formatAuditActorName,
  formatAuditDetailValue,
  formatAuditFailureReason,
  formatAuditResourceType,
  formatAuditService,
  mapAuditStatusBadgeCode,
} from "./AuditDetailDrawer";
import {
  groupAuditLogsByRequestId,
  guardCsvFormula,
  statusLabelKey,
  type GroupedAuditRow,
} from "./labels";

export function AuditLogsPage() {
  const { t } = useT();

  const [rawLogs, setRawLogs] = useState<AuditLog[]>([]);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [loading, setLoading] = useState(false);

  const [qInput, setQInput] = useState("");
  const [appliedQ, setAppliedQ] = useState("");
  const [listFilters, setListFilters] = useState<ListFilter[]>([]);
  const [dateRange, setDateRange] = useState<DateRangeValue>({
    start: "",
    end: "",
  });
  const [includeSelfAudit, setIncludeSelfAudit] = useState(false);

  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [expandedRequestIds, setExpandedRequestIds] = useState<Set<string>>(
    () => new Set(),
  );
  const [exportMenuOpen, setExportMenuOpen] = useState(false);
  const [exporting, setExporting] = useState(false);

  const [detailOpen, setDetailOpen] = useState(false);
  const [detailLoading, setDetailLoading] = useState(false);
  const [currentLog, setCurrentLog] = useState<AuditLogDetail | null>(null);

  const buildQueryParams = useCallback(
    (includePagination = true): AuditLogListQuery => {
      const params: AuditLogListQuery = {};
      if (includePagination) {
        params.page = page;
        params.limit = pageSize;
      }
      if (appliedQ) params.q = appliedQ;
      if (listFilters.length > 0) {
        params.filters = encodeFilters(listFilters).filters;
      }

      const startMs = parseDisplayWallClockMs(dateRange.start);
      const endMs = parseDisplayWallClockMs(dateRange.end);
      if (Number.isFinite(startMs)) {
        params.start_time = Math.floor(startMs / 1000);
      }
      if (Number.isFinite(endMs)) {
        params.end_time = Math.floor(endMs / 1000);
      }
      if (includeSelfAudit) {
        params.include_self_audit = true;
      }
      return params;
    },
    [page, pageSize, appliedQ, listFilters, dateRange, includeSelfAudit],
  );

  const listReq = useAbortableRequest();
  const detailReq = useAbortableRequest();

  const loadData = useCallback(async () => {
    const { signal, isCurrent } = listReq.begin();
    setLoading(true);
    try {
      const res = await fetchAuditLogList(buildQueryParams(true), signal);
      if (!isCurrent()) return;
      setRawLogs(res.logs ?? []);
      setTotal(res.total ?? 0);
      setSelectedIds([]);
      setExpandedRequestIds(new Set());
    } catch (error) {
      if (isRequestCancelled(error) || isMfaStepUpCancelled(error)) return;
      logger.error("Failed to load audit logs:", error);
    } finally {
      if (isCurrent()) setLoading(false);
    }
  }, [listReq, buildQueryParams]);

  useEffect(() => {
    void loadData();
  }, [loadData]);

  const displayData = useMemo<GroupedAuditRow<AuditLog>[]>(
    () => groupAuditLogsByRequestId(rawLogs, expandedRequestIds),
    [rawLogs, expandedRequestIds],
  );

  const handleOpenDetail = useCallback(
    async (row: AuditLog) => {
      const { signal, isCurrent } = detailReq.begin();
      setDetailOpen(true);
      setCurrentLog(null);
      setDetailLoading(true);
      try {
        const detail = await fetchAuditLogById(row.id, signal);
        if (!isCurrent()) return;
        setCurrentLog(detail);
      } catch (error) {
        if (isRequestCancelled(error) || isMfaStepUpCancelled(error)) return;
        logger.error("Failed to load audit log detail:", error);
      } finally {
        if (isCurrent()) setDetailLoading(false);
      }
    },
    [detailReq],
  );

  const relatedChainRecords = useMemo<AuditLog[]>(() => {
    const reqId = currentLog?.request_id?.trim();
    if (!reqId) return [];
    const matches = rawLogs.filter((item) => item.request_id?.trim() === reqId);
    const uniqueServices = new Set(matches.map((item) => item.service));
    return matches.length >= 2 && uniqueServices.size >= 2 ? matches : [];
  }, [currentLog, rawLogs]);

  const handleSearch = useCallback(() => {
    setPage(1);
    setAppliedQ(qInput.trim());
  }, [qInput]);

  const handleFiltersChange = useCallback((next: ListFilter[]) => {
    setPage(1);
    setListFilters(next);
  }, []);

  const handleResetFilters = () => {
    setQInput("");
    setAppliedQ("");
    setListFilters([]);
    setDateRange({ start: "", end: "" });
    setIncludeSelfAudit(false);
    setPage(1);
  };

  const handleExport = async (mode: "all" | "selected") => {
    setExportMenuOpen(false);
    setExporting(true);
    try {
      if (mode === "selected") {
        const selectedIdSet = new Set(selectedIds);
        const exportedSet = new Set<string>();
        const selectedRows: AuditLog[] = [];
        for (const row of displayData) {
          if (!selectedIdSet.has(row.id)) continue;
          if (!exportedSet.has(row.id)) {
            exportedSet.add(row.id);
            selectedRows.push(row);
          }
          if (!row.chainExpanded && row.mirrorChildren.length > 0) {
            for (const child of row.mirrorChildren) {
              if (!exportedSet.has(child.id)) {
                exportedSet.add(child.id);
                selectedRows.push(child);
              }
            }
          }
        }
        if (selectedRows.length === 0) return;
        const csvRows = selectedRows.map((row) => {
          const rec: Record<string, string> = {
            timestamp: formatDateTime(row.timestamp),
            actor_name: formatAuditActorName(row, t),
            actor_role: row.actor_role || EMPTY_PLACEHOLDER,
            action: formatAuditAction(row.action, t),
            resource_type: formatAuditResourceType(row.resource_type, t),
            status: t(statusLabelKey(row.status)),
            failure_reason: formatAuditFailureReason(row.failure_reason, t),
            ip_address: row.ip_address?.trim()
              ? row.ip_address
              : t("auditLogs.detail.notRecorded"),
            request_id: row.request_id || EMPTY_PLACEHOLDER,
            route:
              [row.method, row.path].filter(Boolean).join(" ") ||
              EMPTY_PLACEHOLDER,
            status_code:
              row.status_code == null
                ? EMPTY_PLACEHOLDER
                : String(row.status_code),
            duration_ms:
              row.duration_ms == null
                ? EMPTY_PLACEHOLDER
                : String(row.duration_ms),
            service: formatAuditService(row.service, t),
            details: formatAuditDetailValue(row.details, t),
          };
          return Object.fromEntries(
            Object.entries(rec).map(([k, v]) => [k, guardCsvFormula(v)]),
          );
        });
        const csv = generateCsv(csvRows, [
          { key: "timestamp", label: t("auditLogs.columns.timestamp") },
          { key: "actor_name", label: t("auditLogs.columns.actorName") },
          { key: "actor_role", label: t("auditLogs.columns.actorRole") },
          { key: "action", label: t("auditLogs.columns.action") },
          { key: "resource_type", label: t("auditLogs.columns.resourceType") },
          { key: "status", label: t("auditLogs.columns.status") },
          {
            key: "failure_reason",
            label: t("auditLogs.columns.failureReason"),
          },
          { key: "ip_address", label: t("auditLogs.columns.ipAddress") },
          { key: "request_id", label: t("auditLogs.columns.requestId") },
          { key: "route", label: t("auditLogs.columns.route") },
          { key: "status_code", label: t("auditLogs.columns.statusCode") },
          { key: "duration_ms", label: t("auditLogs.columns.durationMs") },
          { key: "service", label: t("auditLogs.columns.service") },
          { key: "details", label: t("auditLogs.columns.details") },
        ]);
        const stamp = formatDateTime(Date.now())
          .replace(" ", "_")
          .replaceAll(":", "-");
        downloadCsv(csv, `audit_logs_selected_${stamp}.csv`);
        return;
      }

      const csv = await exportAuditLogs(buildQueryParams(false));
      const stamp = formatDateTime(Date.now())
        .replace(" ", "_")
        .replaceAll(":", "-");
      downloadCsv(
        csv.startsWith("\uFEFF") ? csv : `\uFEFF${csv}`,
        `audit_logs_all_${stamp}.csv`,
      );
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to export audit logs:", error);
      }
    } finally {
      setExporting(false);
    }
  };

  const columns = useMemo<DataTableColumn<GroupedAuditRow<AuditLog>>[]>(
    () => [
      {
        id: "timestamp",
        header: t("auditLogs.columns.timestamp"),
        width: 164,
        mono: true,
        cell: (row) => formatDateTime(row.timestamp),
      },
      {
        id: "actor_name",
        header: t("auditLogs.columns.actorName"),
        minWidth: 110,
        textValue: (row) => formatAuditActorName(row, t),
        cell: (row) => formatAuditActorName(row, t),
      },
      {
        id: "action",
        header: t("auditLogs.columns.action"),
        minWidth: 132,
        textValue: (row) => formatAuditAction(row.action, t),
        cell: (row) => (
          <Badge variant="xblue">{formatAuditAction(row.action, t)}</Badge>
        ),
      },
      {
        id: "resource_type",
        header: t("auditLogs.columns.resourceType"),
        minWidth: 110,
        textValue: (row) => formatAuditResourceType(row.resource_type, t),
        cell: (row) => formatAuditResourceType(row.resource_type, t),
      },
      {
        id: "status",
        header: t("auditLogs.columns.status"),
        width: 96,
        cell: (row) => (
          <StatusBadge
            status={mapAuditStatusBadgeCode(row.status)}
            label={t(statusLabelKey(row.status))}
          />
        ),
      },
      {
        id: "ip_address",
        header: t("auditLogs.columns.ipAddress"),
        width: 156,
        mono: true,
        cell: (row) =>
          row.ip_address?.trim() ? (
            <CopyableText
              value={row.ip_address}
              copyTooltip={t("auditLogs.detail.fields.ipAddress")}
            />
          ) : (
            <span className="text-muted-foreground">
              {t("auditLogs.detail.notRecorded")}
            </span>
          ),
      },
      {
        id: "operations",
        header: t("common.fields.operations"),
        width: 68,
        align: "right",
        cell: (row) => (
          <div
            className="inline-flex items-center justify-end"
            onClick={(e) => e.stopPropagation()}
          >
            <Button
              type="button"
              variant="link"
              size="xs"
              onClick={() => void handleOpenDetail(row)}
            >
              {t("common.actions.details")}
            </Button>
          </div>
        ),
      },
    ],
    [t, handleOpenDetail],
  );

  const hasExtraFilters = Boolean(
    dateRange.start || dateRange.end || includeSelfAudit,
  );
  const hasFilters = Boolean(
    appliedQ || listFilters.length > 0 || hasExtraFilters,
  );

  return (
    <div className="flex flex-col flex-1 min-h-0 min-w-0">
      <DataTablePage<GroupedAuditRow<AuditLog>>
        toolbarInHeader
        testId="audit-logs-page"
        columns={columns}
        data={displayData}
        getRowId={(row) => row.id}
        loading={loading}
        selectable
        selectedKeys={selectedIds}
        onSelectionChange={setSelectedIds}
        emptyText={
          hasFilters
            ? t("auditLogs.empty.filtered")
            : t("auditLogs.empty.default")
        }
        page={page}
        pageSize={pageSize}
        total={total}
        onPageChange={setPage}
        onPageSizeChange={(nextSize) => {
          setPageSize(nextSize);
          setPage(1);
        }}
        filters={
          <>
            <ListQueryBar
              q={qInput}
              onQChange={setQInput}
              filters={listFilters}
              onFiltersChange={handleFiltersChange}
              catalog={auditLogsCatalog}
              onSearch={handleSearch}
            />

            <DateRangePicker
              value={dateRange}
              onChange={(next) => {
                setDateRange(next);
                setPage(1);
              }}
              placeholder={t("common.timeRange")}
              testId="audit-date-range-picker"
            />

            <label className="inline-flex h-8 items-center gap-1.5 rounded-md border border-input bg-card px-2.5 text-xs text-foreground hover:bg-hover-bg transition-colors cursor-pointer select-none">
              <input
                type="checkbox"
                checked={includeSelfAudit}
                onChange={(e) => {
                  setIncludeSelfAudit(e.target.checked);
                  setPage(1);
                }}
              />
              <span className="whitespace-nowrap">
                {t("auditLogs.filters.includeSelfAudit")}
              </span>
            </label>

            {hasExtraFilters && (
              <Button
                type="button"
                variant="ghost"
                size="md"
                onClick={handleResetFilters}
              >
                <RotateCcw className="h-3.5 w-3.5" />
                {t("common.reset")}
              </Button>
            )}
          </>
        }
        actions={
          <>
            <Popover
              open={exportMenuOpen}
              onOpenChange={setExportMenuOpen}
              align="right"
              matchTriggerWidth
              contentClassName="p-1 space-y-0.5"
              trigger={
                <Button
                  type="button"
                  variant="outline"
                  size="md"
                  loading={exporting}
                  disabled={displayData.length === 0}
                  onClick={() => setExportMenuOpen((v) => !v)}
                >
                  <Download className="h-3.5 w-3.5" />
                  {t("common.actions.export")}
                </Button>
              }
            >
              <button
                type="button"
                disabled={displayData.length === 0}
                onClick={() => void handleExport("all")}
                className="w-full rounded-md px-2.5 py-1.5 text-left text-xs text-foreground whitespace-nowrap hover:bg-hover-bg disabled:opacity-40 transition-colors cursor-pointer"
              >
                {t("common.actions.exportAll")}
              </button>
              <button
                type="button"
                disabled={selectedIds.length === 0}
                onClick={() => void handleExport("selected")}
                className="w-full rounded-md px-2.5 py-1.5 text-left text-xs text-foreground whitespace-nowrap hover:bg-hover-bg disabled:opacity-40 transition-colors cursor-pointer"
              >
                {t("common.actions.exportSelected", {
                  count: selectedIds.length,
                })}
              </button>
            </Popover>

            <RefreshButton
              onRefresh={() => void loadData()}
              loading={loading}
            />
          </>
        }
      />

      <AuditDetailDrawer
        open={detailOpen}
        loading={detailLoading}
        log={currentLog}
        relatedChainRecords={relatedChainRecords}
        onClose={() => setDetailOpen(false)}
        onSelectRelated={(item) => void handleOpenDetail(item)}
      />
    </div>
  );
}
