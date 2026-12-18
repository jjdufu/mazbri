import { useCallback, useEffect, useMemo, useState } from "react";
import { useSearchParams } from "react-router";
import {
  Plus,
  RotateCw,
  Trash2,
  Upload,
} from "lucide-react";
import {
  createCallbackSubscription,
  deleteCallbackSubscription,
  fetchCallbackDeliveries,
  fetchCallbackSubscriptions,
  retryCallbackDelivery,
  type CallbackDeliveryLog,
  type CallbackSubscription,
} from "@/api/callback";
import { CsvImportModal } from "@/components/common/CsvImportModal";
import { ExportDropdown } from "@/components/common/ExportDropdown";
import {
  DEFAULT_PAGE_SIZE,
  Button,
  ConfirmDialog,
  CopyableText,
  DataTablePage,
  DetailKeyValueGrid,
  Modal,
  ListQueryBar,
  TableRowActions,
  StatusBadge,
  Tabs,
  type DataTableColumn,
  type TabOption,
  RefreshButton,
} from "@/components/ui";
import {
  callbackDeliveriesCatalog,
  callbackSubscriptionsCatalog,
} from "@/list-catalog/callbacks";
import { PageHeaderTabs } from "@/components/layout";
import { $t, useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type { ListFilter } from "@/types/list-query";
import { EMPTY_PLACEHOLDER, formatDateTime } from "@/utils/format";
import { getUserFacingErrorMessage } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import { encodeFilters } from "@/utils/list-query/serialize";
import { isBizRole } from "@/utils/ops/roles";
import {
  exportResourceCsv,
  runResourceCsvImport,
  type ColumnConfig,
} from "@/utils/resource-csv";
import { runSerialBatchDelete } from "@/utils/batchDelete";
import { logger } from "@/utils/sys/logger";
import { showErrorToast, showSuccessToast } from "@/utils/ui/message-guard";
import { CreateCallbackModal } from "./CreateCallbackModal";

type CallbackTab = "subscriptions" | "deliveries";

interface SubscriptionImportRow extends Record<string, unknown> {
  unique_key: string;
  tenant_code: string;
  product_code: string;
  callback_url: string;
  secret_key: string;
}

interface SubscriptionExportRow extends Record<string, unknown> {
  tenant_code: string;
  tenant_id: string;
  product_code: string;
  callback_url: string;
  status: string;
}

function resolveTab(raw: string | null): CallbackTab {
  return raw === "deliveries" ? "deliveries" : "subscriptions";
}

function deliveryStatusKey(status: string): string {
  if (status === "success") return "SUCCESS";
  if (status === "processing") return "PROCESSING";
  if (status === "failed" || status === "abandoned") return "FAILED";
  if (status === "retrying") return "WARNING";
  return "PENDING";
}

export function CallbacksPage() {
  const { t } = useT();
  const [searchParams, setSearchParams] = useSearchParams();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = isBizRole(role);

  const activeTab = resolveTab(searchParams.get("tab"));
  const [loadedTabs, setLoadedTabs] = useState<Set<CallbackTab>>(
    () => new Set([activeTab]),
  );

  // Subscriptions state
  const [subLoading, setSubLoading] = useState(false);
  const [subscriptions, setSubscriptions] = useState<CallbackSubscription[]>(
    [],
  );
  const [subPage, setSubPage] = useState(1);
  const [subPageSize, setSubPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [subTotal, setSubTotal] = useState(0);
  const [subQInput, setSubQInput] = useState("");
  const [subAppliedQ, setSubAppliedQ] = useState("");
  const [subFilters, setSubFilters] = useState<ListFilter[]>([]);
  const [selectedSubIds, setSelectedSubIds] = useState<string[]>([]);

  const [createOpen, setCreateOpen] = useState(false);
  const [importOpen, setImportOpen] = useState(false);
  const [deleteTarget, setDeleteTarget] =
    useState<CallbackSubscription | null>(null);
  const [batchDeleteIds, setBatchDeleteIds] = useState<string[] | null>(null);
  const [deleting, setDeleting] = useState(false);

  // Deliveries state
  const [delLoading, setDelLoading] = useState(false);
  const [deliveries, setDeliveries] = useState<CallbackDeliveryLog[]>([]);
  const [delPage, setDelPage] = useState(1);
  const [delPageSize, setDelPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [delTotal, setDelTotal] = useState(0);
  const [delQInput, setDelQInput] = useState("");
  const [delAppliedQ, setDelAppliedQ] = useState("");
  const [delFilters, setDelFilters] = useState<ListFilter[]>([]);
  const [detailDelivery, setDetailDelivery] =
    useState<CallbackDeliveryLog | null>(null);
  const [retryTarget, setRetryTarget] = useState<CallbackDeliveryLog | null>(
    null,
  );
  const [retryingId, setRetryingId] = useState<string | null>(null);
  const subRequest = useAbortableRequest();
  const delRequest = useAbortableRequest();
  const subsLoaded = loadedTabs.has("subscriptions");
  const delsLoaded = loadedTabs.has("deliveries");

  useEffect(() => {
    setLoadedTabs((prev) => {
      if (prev.has(activeTab)) return prev;
      const next = new Set(prev);
      next.add(activeTab);
      return next;
    });
  }, [activeTab]);

  const handleTabChange = (next: CallbackTab) => {
    const nextParams = new URLSearchParams(searchParams);
    nextParams.set("tab", next);
    setSearchParams(nextParams, { replace: true });
  };

  const loadSubscriptions = useCallback(async () => {
    const { signal, isCurrent } = subRequest.begin();
    setSubLoading(true);
    try {
      const res = await fetchCallbackSubscriptions(
        {
          q: subAppliedQ || undefined,
          filters: encodeFilters(subFilters).filters,
          page: subPage,
          page_size: subPageSize,
        },
        signal,
      );
      if (!isCurrent()) return;
      setSubscriptions(res.data ?? []);
      setSubTotal(res.total ?? 0);
      setSelectedSubIds([]);
    } catch (error) {
      if (!isCurrent() || isRequestCancelled(error) || isMfaStepUpCancelled(error)) {
        return;
      }
      showErrorToast(
        getUserFacingErrorMessage(error, $t("callbacks.messages.fetchListFailed")),
      );
    } finally {
      if (isCurrent()) setSubLoading(false);
    }
  }, [subAppliedQ, subFilters, subPage, subPageSize, subRequest]);

  const loadDeliveries = useCallback(async () => {
    const { signal, isCurrent } = delRequest.begin();
    setDelLoading(true);
    try {
      const res = await fetchCallbackDeliveries(
        {
          q: delAppliedQ || undefined,
          filters: encodeFilters(delFilters).filters,
          page: delPage,
          page_size: delPageSize,
        },
        signal,
      );
      if (!isCurrent()) return;
      setDeliveries(res.data ?? []);
      setDelTotal(res.total ?? 0);
    } catch (error) {
      if (!isCurrent() || isRequestCancelled(error) || isMfaStepUpCancelled(error)) {
        return;
      }
      showErrorToast(
        getUserFacingErrorMessage(
          error,
          $t("callbacks.messages.fetchDeliveriesFailed"),
        ),
      );
    } finally {
      if (isCurrent()) setDelLoading(false);
    }
  }, [delAppliedQ, delFilters, delPage, delPageSize, delRequest]);

  const handleSubSearch = useCallback(() => {
    setSubPage(1);
    setSubAppliedQ(subQInput.trim());
  }, [subQInput]);

  const handleSubFiltersChange = useCallback((next: ListFilter[]) => {
    setSubPage(1);
    setSubFilters(next);
  }, []);

  const handleDelSearch = useCallback(() => {
    setDelPage(1);
    setDelAppliedQ(delQInput.trim());
  }, [delQInput]);

  const handleDelFiltersChange = useCallback((next: ListFilter[]) => {
    setDelPage(1);
    setDelFilters(next);
  }, []);

  useEffect(() => {
    if (subsLoaded) {
      void loadSubscriptions();
    }
  }, [subsLoaded, loadSubscriptions]);

  useEffect(() => {
    if (delsLoaded) {
      void loadDeliveries();
    }
  }, [delsLoaded, loadDeliveries]);

  const deliveryStatusLabel = useCallback(
    (status: string) => {
      if (status === "success") return t("callbacks.status.success");
      if (status === "processing") return t("callbacks.status.processing");
      if (status === "failed") return t("callbacks.status.failed");
      if (status === "abandoned") return t("callbacks.status.abandoned");
      if (status === "retrying") return t("callbacks.status.retrying");
      if (status === "pending") return t("common.status.pending");
      return status || EMPTY_PLACEHOLDER;
    },
    [t],
  );

  const handleConfirmSingleDelete = async () => {
    if (!deleteTarget || deleting) return;
    setDeleting(true);
    try {
      await deleteCallbackSubscription(deleteTarget.id);
      showSuccessToast(t("common.feedback.deleteSuccess"));
      setDeleteTarget(null);
      await loadSubscriptions();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to delete callback subscription:", error);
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
        deleteCallbackSubscription,
        (id, error) =>
          logger.error(`Failed to delete callback subscription ${id}:`, error),
      );
      if (deleted.length > 0) {
        if (remaining.length === 0) {
          showSuccessToast(t("common.feedback.deleteSuccess"));
        }
        await loadSubscriptions();
      }
      setSelectedSubIds(remaining);
      setBatchDeleteIds(null);
    } finally {
      setDeleting(false);
    }
  };

  const handleRetryDelivery = async (row: CallbackDeliveryLog) => {
    if (retryingId) return;
    setRetryingId(row.id);
    try {
      await retryCallbackDelivery(row.id);
      showSuccessToast(t("callbacks.messages.retrySuccess"));
      await loadDeliveries();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        showErrorToast(
          getUserFacingErrorMessage(error, t("callbacks.messages.retryFailed")),
        );
      }
    } finally {
      setRetryingId(null);
    }
  };

  // CSV import / export for subscriptions
  const importColumns = useMemo<ColumnConfig[]>(
    () => [
      {
        key: "tenant_code",
        label: t("callbacks.columns.tenantCode"),
        required: true,
      },
      {
        key: "product_code",
        label: t("callbacks.columns.productCode"),
        required: true,
      },
      {
        key: "callback_url",
        label: t("callbacks.columns.callbackUrl"),
        required: true,
      },
      {
        key: "secret_key",
        label: t("callbacks.fields.secret"),
        required: true,
      },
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
      subscriptions.map((row) => ({
        unique_key: `${row.tenant_code}/${row.product_code}`,
      })),
    [subscriptions],
  );

  const validateImportRow = (row: Record<string, string>) => {
    if (!row.tenant_code?.trim()) {
      return {
        valid: false,
        reason: t("callbacks.validation.tenantCodeRequired"),
      };
    }
    if (!row.product_code?.trim()) {
      return {
        valid: false,
        reason: t("callbacks.validation.productCodeRequired"),
      };
    }
    if (!row.callback_url?.trim()) {
      return {
        valid: false,
        reason: t("callbacks.validation.callbackUrlRequired"),
      };
    }
    if (!row.secret_key?.trim()) {
      return {
        valid: false,
        reason: t("callbacks.validation.secretKeyRequired"),
      };
    }
    return { valid: true };
  };

  const transformImportRow = (
    row: Record<string, string>,
  ): SubscriptionImportRow => ({
    unique_key: `${row.tenant_code.trim()}/${row.product_code.trim()}`,
    tenant_code: row.tenant_code.trim(),
    product_code: row.product_code.trim(),
    callback_url: row.callback_url.trim(),
    secret_key: row.secret_key.trim(),
  });

  const handleImport = async (items: Record<string, unknown>[]) => {
    await runResourceCsvImport<SubscriptionImportRow>(
      items,
      async (row) => {
        await createCallbackSubscription({
          tenant_code: row.tenant_code,
          product_code: row.product_code,
          callback_url: row.callback_url,
          secret_key: row.secret_key,
        });
      },
      {
        onError: (error) => {
          logger.error("Failed to import callback subscription:", error);
        },
      },
    );
  };

  const exportItems = useMemo(
    () => [
      {
        command: "page",
        label: t("common.actions.exportPage"),
        disabled: subscriptions.length === 0,
      },
      {
        command: "selected",
        label: t("common.actions.exportSelected", {
          count: selectedSubIds.length,
        }),
        disabled: selectedSubIds.length === 0,
      },
    ],
    [t, subscriptions.length, selectedSubIds.length],
  );

  const handleExportCommand = (command: string) => {
    const rows =
      command === "selected"
        ? subscriptions.filter((r) => selectedSubIds.includes(r.id))
        : subscriptions;
    const csvRows: SubscriptionExportRow[] = rows.map((row) => ({
      tenant_code: row.tenant_code,
      tenant_id: row.tenant_id,
      product_code: row.product_code,
      callback_url: row.callback_url,
      status: row.is_active
        ? t("common.status.enabled")
        : t("common.status.disabled"),
    }));
    exportResourceCsv(
      csvRows,
      [
        { key: "tenant_code", label: t("callbacks.columns.tenantCode") },
        { key: "tenant_id", label: t("callbacks.columns.tenantAccount") },
        { key: "product_code", label: t("callbacks.columns.productCode") },
        { key: "callback_url", label: t("callbacks.columns.callbackUrl") },
        { key: "status", label: t("common.fields.status") },
      ],
      `callback-subscriptions-${command}-${Date.now().toString(36)}.csv`,
    );
  };

  const subscriptionColumns = useMemo<DataTableColumn<CallbackSubscription>[]>(
    () => {
      const cols: DataTableColumn<CallbackSubscription>[] = [
        {
          id: "tenant_code",
          header: t("callbacks.columns.tenantCode"),
          width: 136,
          cell: (row) => <CopyableText value={row.tenant_code} />,
        },
        {
          id: "tenant_id",
          header: t("callbacks.columns.tenantAccount"),
          width: 168,
          cell: (row) => (
            <CopyableText
              value={row.tenant_id}
              truncate
              maxWidthClass="max-w-[140px]"
            />
          ),
        },
        {
          id: "product_code",
          header: t("callbacks.columns.productCode"),
          width: 152,
          cell: (row) => <CopyableText value={row.product_code} />,
        },
        {
          id: "callback_url",
          header: t("callbacks.columns.callbackUrl"),
          minWidth: 200,
          cell: (row) => (
            <CopyableText
              value={row.callback_url}
              truncate
              maxWidthClass="max-w-[300px]"
            />
          ),
        },
        {
          id: "is_active",
          header: t("common.fields.status"),
          width: 104,
          cell: (row) => (
            <StatusBadge
              status={row.is_active ? "ENABLED" : "DISABLED"}
              label={
                row.is_active
                  ? t("common.status.enabled")
                  : t("common.status.disabled")
              }
            />
          ),
        },
      ];
      if (canWrite) {
        cols.push({
          id: "operations",
          header: t("common.fields.operations"),
          width: 96,
          align: "right",
          cell: (row) => (
            <Button
              type="button"
              variant="link"
              size="xs"
              className="text-muted-foreground hover:text-danger-fg hover:bg-danger-fg/10"
              onClick={() => setDeleteTarget(row)}
            >
              {t("common.actions.delete")}
            </Button>
          ),
        });
      }
      return cols;
    },
    [t, canWrite],
  );

  const deliveryColumns = useMemo<DataTableColumn<CallbackDeliveryLog>[]>(
    () => [
      {
        id: "event_id",
        header: t("callbacks.columns.eventId"),
        width: 164,
        maxWidth: 184,
        mono: true,
        cell: (row) => <CopyableText value={row.event_id} middleEllipsis />,
      },
      {
        id: "callback_url",
        header: t("callbacks.columns.callbackUrl"),
        minWidth: 160,
        cell: (row) => (
          <CopyableText
            value={row.callback_url}
            truncate
            maxWidthClass="max-w-[220px]"
          />
        ),
      },
      {
        id: "status",
        header: t("common.fields.status"),
        width: 96,
        cell: (row) => (
          <StatusBadge
            status={deliveryStatusKey(row.status)}
            label={deliveryStatusLabel(row.status)}
          />
        ),
      },
      {
        id: "retry_count",
        header: t("callbacks.columns.retryCount"),
        width: 80,
        align: "right",
        mono: true,
        accessorKey: "retry_count",
      },
      {
        id: "last_response_code",
        header: t("callbacks.columns.responseCode"),
        width: 88,
        align: "right",
        mono: true,
        cell: (row) =>
          row.last_response_code != null
            ? String(row.last_response_code)
            : EMPTY_PLACEHOLDER,
      },
      {
        id: "last_error",
        header: t("callbacks.columns.failureReason"),
        minWidth: 132,
        cell: (row) =>
          row.last_error ? (
            <span
              className="block max-w-[200px] truncate text-danger-fg"
              title={row.last_error}
            >
              {row.last_error}
            </span>
          ) : (
            <span className="text-muted-foreground">{EMPTY_PLACEHOLDER}</span>
          ),
      },
      {
        id: "created_at",
        header: t("common.fields.createdAt"),
        width: 152,
        mono: true,
        cell: (row) => formatDateTime(row.created_at),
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
              onClick: () => setDetailDelivery(row),
            }}
            secondary={
              canWrite
                ? [
                    {
                      key: "retry",
                      label: t("callbacks.actions.retry"),
                      icon: <RotateCw className="h-3.5 w-3.5" />,
                      disabled:
                        row.status === "success" ||
                        row.status === "processing" ||
                        retryingId === row.id,
                      onClick: () => setRetryTarget(row),
                    },
                  ]
                : []
            }
          />
        ),
      },
    ],
    [t, canWrite, deliveryStatusLabel, retryingId],
  );

  const tabItems: TabOption<CallbackTab>[] = [
    {
      key: "subscriptions",
      label: t("callbacks.tabs.subscriptions"),
      testId: "tab-subscriptions",
    },
    {
      key: "deliveries",
      label: t("callbacks.tabs.deliveries"),
      testId: "tab-deliveries",
    },
  ];

  return (
    <div
      className="flex flex-col flex-1 min-h-0 gap-4 min-w-0"
      data-testid="callbacks-page"
    >
      <PageHeaderTabs>
        <Tabs
          variant="inline"
          items={tabItems}
          value={activeTab}
          onChange={handleTabChange}
        />
      </PageHeaderTabs>

      {loadedTabs.has("subscriptions") && (
        <div
          className={
            activeTab === "subscriptions"
              ? "flex flex-col flex-1 min-h-0 min-w-0"
              : "hidden"
          }
        >
          <DataTablePage
            toolbarInHeader={activeTab === "subscriptions"}
            columns={subscriptionColumns}
            data={subscriptions}
            getRowId={(row) => row.id}
            loading={subLoading}
            selectable={canWrite}
            selectedKeys={selectedSubIds}
            onSelectionChange={setSelectedSubIds}
            page={subPage}
            pageSize={subPageSize}
            total={subTotal}
            onPageChange={setSubPage}
            onPageSizeChange={(next) => {
              setSubPageSize(next);
              setSubPage(1);
            }}
            testId="callback-subscriptions-table"
            filters={
              <ListQueryBar
                q={subQInput}
                onQChange={setSubQInput}
                filters={subFilters}
                onFiltersChange={handleSubFiltersChange}
                catalog={callbackSubscriptionsCatalog}
                onSearch={handleSubSearch}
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
                      data-testid="callback-batch-delete-btn"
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
                  <Button
                    type="button"
                    variant="outline"
                    size="md"
                    onClick={() => setImportOpen(true)}
                  >
                    <Upload className="h-3.5 w-3.5" />
                    {t("common.actions.import")}
                  </Button>
                )}
                <ExportDropdown
                  items={exportItems}
                  disabled={subscriptions.length === 0}
                  onCommand={handleExportCommand}
                />
                {canWrite && (
                  <Button
                    type="button"
                    variant="primary"
                    size="md"
                    onClick={() => setCreateOpen(true)}
                    data-testid="callback-create-btn"
                  >
                    <Plus className="h-3.5 w-3.5" />
                    {t("callbacks.actions.addSubscription")}
                  </Button>
                )}
                <RefreshButton
                  onRefresh={() => void loadSubscriptions()}
                  loading={subLoading}
                />
              </>
            }
          />
        </div>
      )}

      {loadedTabs.has("deliveries") && (
        <div
          className={
            activeTab === "deliveries"
              ? "flex flex-col flex-1 min-h-0 min-w-0"
              : "hidden"
          }
        >
          <DataTablePage
            toolbarInHeader={activeTab === "deliveries"}
            columns={deliveryColumns}
            data={deliveries}
            getRowId={(row) => row.id}
            loading={delLoading}
            page={delPage}
            pageSize={delPageSize}
            total={delTotal}
            onPageChange={setDelPage}
            onPageSizeChange={(next) => {
              setDelPageSize(next);
              setDelPage(1);
            }}
            testId="callback-deliveries-table"
            filters={
              <ListQueryBar
                q={delQInput}
                onQChange={setDelQInput}
                filters={delFilters}
                onFiltersChange={handleDelFiltersChange}
                catalog={callbackDeliveriesCatalog}
                onSearch={handleDelSearch}
              />
            }
            actions={
              <RefreshButton
                onRefresh={() => void loadDeliveries()}
                loading={delLoading}
              />
            }
          />
        </div>
      )}

      <CreateCallbackModal
        open={createOpen}
        onClose={() => setCreateOpen(false)}
        onSuccess={loadSubscriptions}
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
        onSuccess={() => void loadSubscriptions()}
      />

      <ConfirmDialog
        open={Boolean(deleteTarget)}
        onClose={() => setDeleteTarget(null)}
        onConfirm={() => void handleConfirmSingleDelete()}
        title={t("common.actions.delete")}
        description={t("callbacks.messages.deleteConfirm")}
        confirmLabel={t("common.actions.delete")}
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

      <ConfirmDialog
        open={Boolean(retryTarget)}
        onClose={() => setRetryTarget(null)}
        onConfirm={async () => {
          if (!retryTarget) return;
          const target = retryTarget;
          await handleRetryDelivery(target);
          setRetryTarget(null);
          if (detailDelivery?.id === target.id) {
            setDetailDelivery(null);
          }
        }}
        title={t("callbacks.actions.retry")}
        description={
          retryTarget
            ? t("callbacks.messages.retryConfirm", {
                eventId: retryTarget.event_id,
              })
            : ""
        }
        confirmLabel={t("callbacks.actions.retry")}
        cancelLabel={t("common.cancel")}
        danger={false}
        loading={Boolean(retryTarget && retryingId === retryTarget.id)}
      />

      <Modal
        open={Boolean(detailDelivery)}
        onClose={() => setDetailDelivery(null)}
        title={t("callbacks.tabs.deliveries")}
        subtitle={detailDelivery?.event_id}
        size="md"
        footer={
          <>
            {canWrite &&
              detailDelivery &&
              detailDelivery.status !== "success" && (
                <Button
                  type="button"
                  variant="primary"
                  loading={retryingId === detailDelivery.id}
                  onClick={() => setRetryTarget(detailDelivery)}
                >
                  <RotateCw className="h-3.5 w-3.5" />
                  {t("callbacks.actions.retry")}
                </Button>
              )}
            <Button
              type="button"
              variant="outline"
              onClick={() => setDetailDelivery(null)}
            >
              {t("common.actions.close")}
            </Button>
          </>
        }
      >
        {detailDelivery && (
          <DetailKeyValueGrid
            variant="rows"
            items={[
              {
                key: "eventId",
                label: t("callbacks.columns.eventId"),
                value: <CopyableText value={detailDelivery.event_id} />,
              },
              {
                key: "callbackUrl",
                label: t("callbacks.columns.callbackUrl"),
                value: <CopyableText value={detailDelivery.callback_url} />,
              },
              {
                key: "status",
                label: t("common.fields.status"),
                value: (
                  <StatusBadge
                    status={deliveryStatusKey(detailDelivery.status)}
                    label={deliveryStatusLabel(detailDelivery.status)}
                  />
                ),
              },
              {
                key: "retryCount",
                label: t("callbacks.columns.retryCount"),
                mono: true,
                valueClassName: "tabular-nums",
                value: detailDelivery.retry_count,
              },
              {
                key: "responseCode",
                label: t("callbacks.columns.responseCode"),
                mono: true,
                valueClassName: "tabular-nums",
                value: detailDelivery.last_response_code ?? EMPTY_PLACEHOLDER,
              },
              {
                key: "failureReason",
                label: t("callbacks.columns.failureReason"),
                valueClassName: "break-all text-danger-fg",
                value: detailDelivery.last_error || EMPTY_PLACEHOLDER,
              },
              {
                key: "createdAt",
                label: t("common.fields.createdAt"),
                mono: true,
                valueClassName: "tabular-nums",
                value: formatDateTime(detailDelivery.created_at),
              },
              {
                key: "updatedAt",
                label: t("common.fields.updatedAt"),
                mono: true,
                valueClassName: "tabular-nums",
                value: formatDateTime(detailDelivery.updated_at),
              },
            ]}
          />
        )}
      </Modal>
    </div>
  );
}
