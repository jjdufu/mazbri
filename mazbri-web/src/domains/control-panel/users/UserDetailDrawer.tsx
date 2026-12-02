import { useCallback, useEffect, useState } from "react";
import { KeyRound, Loader2, Pencil, ShieldOff, Trash2 } from "lucide-react";
import {
  deleteAdmin,
  fetchAdminById,
  resetAdminMfa,
  setAdminStatus,
} from "@/api/admin";
import {
  Badge,
  Button,
  ConfirmDialog,
  CopyableText,
  DetailActionList,
  DetailKeyValueGrid,
  DetailSection,
  Drawer,
  StatusBadge,
  Switch,
} from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type { AdminUser } from "@/types/api/admin";
import { getRoleLabel } from "@/utils/display-labels";
import { EMPTY_PLACEHOLDER, formatDateTime } from "@/utils/format";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { isAdminRole } from "@/utils/ops/roles";
import { logger } from "@/utils/sys/logger";
import { showSuccessToast } from "@/utils/ui/message-guard";
import { UserChangePasswordModal } from "./UserChangePasswordModal";
import { UserEditModal } from "./UserEditModal";
import { UserResetPasswordModal } from "./UserResetPasswordModal";

function roleBadgeVariant(role: string): "danger" | "xblue" | "neutral" {
  if (role === "R_ADMIN") return "danger";
  if (role === "R_FINANCE") return "xblue";
  return "neutral";
}

export interface UserDetailDrawerProps {
  open: boolean;
  adminId: string | null;
  initialAdmin: AdminUser | null;
  onClose: () => void;
  onChanged: () => void;
  onDeleted: () => void;
}

export function UserDetailDrawer({
  open,
  adminId,
  initialAdmin,
  onClose,
  onChanged,
  onDeleted,
}: UserDetailDrawerProps) {
  const { t } = useT();
  const currentUserId = useAuthStore((s) => String(s.info.id ?? ""));
  const currentUserRole = useAuthStore((s) => s.info.role);
  const isCurrentSuperAdmin = isAdminRole(currentUserRole);

  const [user, setUser] = useState<AdminUser | null>(null);
  const [loading, setLoading] = useState(false);
  const [statusLoading, setStatusLoading] = useState(false);
  const [mfaLoading, setMfaLoading] = useState(false);
  const [deleteLoading, setDeleteLoading] = useState(false);

  const [editOpen, setEditOpen] = useState(false);
  const [resetPwOpen, setResetPwOpen] = useState(false);
  const [changeSelfPwOpen, setChangeSelfPwOpen] = useState(false);
  const [pendingStatus, setPendingStatus] = useState<boolean | null>(null);
  const [confirmMfaOpen, setConfirmMfaOpen] = useState(false);
  const [confirmDeleteOpen, setConfirmDeleteOpen] = useState(false);

  const loadUser = useCallback(async (id: string) => {
    setLoading(true);
    try {
      const detail = await fetchAdminById(id);
      setUser(detail);
    } catch (error) {
      logger.error("Failed to load admin detail:", error);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (!open) {
      setEditOpen(false);
      setResetPwOpen(false);
      setChangeSelfPwOpen(false);
      setPendingStatus(null);
      setConfirmMfaOpen(false);
      setConfirmDeleteOpen(false);
      return;
    }
    if (initialAdmin && initialAdmin.id === adminId) {
      setUser(initialAdmin);
    }
    if (adminId) {
      void loadUser(adminId);
    }
  }, [open, adminId, initialAdmin, loadUser]);

  const isSuperAdminTarget = user?.role === "R_ADMIN";
  const isSelf = Boolean(user?.id) && user?.id === currentUserId;

  const handleConfirmStatusChange = async () => {
    if (!user || pendingStatus === null || isSuperAdminTarget || isSelf || statusLoading) return;
    const nextActive = pendingStatus;
    setStatusLoading(true);
    try {
      await setAdminStatus(user.id, { is_active: nextActive });
      setUser((prev) => (prev ? { ...prev, is_active: nextActive } : prev));
      setPendingStatus(null);
      showSuccessToast(
        nextActive
          ? t("common.feedback.enabled")
          : t("common.feedback.disabled"),
      );
      onChanged();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to change admin status:", error);
      }
    } finally {
      setStatusLoading(false);
    }
  };

  const handleConfirmResetMfa = async () => {
    if (!user || isSuperAdminTarget || !user.mfa_enabled || mfaLoading) return;
    setMfaLoading(true);
    try {
      await resetAdminMfa(user.id);
      showSuccessToast(t("common.feedback.mfaReset"));
      setConfirmMfaOpen(false);
      await loadUser(user.id);
      onChanged();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to reset MFA:", error);
      }
    } finally {
      setMfaLoading(false);
    }
  };

  const handleConfirmDelete = async () => {
    if (!user || isSuperAdminTarget || isSelf || deleteLoading) return;
    setDeleteLoading(true);
    try {
      await deleteAdmin(user.id);
      showSuccessToast(t("common.feedback.deleteSuccess"));
      setConfirmDeleteOpen(false);
      onClose();
      onDeleted();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to delete user:", error);
      }
    } finally {
      setDeleteLoading(false);
    }
  };

  const mfaControlHint = isSuperAdminTarget
    ? t("userManagement.detail.controls.mfaProtectedHint")
    : !user?.mfa_enabled
      ? t("userManagement.detail.controls.mfaUnboundHint")
      : "";

  return (
    <>
      <Drawer
        open={open}
        onClose={onClose}
        size="md"
        testId="user-detail-drawer"
        title={
          <span className="inline-flex items-center gap-2 min-w-0">
            <span className="truncate">
              {user?.display_name ||
                user?.username ||
                t("userManagement.detail.userTitle")}
            </span>
            {user && (
              <StatusBadge
                status={user.is_active ? "ACTIVE" : "DISABLED"}
                label={
                  user.is_active
                    ? t("userManagement.status.active")
                    : t("userManagement.status.inactive")
                }
              />
            )}
          </span>
        }
        subtitle={user?.email || user?.username || undefined}
        footer={
          <div className="flex items-center justify-end gap-2 w-full">
            <Button type="button" variant="outline" onClick={onClose}>
              {t("common.actions.close")}
            </Button>
            <Button
              type="button"
              variant="primary"
              disabled={!user}
              onClick={() => setEditOpen(true)}
              data-testid="user-detail-edit-btn"
            >
              <Pencil className="h-3.5 w-3.5" />
              {t("userManagement.detail.editAction")}
            </Button>
          </div>
        }
      >
        {loading && !user ? (
          <div className="flex items-center justify-center py-12 text-xs text-muted-foreground gap-2">
            <Loader2 className="h-4 w-4 animate-spin text-primary" />
            <span>{t("layout.loading")}</span>
          </div>
        ) : user ? (
          <div className="space-y-5">
            <DetailSection title={t("userManagement.detail.basicInfo")}>
              <DetailKeyValueGrid
                items={[
                  {
                    key: "id",
                    label: t("userManagement.detail.labels.id"),
                    span: 2,
                    value: <CopyableText value={user.id} />,
                  },
                  {
                    key: "username",
                    label: t("userManagement.detail.labels.username"),
                    value: <CopyableText value={user.username} />,
                  },
                  {
                    key: "displayName",
                    label: t("userManagement.detail.labels.displayName"),
                    valueClassName: "font-medium",
                    value: user.display_name || EMPTY_PLACEHOLDER,
                  },
                  {
                    key: "email",
                    label: t("userManagement.detail.labels.email"),
                    span: 2,
                    valueClassName: "break-all",
                    value: user.email || EMPTY_PLACEHOLDER,
                  },
                  {
                    key: "role",
                    label: t("userManagement.detail.labels.role"),
                    value: (
                      <Badge variant={roleBadgeVariant(user.role)}>
                        {getRoleLabel(user.role)}
                      </Badge>
                    ),
                  },
                  {
                    key: "status",
                    label: t("userManagement.detail.labels.status"),
                    value: (
                      <StatusBadge
                        status={user.is_active ? "ACTIVE" : "DISABLED"}
                        label={
                          user.is_active
                            ? t("userManagement.status.active")
                            : t("userManagement.status.inactive")
                        }
                      />
                    ),
                  },
                  {
                    key: "mfaStatus",
                    label: t("userManagement.detail.labels.mfaStatus"),
                    value: (
                      <Badge variant={user.mfa_enabled ? "success" : "neutral"}>
                        {user.mfa_enabled
                          ? t("userManagement.status.mfaBound")
                          : t("userManagement.status.mfaUnbound")}
                      </Badge>
                    ),
                  },
                  {
                    key: "mfaRequired",
                    label: t("userManagement.detail.labels.mfaRequired"),
                    value: (
                      <Badge
                        variant={user.mfa_required ? "warning" : "neutral"}
                      >
                        {user.mfa_required
                          ? t("userManagement.status.policyOn")
                          : t("userManagement.status.policyOff")}
                      </Badge>
                    ),
                  },
                  {
                    key: "forcePasswordReset",
                    label: t("userManagement.detail.labels.forcePasswordReset"),
                    value: (
                      <Badge
                        variant={
                          user.force_password_reset ? "warning" : "neutral"
                        }
                      >
                        {user.force_password_reset
                          ? t("userManagement.status.policyOn")
                          : t("userManagement.status.policyOff")}
                      </Badge>
                    ),
                  },
                  {
                    key: "passwordChangedAt",
                    label: t("userManagement.detail.labels.passwordChangedAt"),
                    mono: true,
                    valueClassName: "tabular-nums",
                    value: user.password_changed_at
                      ? formatDateTime(user.password_changed_at)
                      : EMPTY_PLACEHOLDER,
                  },
                  {
                    key: "lastLogin",
                    label: t("userManagement.detail.labels.lastLogin"),
                    mono: true,
                    valueClassName: "tabular-nums",
                    value: user.last_login_at
                      ? formatDateTime(user.last_login_at)
                      : EMPTY_PLACEHOLDER,
                  },
                  {
                    key: "createdAt",
                    label: t("common.fields.createdAt"),
                    mono: true,
                    valueClassName: "tabular-nums",
                    value: formatDateTime(user.created_at),
                  },
                  {
                    key: "updatedAt",
                    label: t("common.fields.updatedAt"),
                    span: 2,
                    mono: true,
                    valueClassName: "tabular-nums",
                    value: formatDateTime(user.updated_at),
                  },
                ]}
              />
            </DetailSection>

            <DetailSection
              title={t("userManagement.detail.securitySection")}
              divider
            >
              <DetailActionList
                items={[
                  {
                    key: "status",
                    title: t("userManagement.detail.controls.statusTitle"),
                    description:
                      isSuperAdminTarget || isSelf
                        ? t("userManagement.detail.controls.statusProtectedHint")
                        : undefined,
                    control: (
                      <Switch
                        checked={user.is_active}
                        disabled={isSuperAdminTarget || isSelf || statusLoading}
                        onCheckedChange={(checked) => setPendingStatus(checked)}
                        aria-label={t(
                          "userManagement.detail.controls.statusTitle",
                        )}
                      />
                    ),
                  },
                  {
                    key: "password",
                    title: t("userManagement.detail.controls.passwordTitle"),
                    description:
                      isSuperAdminTarget && !(isCurrentSuperAdmin && isSelf)
                        ? t(
                            "userManagement.detail.controls.passwordProtectedHint",
                          )
                        : undefined,
                    control:
                      isSuperAdminTarget && isCurrentSuperAdmin && isSelf ? (
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          onClick={() => setChangeSelfPwOpen(true)}
                        >
                          <KeyRound className="h-3.5 w-3.5" />
                          {t("accountSecurity.password.title")}
                        </Button>
                      ) : (
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          disabled={isSuperAdminTarget}
                          onClick={() => setResetPwOpen(true)}
                        >
                          <KeyRound className="h-3.5 w-3.5" />
                          {t("userManagement.detail.resetPassword")}
                        </Button>
                      ),
                  },
                  {
                    key: "mfa",
                    title: t("userManagement.detail.controls.mfaTitle"),
                    description: mfaControlHint || undefined,
                    control: (
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        loading={mfaLoading}
                        disabled={isSuperAdminTarget || !user.mfa_enabled}
                        onClick={() => setConfirmMfaOpen(true)}
                      >
                        <ShieldOff className="h-3.5 w-3.5" />
                        {t("userManagement.detail.resetMfa")}
                      </Button>
                    ),
                  },
                  !isSuperAdminTarget && !isSelf
                    ? {
                        key: "danger",
                        title: t("userManagement.detail.controls.dangerTitle"),
                        danger: true,
                        control: (
                          <Button
                            type="button"
                            variant="danger"
                            size="sm"
                            loading={deleteLoading}
                            onClick={() => setConfirmDeleteOpen(true)}
                          >
                            <Trash2 className="h-3.5 w-3.5" />
                            {t("userManagement.detail.deleteUser")}
                          </Button>
                        ),
                      }
                    : null,
                ]}
              />
            </DetailSection>
          </div>
        ) : null}
      </Drawer>

      <UserEditModal
        open={editOpen}
        admin={user}
        onClose={() => setEditOpen(false)}
        onSuccess={(updated) => {
          setUser(updated);
          onChanged();
        }}
      />

      <UserResetPasswordModal
        open={resetPwOpen}
        admin={user}
        onClose={() => setResetPwOpen(false)}
        onSuccess={() => {
          if (user) {
            void loadUser(user.id);
          }
          onChanged();
        }}
      />

      <UserChangePasswordModal
        open={changeSelfPwOpen}
        username={user?.username}
        onClose={() => setChangeSelfPwOpen(false)}
        onSuccess={() => {
          if (user) {
            void loadUser(user.id);
          }
          onChanged();
        }}
      />

      <ConfirmDialog
        open={pendingStatus !== null}
        onClose={() => setPendingStatus(null)}
        onConfirm={() => void handleConfirmStatusChange()}
        title={
          pendingStatus
            ? t("common.actions.enable")
            : t("common.actions.disable")
        }
        description={
          pendingStatus
            ? t("userManagement.messages.enableUserConfirm", {
                username: user?.username ?? "",
              })
            : t("userManagement.messages.disableUserConfirm", {
                username: user?.username ?? "",
              })
        }
        confirmLabel={
          pendingStatus
            ? t("common.actions.enable")
            : t("common.actions.disable")
        }
        cancelLabel={t("common.cancel")}
        danger={pendingStatus === false}
        loading={statusLoading}
      />

      <ConfirmDialog
        open={confirmMfaOpen}
        onClose={() => setConfirmMfaOpen(false)}
        onConfirm={() => void handleConfirmResetMfa()}
        title={t("userManagement.messages.resetMfaTitle")}
        description={t("userManagement.messages.resetMfaConfirm", {
          username: user?.username ?? "",
        })}
        confirmLabel={t("common.confirm")}
        cancelLabel={t("common.cancel")}
        danger
        loading={mfaLoading}
      />

      <ConfirmDialog
        open={confirmDeleteOpen}
        onClose={() => setConfirmDeleteOpen(false)}
        onConfirm={() => void handleConfirmDelete()}
        title={t("userManagement.detail.deleteUser")}
        description={t("userManagement.messages.deleteUserConfirm", {
          username: user?.username ?? "",
        })}
        confirmLabel={t("common.confirm")}
        cancelLabel={t("common.cancel")}
        danger
        loading={deleteLoading}
      />
    </>
  );
}
