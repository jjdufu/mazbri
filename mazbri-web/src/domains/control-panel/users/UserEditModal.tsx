import { useEffect, useRef, useState } from "react";
import { updateAdmin } from "@/api/admin";
import { FormField, FormModal, Input, Select, SwitchGrid } from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type {
  AdminRole,
  AdminUser,
  UpdateAdminRequest,
} from "@/types/api/admin";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { logger } from "@/utils/sys/logger";
import { showInfoToast, showSuccessToast } from "@/utils/ui/message-guard";
import {
  canUsePayloadAccessHotzone,
  recordHotzoneClick,
  resolveEditPayloadAccessPatch,
} from "./payload-access-hotzone";

const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

interface EditFormState {
  display_name: string;
  email: string;
  role: AdminRole;
  force_password_reset: boolean;
  mfa_required: boolean;
  payload_access_enabled: boolean | undefined;
}

export interface UserEditModalProps {
  open: boolean;
  admin: AdminUser | null;
  onClose: () => void;
  onSuccess: (updated: AdminUser) => void;
}

export function UserEditModal({
  open,
  admin,
  onClose,
  onSuccess,
}: UserEditModalProps) {
  const { t } = useT();
  const currentUserRole = useAuthStore((s) => s.info.role);
  const [form, setForm] = useState<EditFormState>({
    display_name: "",
    email: "",
    role: "R_VIEWER",
    force_password_reset: false,
    mfa_required: false,
    payload_access_enabled: undefined,
  });
  const [errors, setErrors] = useState<
    Partial<Record<keyof EditFormState, string>>
  >({});
  const [saving, setSaving] = useState(false);
  const [payloadAccessModified, setPayloadAccessModified] = useState(false);
  const hotzoneClicksRef = useRef<number[]>([]);

  const isSuperAdminTarget = admin?.role === "R_ADMIN";

  useEffect(() => {
    if (open && admin) {
      setForm({
        display_name: admin.display_name ?? "",
        email: admin.email ?? "",
        role: admin.role,
        force_password_reset: admin.force_password_reset,
        mfa_required: admin.mfa_required,
        payload_access_enabled: admin.payload_access_enabled,
      });
      setErrors({});
      setPayloadAccessModified(false);
      hotzoneClicksRef.current = [];
    }
  }, [open, admin]);

  const handleSecretHotzoneClick = () => {
    if (
      !admin ||
      !canUsePayloadAccessHotzone({
        currentUserRole,
        targetRole: admin.role,
        mfaRequired: form.mfa_required,
      })
    ) {
      return;
    }
    const { triggered, nextTimestamps } = recordHotzoneClick(
      hotzoneClicksRef.current,
      Date.now(),
    );
    hotzoneClicksRef.current = nextTimestamps;
    if (!triggered) return;
    const nextEnabled = !Boolean(form.payload_access_enabled);
    setPayloadAccessModified(true);
    setForm((prev) => ({ ...prev, payload_access_enabled: nextEnabled }));
    showInfoToast(
      t(
        nextEnabled
          ? "userManagement.payloadAccess.enabled"
          : "userManagement.payloadAccess.disabled",
      ),
    );
  };

  const validate = (): boolean => {
    const nextErrors: Partial<Record<keyof EditFormState, string>> = {};
    const displayName = form.display_name.trim();
    if (!displayName) {
      nextErrors.display_name = t(
        "userManagement.detail.validation.displayNameRequired",
      );
    } else if (displayName.length > 100) {
      nextErrors.display_name = t(
        "userManagement.detail.validation.displayNameLength",
      );
    }

    const email = form.email.trim();
    if (email && !EMAIL_RE.test(email)) {
      nextErrors.email = t("userManagement.detail.validation.emailInvalid");
    }

    if (!isSuperAdminTarget && !form.role) {
      nextErrors.role = t("userManagement.detail.validation.roleRequired");
    }

    setErrors(nextErrors);
    return Object.keys(nextErrors).length === 0;
  };

  const handleSubmit = async () => {
    if (!admin || saving || !validate()) return;
    const payload: UpdateAdminRequest = {
      display_name: form.display_name.trim(),
      email: form.email.trim() || undefined,
    };
    if (!isSuperAdminTarget) {
      payload.role = form.role;
      payload.mfa_required = form.mfa_required;
      payload.force_password_reset = form.force_password_reset;
      const payloadAccessPatch = resolveEditPayloadAccessPatch({
        currentUserRole,
        isSuperAdminTarget,
        initialPayloadAccess: admin.payload_access_enabled,
        currentPayloadAccess: form.payload_access_enabled,
        mfaRequired: form.mfa_required,
        modified: payloadAccessModified,
      });
      if (payloadAccessPatch !== undefined) {
        payload.payload_access_enabled = payloadAccessPatch;
      }
    }

    setSaving(true);
    try {
      const updated = await updateAdmin(admin.id, payload);
      showSuccessToast(t("common.feedback.saveSuccess"));
      onClose();
      onSuccess(updated);
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to update admin:", error);
      }
    } finally {
      setSaving(false);
    }
  };

  return (
    <FormModal
      open={open}
      onClose={onClose}
      onSubmit={handleSubmit}
      title={
        isSuperAdminTarget
          ? t("userManagement.detail.editTitle")
          : t("userManagement.detail.editUserTitle")
      }
      size="sm"
      submitLabel={t("common.actions.save")}
      cancelLabel={t("common.cancel")}
      submitting={saving}
      extraFooter={
        <div
          onClick={handleSecretHotzoneClick}
          className="mr-auto h-7 w-12 cursor-default select-none"
        />
      }
      testId="user-edit-modal"
    >
      <FormField
        label={t("userManagement.detail.labels.displayName")}
        htmlFor="edit-user-display-name"
        required
        error={errors.display_name}
      >
        <Input
          id="edit-user-display-name"
          value={form.display_name}
          onChange={(e) => {
            setForm((prev) => ({ ...prev, display_name: e.target.value }));
            setErrors((prev) => ({ ...prev, display_name: undefined }));
          }}
          placeholder="Alice Wang"
        />
      </FormField>

      <FormField
        label={t("userManagement.detail.labels.email")}
        htmlFor="edit-user-email"
        error={errors.email}
      >
        <Input
          id="edit-user-email"
          type="email"
          value={form.email}
          onChange={(e) => {
            setForm((prev) => ({ ...prev, email: e.target.value }));
            setErrors((prev) => ({ ...prev, email: undefined }));
          }}
          placeholder="alice@example.com"
        />
      </FormField>

      {!isSuperAdminTarget && (
        <>
          <FormField
            label={t("userManagement.detail.labels.role")}
            htmlFor="edit-user-role"
            required
            error={errors.role}
          >
            <Select
              id="edit-user-role"
              value={form.role}
              onChange={(e) => {
                setForm((prev) => ({
                  ...prev,
                  role: e.target.value as AdminRole,
                }));
                setErrors((prev) => ({ ...prev, role: undefined }));
              }}
              className="w-full"
              options={[
                {
                  value: "R_FINANCE",
                  label: t("userManagement.roles.financeWithScope"),
                  text: t("userManagement.roles.financeWithScope"),
                },
                {
                  value: "R_VIEWER",
                  label: t("userManagement.roles.viewerWithScope"),
                  text: t("userManagement.roles.viewerWithScope"),
                },
              ]}
            />
          </FormField>

          <SwitchGrid
            columns={2}
            className="pt-0.5"
            items={[
              {
                key: "forceReset",
                id: "edit-user-force-reset",
                label: t("userManagement.detail.labels.forcePasswordReset"),
                checked: form.force_password_reset,
                onCheckedChange: (checked) =>
                  setForm((prev) => ({
                    ...prev,
                    force_password_reset: checked,
                  })),
              },
              {
                key: "mfaRequired",
                id: "edit-user-mfa-required",
                label: t("userManagement.detail.labels.mfaRequired"),
                checked: form.mfa_required,
                onCheckedChange: (checked) => {
                  if (!checked) {
                    hotzoneClicksRef.current = [];
                  }
                  setForm((prev) => ({
                    ...prev,
                    mfa_required: checked,
                    payload_access_enabled: checked
                      ? prev.payload_access_enabled
                      : prev.payload_access_enabled === undefined
                        ? undefined
                        : false,
                  }));
                },
              },
            ]}
          />
        </>
      )}
    </FormModal>
  );
}
