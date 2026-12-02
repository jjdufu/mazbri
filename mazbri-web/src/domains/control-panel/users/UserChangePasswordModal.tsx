import { useCallback, useEffect, useState } from "react";
import { changePassword } from "@/api/auth";
import { fetchPasswordPolicy } from "@/api/settings";
import { FormField, FormModal, PasswordInput } from "@/components/ui";
import { useT } from "@/locales";
import type { PasswordPolicy } from "@/types/api";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  resolvePasswordPolicyPayload,
  validatePasswordAgainstPolicy,
} from "@/utils/password";
import { logger } from "@/utils/sys/logger";
import { showWarningToast } from "@/utils/ui/message-guard";

export interface UserChangePasswordModalProps {
  open: boolean;
  username?: string;
  onClose: () => void;
  onSuccess?: () => void;
}

export function UserChangePasswordModal({
  open,
  username,
  onClose,
  onSuccess,
}: UserChangePasswordModalProps) {
  const { t } = useT();
  const [currentPassword, setCurrentPassword] = useState("");
  const [newPassword, setNewPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [error, setError] = useState<string | undefined>(undefined);
  const [passwordPolicy, setPasswordPolicy] = useState<PasswordPolicy | null>(
    null,
  );
  const [submitting, setSubmitting] = useState(false);

  const loadPolicy = useCallback(async () => {
    try {
      const response = await fetchPasswordPolicy();
      setPasswordPolicy(resolvePasswordPolicyPayload(response));
    } catch {
      // ignore optional policy fetch errors
    }
  }, []);

  useEffect(() => {
    if (open) {
      setCurrentPassword("");
      setNewPassword("");
      setConfirmPassword("");
      setError(undefined);
      void loadPolicy();
    }
  }, [open, loadPolicy]);

  const handleSubmit = async () => {
    if (submitting) return;
    if (!currentPassword.trim()) {
      showWarningToast(t("accountSecurity.password.currentRequired"));
      return;
    }
    if (!newPassword.trim()) {
      showWarningToast(t("accountSecurity.password.newRequired"));
      return;
    }
    if (!confirmPassword.trim()) {
      showWarningToast(t("accountSecurity.password.confirmRequired"));
      return;
    }
    if (confirmPassword !== newPassword) {
      setError(t("accountSecurity.password.mismatch"));
      return;
    }
    const policyError = validatePasswordAgainstPolicy(
      newPassword,
      passwordPolicy,
      (key, params) => t(key, params),
    );
    if (policyError) {
      setError(policyError);
      return;
    }

    setSubmitting(true);
    try {
      await changePassword({
        current_password: currentPassword,
        new_password: newPassword,
        confirm_password: confirmPassword,
      });
      onClose();
      onSuccess?.();
    } catch (err) {
      if (!isMfaStepUpCancelled(err)) {
        logger.error("Failed to change password:", err);
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <FormModal
      open={open}
      onClose={onClose}
      onSubmit={handleSubmit}
      title={t("accountSecurity.password.title")}
      subtitle={username}
      size="sm"
      submitLabel={t("common.confirm")}
      cancelLabel={t("common.cancel")}
      submitting={submitting}
      testId="user-change-password-modal"
    >
      <FormField
        label={t("accountSecurity.password.current")}
        htmlFor="self-change-current-password"
        required
      >
        <PasswordInput
          id="self-change-current-password"
          value={currentPassword}
          autoComplete="current-password"
          onChange={(e) => {
            setCurrentPassword(e.target.value);
            if (error) setError(undefined);
          }}
        />
      </FormField>

      <FormField
        label={t("accountSecurity.password.new")}
        htmlFor="self-change-new-password"
        required
        error={error}
      >
        <PasswordInput
          id="self-change-new-password"
          value={newPassword}
          autoComplete="new-password"
          onChange={(e) => {
            setNewPassword(e.target.value);
            if (error) setError(undefined);
          }}
        />
      </FormField>

      <FormField
        label={t("accountSecurity.password.confirm")}
        htmlFor="self-change-confirm-password"
        required
      >
        <PasswordInput
          id="self-change-confirm-password"
          value={confirmPassword}
          autoComplete="new-password"
          onChange={(e) => {
            setConfirmPassword(e.target.value);
            if (error) setError(undefined);
          }}
        />
      </FormField>
    </FormModal>
  );
}
