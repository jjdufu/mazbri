import { useCallback, useEffect, useMemo, useState } from "react";
import { Download, Plus, Trash2 } from "lucide-react";
import { deleteAdmin, fetchAdminList } from "@/api/admin";
import {
  DEFAULT_PAGE_SIZE,
  Badge,
  Button,
  ConfirmDialog,
  DataTablePage,
  ListQueryBar,
  StatusBadge,
  TableRowActions,
  type DataTableColumn,
  RefreshButton,
} from "@/components/ui";
import { usersCatalog } from "@/list-catalog/common-resources";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type { AdminUser } from "@/types/api/admin";
import type { ListFilter } from "@/types/list-query";
import { downloadCsv, generateCsv } from "@/utils/csv";
import { runSerialBatchDelete } from "@/utils/batchDelete";
import { getRoleLabel } from "@/utils/display-labels";
import { EMPTY_PLACEHOLDER, formatDateTime } from "@/utils/format";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  isRequestCancelled,
  useAbortableRequest,
} from "@/utils/http/useAbortableRequest";
import { encodeFilters } from "@/utils/list-query/serialize";
import { isAdminRole } from "@/utils/ops/roles";
import { logger } from "@/utils/sys/logger";
import {
  showSuccessToast,
  showWarningToast,
} from "@/utils/ui/message-guard";
import { UserChangePasswordModal } from "./UserChangePasswordModal";
import { UserCreateModal } from "./UserCreateModal";
import { UserDetailDrawer } from "./UserDetailDrawer";

function roleBadgeVariant(role: string): "danger" | "xblue" | "neutral" {
  if (role === "R_ADMIN") return "danger";
  if (role === "R_FINANCE") return "xblue";
  return "neutral";
}

export function UsersPage() {
  const { t } = useT();
  const currentUserId = useAuthStore((s) => String(s.info.id ?? ""));
  const currentUserRole = useAuthStore((s) => s.info.role);
  const currentUsername = useAuthStore((s) => s.info.username ?? "");
  const isCurrentSuperAdmin = isAdminRole(currentUserRole);

  const [rows, setRows] = useState<AdminUser[]>([]);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [loading, setLoading] = useState(false);

  const [qInput, setQInput] = useState("");
  const [appliedQ, setAppliedQ] = useState("");
  const [listFilters, setListFilters] = useState<ListFilter[]>([]);

  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [createOpen, setCreateOpen] = useState(false);
  const [changePwOpen, setChangePwOpen] = useState(false);
  const [detailOpen, setDetailOpen] = useState(false);
  const [selectedAdmin, setSelectedAdmin] = useState<AdminUser | null>(null);

  const [deleteTarget, setDeleteTarget] = useState<AdminUser | null>(null);
  const [batchDeleteIds, setBatchDeleteIds] = useState<string[] | null>(null);
  const [deleting, setDeleting] = useState(false);
  const listReq = useAbortableRequest();

  const loadData = useCallback(async () => {
    const { signal, isCurrent } = listReq.begin();
    setLoading(true);
    try {
      const res = await fetchAdminList(
        {
          page,
          page_size: pageSize,
          q: appliedQ || undefined,
          filters:
            listFilters.length > 0
              ? encodeFilters(listFilters).filters
              : undefined,
        },
        signal,
      );
      if (!isCurrent()) return;
      setRows(res.items ?? []);
      setTotal(res.total ?? 0);
      setSelectedIds([]);
    } catch (error) {
      if (isRequestCancelled(error) || isMfaStepUpCancelled(error)) return;
      logger.error("Failed to fetch admin list:", error);
    } finally {
      if (isCurrent()) setLoading(false);
    }
  }, [listReq, page, pageSize, appliedQ, listFilters]);

  useEffect(() => {
    void loadData();
  }, [loadData]);

  const handleSearch = useCallback(() => {
    setPage(1);
    setAppliedQ(qInput.trim());
  }, [qInput]);

  const handleFiltersChange = useCallback((next: ListFilter[]) => {
    setPage(1);
    setListFilters(next);
  }, []);

  const handleExportCsv = () => {
    const targetRows =
      selectedIds.length > 0
        ? rows.filter((row) => selectedIds.includes(row.id))
        : rows;
    if (targetRows.length === 0) return;

    const exportData = targetRows.map((row) => ({
      username: row.username,
      display_name: row.display_name,
      email: row.email ?? "",
      role: row.role,
      status: row.is_active !== false ? "active" : "inactive",
      mfa_enabled: row.mfa_enabled,
      mfa_required: row.mfa_required,
      force_password_reset: row.force_password_reset,
      created_at: formatDateTime(row.created_at),
    }));

    const csv = generateCsv(exportData, [
      { key: "username", label: t("userManagement.list.columns.username") },
      {
        key: "display_name",
        label: t("userManagement.list.columns.displayName"),
      },
      { key: "email", label: t("userManagement.list.columns.email") },
      { key: "role", label: t("userManagement.list.columns.role") },
      { key: "status", label: t("userManagement.list.columns.status") },
      { key: "mfa_enabled", label: t("userManagement.list.columns.mfa") },
      {
        key: "mfa_required",
        label: t("userManagement.list.columns.mfaRequired"),
      },
      {
        key: "force_password_reset",
        label: t("userManagement.createDialog.fields.firstLogin"),
      },
      { key: "created_at", label: t("userManagement.list.columns.createdAt") },
    ]);
    const scope = selectedIds.length > 0 ? "selected" : "page";
    downloadCsv(csv, `users-${scope}-${Date.now().toString(36)}.csv`);
  };

  const handleConfirmSingleDelete = async () => {
    if (!deleteTarget || deleting) return;
    if (deleteTarget.role === "R_ADMIN") {
      showWarningToast(t("userManagement.messages.deleteSystemAdminBlocked"));
      setDeleteTarget(null);
      return;
    }
    setDeleting(true);
    try {
      await deleteAdmin(deleteTarget.id);
      showSuccessToast(t("common.feedback.deleteSuccess"));
      setDeleteTarget(null);
      void loadData();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to delete user:", error);
      }
    } finally {
      setDeleting(false);
    }
  };

  const handleConfirmBatchDelete = async () => {
    if (!batchDeleteIds || batchDeleteIds.length === 0 || deleting) return;
    const targets = rows.filter(
      (r) =>
        batchDeleteIds.includes(r.id) &&
        r.role !== "R_ADMIN" &&
        r.id !== currentUserId,
    );
    if (targets.length === 0) {
      showWarningToast(t("userManagement.messages.deleteSystemAdminBlocked"));
      setBatchDeleteIds(null);
      return;
    }
    const usernameById = new Map(
      targets.map((target) => [target.id, target.username] as const),
    );
    setDeleting(true);
    try {
      const result = await runSerialBatchDelete(
        targets.map((target) => target.id),
        (id) => deleteAdmin(id),
        (id, error) => {
          logger.error(
            `Failed to delete user ${usernameById.get(id) ?? id}:`,
            error,
          );
        },
      );
      if (result.deleted.length > 0) {
        showSuccessToast(t("common.feedback.deleteSuccess"));
        void loadData();
      }
      setSelectedIds(result.remaining);
      setBatchDeleteIds(null);
    } finally {
      setDeleting(false);
    }
  };

  const columns = useMemo<DataTableColumn<AdminUser>[]>(
    () => [
      {
        id: "username",
        header: t("userManagement.list.columns.username"),
        minWidth: 110,
        textValue: (row) => row.username,
        cell: (row) => (
          <span
            className="block w-full truncate font-medium text-foreground"
            title={row.username}
          >
            {row.username}
          </span>
        ),
      },
      {
        id: "display_name",
        header: t("userManagement.list.columns.displayName"),
        minWidth: 110,
        textValue: (row) => row.display_name || "",
        cell: (row) => (
          <span
            className="block w-full truncate text-foreground"
            title={row.display_name || undefined}
          >
            {row.display_name || EMPTY_PLACEHOLDER}
          </span>
        ),
      },
      {
        id: "email",
        header: t("userManagement.list.columns.email"),
        minWidth: 160,
        textValue: (row) => row.email || "",
        cell: (row) => (
          <span
            className="block w-full truncate text-muted-foreground"
            title={row.email || undefined}
          >
            {row.email || EMPTY_PLACEHOLDER}
          </span>
        ),
      },
      {
        id: "role",
        header: t("userManagement.list.columns.role"),
        width: 100,
        cell: (row) => (
          <Badge variant={roleBadgeVariant(row.role)}>
            {getRoleLabel(row.role)}
          </Badge>
        ),
      },
      {
        id: "status",
        header: t("userManagement.list.columns.status"),
        width: 84,
        align: "center",
        cell: (row) => (
          <StatusBadge
            status={row.is_active !== false ? "ACTIVE" : "DISABLED"}
            label={
              row.is_active !== false
                ? t("userManagement.status.active")
                : t("userManagement.status.inactive")
            }
          />
        ),
      },
      {
        id: "mfa_enabled",
        header: t("userManagement.list.columns.mfa"),
        width: 88,
        align: "center",
        cell: (row) => (
          <Badge variant={row.mfa_enabled ? "success" : "neutral"}>
            {row.mfa_enabled
              ? t("userManagement.status.mfaBound")
              : t("userManagement.status.mfaUnbound")}
          </Badge>
        ),
      },
      {
        id: "last_login_at",
        header: t("userManagement.list.columns.lastLogin"),
        width: 164,
        mono: true,
        cell: (row) => (
          <span className="whitespace-nowrap text-[11px] tabular-nums">
            {row.last_login_at
              ? formatDateTime(row.last_login_at)
              : EMPTY_PLACEHOLDER}
          </span>
        ),
      },
      {
        id: "operations",
        header: t("common.fields.operations"),
        width: 96,
        align: "right",
        cell: (row) => (
          <TableRowActions
            primary={{
              key: "details",
              label: t("common.actions.details"),
              onClick: () => {
                setSelectedAdmin(row);
                setDetailOpen(true);
              },
            }}
            secondary={
              row.role === "R_ADMIN"
                ? isCurrentSuperAdmin && row.id === currentUserId
                  ? [
                      {
                        key: "change-password",
                        label: t("accountSecurity.password.title"),
                        onClick: () => setChangePwOpen(true),
                      },
                    ]
                  : []
                : row.id !== currentUserId
                  ? [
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
    ],
    [t, currentUserId, isCurrentSuperAdmin],
  );

  const hasFilters = Boolean(appliedQ) || listFilters.length > 0;

  return (
    <div className="flex flex-col flex-1 min-h-0 min-w-0">
      <DataTablePage<AdminUser>
        toolbarInHeader
        testId="users-page"
        columns={columns}
        data={rows}
        getRowId={(row) => row.id}
        loading={loading}
        selectable
        selectedKeys={selectedIds}
        onSelectionChange={setSelectedIds}
        emptyText={
          hasFilters
            ? t("common.feedback.noMatchingData")
            : t("common.feedback.noData")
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
          <ListQueryBar
            q={qInput}
            onQChange={setQInput}
            filters={listFilters}
            onFiltersChange={handleFiltersChange}
            catalog={usersCatalog}
            onSearch={handleSearch}
          />
        }
        batchActions={(ids) => (
          <Button
            type="button"
            variant="danger"
            size="md"
            onClick={() => setBatchDeleteIds(ids)}
            data-testid="users-batch-delete-btn"
          >
            <Trash2 className="h-3.5 w-3.5" />
            {t("common.actions.delete")}
          </Button>
        )}
        actions={
          <>
            <Button
              type="button"
              variant="outline"
              size="md"
              disabled={rows.length === 0}
              onClick={handleExportCsv}
            >
              <Download className="h-3.5 w-3.5" />
              {t("common.actions.export")}
            </Button>
            <Button
              type="button"
              variant="primary"
              size="md"
              onClick={() => setCreateOpen(true)}
              data-testid="users-create-btn"
            >
              <Plus className="h-3.5 w-3.5" />
              {t("userManagement.list.addUser")}
            </Button>
            <RefreshButton
              onRefresh={() => void loadData()}
              loading={loading}
            />
          </>
        }
      />

      <UserCreateModal
        open={createOpen}
        onClose={() => setCreateOpen(false)}
        onSuccess={() => void loadData()}
      />

      <UserDetailDrawer
        open={detailOpen}
        adminId={selectedAdmin?.id ?? null}
        initialAdmin={selectedAdmin}
        onClose={() => setDetailOpen(false)}
        onChanged={() => void loadData()}
        onDeleted={() => void loadData()}
      />

      <UserChangePasswordModal
        open={changePwOpen}
        username={currentUsername}
        onClose={() => setChangePwOpen(false)}
        onSuccess={() => void loadData()}
      />

      <ConfirmDialog
        open={Boolean(deleteTarget)}
        onClose={() => setDeleteTarget(null)}
        onConfirm={() => void handleConfirmSingleDelete()}
        title={t("userManagement.detail.deleteUser")}
        description={t("userManagement.messages.deleteUserConfirm", {
          username: deleteTarget?.username ?? "",
        })}
        confirmLabel={t("common.actions.delete")}
        cancelLabel={t("common.cancel")}
        danger
        loading={deleting}
      />

      <ConfirmDialog
        open={Boolean(batchDeleteIds && batchDeleteIds.length > 0)}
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
        danger
        loading={deleting}
      />
    </div>
  );
}
