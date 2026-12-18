import { useCallback, useEffect, useMemo, useState } from "react";
import { Plus, Trash2, Upload } from "lucide-react";
import {
  createChannel,
  deleteChannel,
  fetchChannels,
  updateChannel,
  type Channel,
} from "@/api/route-management";
import { fetchSuppliers, type Supplier } from "@/api/supplier";
import { CsvImportModal } from "@/components/common/CsvImportModal";
import { ExportDropdown } from "@/components/common/ExportDropdown";
import {
  DEFAULT_PAGE_SIZE,
  AuthorizationTooltipButton,
  Badge,
  Button,
  ConfirmDialog,
  CopyableText,
  DataTablePage,
  ListQueryBar,
  StatusBadge,
  TableRowActions,
  type DataTableColumn,
  RefreshButton,
} from "@/components/ui";
import { channelsCatalog } from "@/list-catalog/common-resources";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type { ListFilter } from "@/types/list-query";
import { runSerialBatchDelete } from "@/utils/batchDelete";
import { EMPTY_PLACEHOLDER } from "@/utils/format";
import { HttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import { ApiStatus } from "@/utils/http/status";
import { encodeFilters } from "@/utils/list-query/serialize";
import { isBizRole, isViewerRole } from "@/utils/ops/roles";
import {
  exportResourceCsv,
  runResourceCsvImport,
  type ColumnConfig,
} from "@/utils/resource-csv";
import { logger } from "@/utils/sys/logger";
import {
  showErrorToast,
  showSuccessToast,
  showWarningToast,
} from "@/utils/ui/message-guard";
import { ChannelDetailDrawer } from "./ChannelDetailDrawer";
import { ChannelFormModal } from "./ChannelFormModal";
import {
  formatCostPrice,
  isValidCostPrice,
  normalizeCostPriceInput,
} from "./costPrice";

interface ChannelImportRow extends Record<string, unknown> {
  unique_key: string;
  supplier_code: string;
  channel_code: string;
  name: string;
  path_prefix: string;
  cost_price: string;
  qps_limit: number;
  status: string;
}

interface ChannelExportRow extends Record<string, unknown> {
  supplier_code: string;
  channel_code: string;
  name: string;
  path_prefix: string;
  cost_price: string;
  qps_limit: number;
  status: string;
}

const ALLOWED_STATUSES = new Set(["active", "inactive", "suspended"]);
const CHANNEL_CODE_RE = /^[A-Z][A-Z0-9-]*$/;

function normalizeNumber(value?: string): number {
  if (!value?.trim()) return 0;
  const num = Number(value);
  return Number.isInteger(num) && num >= 0 ? num : Number.NaN;
}

export interface ChannelListTabProps {
  active?: boolean;
  refreshToken?: number;
  embedded?: boolean;
  lockedSupplier?: { id: string; code: string; name?: string };
  onTotalChange?: (total: number) => void;
}

export function ChannelListTab({
  active = true,
  refreshToken = 0,
  embedded = false,
  lockedSupplier,
  onTotalChange,
}: ChannelListTabProps) {
  const { t } = useT();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = isBizRole(role);

  const [loading, setLoading] = useState(false);
  const [rows, setRows] = useState<Channel[]>([]);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [total, setTotal] = useState(0);
  const [qInput, setQInput] = useState("");
  const [appliedQ, setAppliedQ] = useState("");
  const [listFilters, setListFilters] = useState<ListFilter[]>([]);
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [supplierCheckStatus, setSupplierCheckStatus] = useState<
    "ready" | "empty" | "no_permission" | "error"
  >("empty");

  const [formOpen, setFormOpen] = useState(false);
  const [editingChannel, setEditingChannel] = useState<Channel | null>(null);
  const [detailOpen, setDetailOpen] = useState(false);
  const [activeChannelId, setActiveChannelId] = useState("");
  const [detailReloadToken, setDetailReloadToken] = useState(0);
  const [importOpen, setImportOpen] = useState(false);

  const [deleteTarget, setDeleteTarget] = useState<Channel | null>(null);
  const [batchDeleteIds, setBatchDeleteIds] = useState<string[] | null>(null);
  const [deleting, setDeleting] = useState(false);

  const checkHasActiveSupplier = useCallback(async () => {
    if (!canWrite) {
      setSupplierCheckStatus("no_permission");
      return "no_permission" as const;
    }
    if (lockedSupplier) {
      setSupplierCheckStatus("ready");
      return "ready" as const;
    }
    try {
      const res = await fetchSuppliers(
        {
          status: "active",
          page: 1,
          page_size: 1,
        },
        { showErrorMessage: false },
      );
      const status = (res.pagination?.total ?? 0) > 0 ? "ready" : "empty";
      setSupplierCheckStatus(status);
      return status;
    } catch (error) {
      const status =
        error instanceof HttpError && error.code === ApiStatus.forbidden
          ? "no_permission"
          : "error";
      setSupplierCheckStatus(status);
      return status;
    }
  }, [canWrite, lockedSupplier]);

  const effectiveCatalog = useMemo(() => {
    const isViewer = isViewerRole(role);
    if (!lockedSupplier && !isViewer) return channelsCatalog;
    return {
      ...channelsCatalog,
      fields: channelsCatalog.fields.filter((f) => {
        if (lockedSupplier && (f.field === "supplier_code" || f.field === "supplier_name")) {
          return false;
        }
        if (isViewer && f.field === "cost_price") {
          return false;
        }
        return true;
      }),
    };
  }, [lockedSupplier, role]);

  const listRequest = useAbortableRequest();

  const loadData = useCallback(async () => {
    if (lockedSupplier && !lockedSupplier.code) {
      listRequest.abort();
      setRows([]);
      setTotal(0);
      onTotalChange?.(0);
      return;
    }
    const { signal, isCurrent } = listRequest.begin();
    setLoading(true);
    try {
      const mergedFilters: ListFilter[] = lockedSupplier
        ? [
            {
              field: "supplier_code",
              op: "eq",
              value: lockedSupplier.code,
            },
            ...listFilters.filter(
              (f) => f.field !== "supplier_code" && f.field !== "supplier_name",
            ),
          ]
        : listFilters;
      const res = await fetchChannels(
        {
          q: appliedQ || undefined,
          filters: encodeFilters(mergedFilters).filters,
          page,
          page_size: pageSize,
        },
        { showErrorMessage: true, signal },
      );
      if (!isCurrent()) return;
      const nextTotal = res.pagination?.total ?? 0;
      setRows(res.channels ?? []);
      setTotal(nextTotal);
      if (!appliedQ && listFilters.length === 0) {
        onTotalChange?.(nextTotal);
      }
      setSelectedIds([]);
    } catch (error) {
      if (!isCurrent() || isRequestCancelled(error) || isMfaStepUpCancelled(error)) {
        return;
      }
      logger.error("Failed to fetch channels:", error);
    } finally {
      if (isCurrent()) setLoading(false);
    }
  }, [appliedQ, listFilters, lockedSupplier, onTotalChange, page, pageSize, listRequest]);

  useEffect(() => {
    void loadData();
  }, [loadData, refreshToken]);

  useEffect(() => {
    if (active) {
      void checkHasActiveSupplier();
    }
  }, [active, refreshToken, checkHasActiveSupplier]);

  const channelStatusLabel = useCallback(
    (s: string) => {
      if (s === "active") return t("channels.status.active");
      if (s === "inactive") return t("channels.status.inactive");
      if (s === "suspended") return t("channels.status.suspended");
      return s || EMPTY_PLACEHOLDER;
    },
    [t],
  );

  const handleOpenCreate = async () => {
    const status = await checkHasActiveSupplier();
    if (status === "empty") {
      showWarningToast(t("channels.messages.createSupplierFirst"));
      return;
    }
    if (status === "no_permission") {
      showErrorToast(t("httpMsg.forbidden"));
      return;
    }
    if (status === "error") {
      showErrorToast(t("common.table.fetchFailed"));
      return;
    }
    setEditingChannel(null);
    setFormOpen(true);
  };

  const handleOpenImport = async () => {
    const status = await checkHasActiveSupplier();
    if (status === "empty") {
      showWarningToast(t("channels.messages.createSupplierFirst"));
      return;
    }
    if (status === "no_permission") {
      showErrorToast(t("httpMsg.forbidden"));
      return;
    }
    if (status === "error") {
      showErrorToast(t("common.table.fetchFailed"));
      return;
    }
    setImportOpen(true);
  };

  const handleOpenEdit = (row: Channel) => {
    setEditingChannel(row);
    setFormOpen(true);
  };

  const handleFormSuccess = () => {
    void loadData();
    if (detailOpen && activeChannelId) {
      setDetailReloadToken((n) => n + 1);
    }
  };

  const handleConfirmSingleDelete = async () => {
    if (!deleteTarget || deleting) return;
    setDeleting(true);
    try {
      await deleteChannel(deleteTarget.id);
      showSuccessToast(t("common.feedback.deleteSuccess"));
      if (activeChannelId === deleteTarget.id) {
        setDetailOpen(false);
      }
      setDeleteTarget(null);
      await loadData();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to delete channel:", error);
      }
    } finally {
      setDeleting(false);
    }
  };

  const handleConfirmBatchDelete = async () => {
    if (!batchDeleteIds || batchDeleteIds.length === 0 || deleting) return;
    setDeleting(true);
    try {
      const { deleted, remaining } = await runSerialBatchDelete(
        batchDeleteIds,
        deleteChannel,
        (id, error) => logger.error(`Failed to delete channel ${id}:`, error),
      );
      if (deleted.length > 0) {
        if (remaining.length === 0) {
          showSuccessToast(t("common.feedback.deleteSuccess"));
        }
        await loadData();
      }
      setSelectedIds(remaining);
      setBatchDeleteIds(null);
    } finally {
      setDeleting(false);
    }
  };

  const importColumns = useMemo<ColumnConfig[]>(
    () => [
      {
        key: "supplier_code",
        label: t("channels.fields.supplier"),
        required: true,
      },
      {
        key: "channel_code",
        label: t("channels.fields.channelCode"),
        required: true,
      },
      { key: "name", label: t("channels.fields.name"), required: true },
      {
        key: "path_prefix",
        label: t("channels.fields.pathPrefix"),
        required: true,
      },
      {
        key: "cost_price",
        label: t("channels.fields.costPrice"),
        required: false,
      },
      {
        key: "qps_limit",
        label: t("channels.fields.qpsLimit"),
        required: false,
      },
      { key: "status", label: t("common.fields.status"), required: false },
    ],
    [t],
  );

  const importFormatHint = useMemo(
    () =>
      [
        t("feedback.import.csvFormatHint"),
        t("feedback.import.requiredColumns", {
          columns: importColumns
            .filter((c) => c.required)
            .map((c) => c.key)
            .join(", "),
        }),
      ].join("\n"),
    [t, importColumns],
  );

  const importExistingData = useMemo(
    () =>
      rows.map((r) => ({
        unique_key: `${r.supplier_code}:${r.channel_code}`,
      })),
    [rows],
  );

  const validateImportRow = (row: Record<string, string>) => {
    if (!row.supplier_code?.trim()) {
      return { valid: false, reason: t("channels.validation.supplierRequired") };
    }
    const code = row.channel_code?.trim() ?? "";
    if (!code) {
      return {
        valid: false,
        reason: t("channels.validation.channelCodeRequired"),
      };
    }
    if (!CHANNEL_CODE_RE.test(code)) {
      return {
        valid: false,
        reason: t("channels.validation.channelCodePattern"),
      };
    }
    if (!row.name?.trim()) {
      return { valid: false, reason: t("channels.validation.nameRequired") };
    }
    if (!row.path_prefix?.trim()) {
      return {
        valid: false,
        reason: t("channels.validation.pathPrefixRequired"),
      };
    }
    const rawPrice = row.cost_price?.trim();
    if (rawPrice && !isValidCostPrice(rawPrice)) {
      return { valid: false, reason: t("channels.validation.costPricePattern") };
    }
    const rawStatus = row.status?.trim();
    if (rawStatus && !ALLOWED_STATUSES.has(rawStatus.toLowerCase())) {
      return {
        valid: false,
        reason: `${t("common.fields.status")}: ${rawStatus}`,
      };
    }
    const qps = normalizeNumber(row.qps_limit);
    if (Number.isNaN(qps)) {
      return {
        valid: false,
        reason: `${t("channels.fields.qpsLimit")}: ${row.qps_limit}`,
      };
    }
    return { valid: true };
  };

  const transformImportRow = (row: Record<string, string>): ChannelImportRow => {
    const supplierCode = row.supplier_code.trim();
    const rawPrice = row.cost_price?.trim();
    const rawStatus = row.status?.trim().toLowerCase();
    return {
      unique_key: `${supplierCode}:${row.channel_code.trim()}`,
      supplier_code: supplierCode,
      channel_code: row.channel_code.trim(),
      name: row.name.trim(),
      path_prefix: row.path_prefix.trim(),
      cost_price: rawPrice ? normalizeCostPriceInput(rawPrice) : "0.00",
      qps_limit: normalizeNumber(row.qps_limit) || 0,
      status:
        rawStatus && ALLOWED_STATUSES.has(rawStatus) ? rawStatus : "active",
    };
  };

  const resolveSupplierByCode = async (
    supplierCode: string,
    cache: Map<string, Supplier>,
  ): Promise<Supplier | undefined> => {
    const cached = cache.get(supplierCode);
    if (cached) return cached;
    const res = await fetchSuppliers({
      status: "active",
      page: 1,
      page_size: 20,
      q: supplierCode,
    });
    const match = (res.suppliers ?? []).find(
      (item) => item.supplier_code === supplierCode,
    );
    if (match) cache.set(supplierCode, match);
    return match;
  };

  const handleImport = async (items: Record<string, unknown>[]) => {
    const supplierCache = new Map<string, Supplier>();
    await runResourceCsvImport<ChannelImportRow>(items, async (row) => {
      const supplier = await resolveSupplierByCode(
        row.supplier_code,
        supplierCache,
      );
      if (!supplier) {
        throw new Error(`${t("channels.fields.supplier")}: ${row.supplier_code}`);
      }
      const created = await createChannel({
        supplier_id: supplier.id,
        channel_code: row.channel_code,
        name: row.name,
        path_prefix: row.path_prefix,
        cost_price: row.cost_price || "0.00",
        qps_limit: row.qps_limit,
      });
      if (row.status !== "active") {
        await updateChannel(created.id, { status: row.status });
      }
    });
  };

  const exportItems = useMemo(
    () => [
      {
        command: "page",
        label: t("common.actions.exportPage"),
        disabled: rows.length === 0,
      },
      {
        command: "selected",
        label: t("common.actions.exportSelected", {
          count: selectedIds.length,
        }),
        disabled: selectedIds.length === 0,
      },
    ],
    [t, rows.length, selectedIds.length],
  );

  const handleExportCommand = (command: string) => {
    const targetRows =
      command === "selected"
        ? rows.filter((r) => selectedIds.includes(r.id))
        : rows;
    const csvRows: ChannelExportRow[] = targetRows.map((row) => ({
      supplier_code: row.supplier_code,
      channel_code: row.channel_code,
      name: row.name,
      path_prefix: row.path_prefix,
      cost_price: formatCostPrice(row.cost_price),
      qps_limit: row.qps_limit,
      status: row.status,
    }));
    exportResourceCsv(
      csvRows,
      [
        { key: "supplier_code", label: t("channels.fields.supplier") },
        { key: "channel_code", label: t("channels.fields.channelCode") },
        { key: "name", label: t("channels.fields.name") },
        { key: "path_prefix", label: t("channels.fields.pathPrefix") },
        { key: "cost_price", label: t("channels.fields.costPrice") },
        { key: "qps_limit", label: t("channels.fields.qpsLimit") },
        { key: "status", label: t("common.fields.status") },
      ],
      `channels-${command}-${Date.now().toString(36)}.csv`,
    );
  };

  const columns = useMemo<DataTableColumn<Channel>[]>(
    () =>
      (
        [
          {
            id: "channel_code",
            header: t("channels.fields.channelCode"),
            minWidth: 140,
            mono: true,
            textValue: (row) => row.channel_code,
            cell: (row) => (
              <CopyableText value={row.channel_code} truncate />
            ),
          },
          {
            id: "name",
            header: t("channels.fields.name"),
            minWidth: 150,
            textValue: (row) => row.name,
            cell: (row) => (
              <span className="block w-full truncate font-medium" title={row.name}>
                {row.name}
              </span>
            ),
          },
          !lockedSupplier
            ? {
                id: "supplier",
                header: t("channels.fields.supplier"),
                minWidth: 160,
                textValue: (row) => `${row.supplier_name} (${row.supplier_code})`,
                cell: (row) => {
                  const text = `${row.supplier_name} (${row.supplier_code})`;
                  return (
                    <span className="block w-full truncate" title={text}>
                      {text}
                    </span>
                  );
                },
              }
            : null,
          {
            id: "cost_price",
            header: t("channels.fields.costPrice"),
            width: 108,
            align: "right",
            mono: true,
            cell: (row) => formatCostPrice(row.cost_price),
          },
          {
            id: "qps_limit",
            header: t("channels.fields.qpsLimit"),
            width: 100,
            align: "right",
            cell: (row) =>
              row.qps_limit === 0 ? (
                <Badge variant="outline">{t("channels.fields.qpsUnlimited")}</Badge>
              ) : (
                <span className="font-mono-tech tabular-nums">{row.qps_limit}</span>
              ),
          },
          {
            id: "status",
            header: t("common.fields.status"),
            width: 96,
            cell: (row) => (
              <StatusBadge
                status={
                  row.status === "active"
                    ? "ACTIVE"
                    : row.status === "suspended"
                      ? "SUSPENDED"
                      : "DISABLED"
                }
                label={channelStatusLabel(row.status)}
              />
            ),
          },
          {
            id: "operations",
            header: t("common.fields.operations"),
            width: canWrite ? 96 : 68,
            align: "right",
            cell: (row) => (
              <TableRowActions
                primary={{
                  key: "details",
                  label: t("common.actions.details"),
                  onClick: () => {
                    setActiveChannelId(row.id);
                    setDetailOpen(true);
                  },
                }}
                secondary={
                  canWrite
                    ? [
                        {
                          key: "edit",
                          label: t("channels.actions.edit"),
                          onClick: () => handleOpenEdit(row),
                        },
                        {
                          key: "delete",
                          label: t("common.actions.delete"),
                          danger: true,
                          onClick: () => setDeleteTarget(row),
                        },
                      ]
                    : []
                }
              />
            ),
          },
        ] as (DataTableColumn<Channel> | null)[]
      ).filter((col): col is DataTableColumn<Channel> => Boolean(col)),
    [t, canWrite, channelStatusLabel, lockedSupplier],
  );

  const handleSearch = useCallback(() => {
    setPage(1);
    setAppliedQ(qInput.trim());
  }, [qInput]);

  const handleFiltersChange = useCallback((next: ListFilter[]) => {
    setPage(1);
    setListFilters(next);
  }, []);

  const hasActiveSearch = Boolean(appliedQ) || listFilters.length > 0;

  return (
    <div className="flex flex-col flex-1 min-h-0 min-w-0">
      <DataTablePage
        toolbarInHeader={!embedded && active}
        columns={columns}
        data={rows}
        getRowId={(row) => row.id}
        loading={loading}
        emptyText={
          hasActiveSearch
            ? t("channels.empty.filtered")
            : t("channels.empty.default")
        }
        selectable={canWrite}
        selectedKeys={selectedIds}
        onSelectionChange={setSelectedIds}
        page={page}
        pageSize={pageSize}
        total={total}
        onPageChange={setPage}
        onPageSizeChange={(next) => {
          setPageSize(next);
          setPage(1);
        }}
        testId="channel-list-table"
        filters={
          <ListQueryBar
            q={qInput}
            onQChange={setQInput}
            filters={listFilters}
            onFiltersChange={handleFiltersChange}
            catalog={effectiveCatalog}
            onSearch={handleSearch}
          />
        }
        batchActions={
          canWrite
            ? (ids) => (
                <Button
                  type="button"
                  variant="danger"
                  size="md"
                  onClick={() => setBatchDeleteIds(ids)}
                  data-testid="channel-batch-delete-btn"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  {t("common.actions.delete")}
                </Button>
              )
            : undefined
        }
        actions={
          <>
            {canWrite && (
              <AuthorizationTooltipButton
                type="button"
                variant="outline"
                size="md"
                disabled={
                  supplierCheckStatus === "empty" ||
                  supplierCheckStatus === "no_permission"
                }
                disabledReason={
                  supplierCheckStatus === "no_permission"
                    ? t("httpMsg.forbidden")
                    : t("channels.messages.createSupplierFirst")
                }
                onClick={() => void handleOpenImport()}
              >
                <Upload className="h-3.5 w-3.5" />
                {t("common.actions.import")}
              </AuthorizationTooltipButton>
            )}
            <ExportDropdown
              items={exportItems}
              disabled={rows.length === 0}
              onCommand={handleExportCommand}
            />
            {canWrite && (
              <AuthorizationTooltipButton
                type="button"
                variant="primary"
                size="md"
                disabled={
                  supplierCheckStatus === "empty" ||
                  supplierCheckStatus === "no_permission"
                }
                disabledReason={
                  supplierCheckStatus === "no_permission"
                    ? t("httpMsg.forbidden")
                    : t("channels.messages.createSupplierFirst")
                }
                onClick={() => void handleOpenCreate()}
                data-testid="channel-create-btn"
              >
                <Plus className="h-3.5 w-3.5" />
                {t("channels.actions.add")}
              </AuthorizationTooltipButton>
            )}
            <RefreshButton
              onRefresh={() => void loadData()}
              loading={loading}
            />
          </>
        }
      />

      <ChannelFormModal
        open={formOpen}
        channel={editingChannel}
        lockedSupplier={lockedSupplier}
        onClose={() => setFormOpen(false)}
        onSuccess={handleFormSuccess}
      />

      <ChannelDetailDrawer
        open={detailOpen}
        channelId={activeChannelId}
        reloadToken={detailReloadToken}
        onClose={() => setDetailOpen(false)}
        onEdit={handleOpenEdit}
      />

      <CsvImportModal
        open={importOpen}
        onClose={() => setImportOpen(false)}
        title={t("common.actions.import")}
        columns={importColumns}
        formatHint={importFormatHint}
        uniqueKey="unique_key"
        existingData={importExistingData}
        validator={validateImportRow}
        transformer={transformImportRow}
        onImport={handleImport}
        showSuccessMessage={false}
        showErrorMessage={false}
        onSuccess={() => void loadData()}
      />

      <ConfirmDialog
        open={Boolean(deleteTarget)}
        onClose={() => setDeleteTarget(null)}
        onConfirm={() => void handleConfirmSingleDelete()}
        title={t("common.warning")}
        description={
          deleteTarget
            ? t("channels.messages.deleteConfirm", { name: deleteTarget.name })
            : ""
        }
        confirmLabel={t("common.confirm")}
        cancelLabel={t("common.cancel")}
        loading={deleting}
      />

      <ConfirmDialog
        open={Boolean(batchDeleteIds)}
        onClose={() => setBatchDeleteIds(null)}
        onConfirm={() => void handleConfirmBatchDelete()}
        title={t("common.actions.delete")}
        description={
          batchDeleteIds
            ? t("feedback.batch.confirmSelectedAction", {
                action: t("common.actions.delete"),
                count: batchDeleteIds.length,
              })
            : ""
        }
        confirmLabel={t("common.actions.delete")}
        cancelLabel={t("common.cancel")}
        loading={deleting}
      />
    </div>
  );
}
