import { useCallback, useEffect, useRef, useState } from "react";
import { Copy, RefreshCw } from "lucide-react";
import { createAdmin } from "@/api/admin";
import { fetchPasswordPolicy } from "@/api/settings";
import {
  FormField,
  FormModal,
  IconButton,
  SwitchGrid,
  Input,
  PasswordInput,
  Select,
  Tooltip,
  InfoHint,
} from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import type { AdminRole } from "@/types/api/admin";
import type { PasswordPolicy } from "@/types/api/settings";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  generatePasswordFromPolicy,
  generatePasswordWithFetch,
  resolvePasswordPolicyPayload,
  validatePasswordAgainstPolicy,
} from "@/utils/password";
import { logger } from "@/utils/sys/logger";
import { copyWithFeedback } from "@/utils/ui/copy-feedback";
import { showInfoToast, showSuccessToast } from "@/utils/ui/message-guard";
import {
  canUsePayloadAccessHotzone,
  recordHotzoneClick,
} from "./payload-access-hotzone";

const USERNAME_RE = /^[a-zA-Z][a-zA-Z0-9_-]*$/;
const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

interface CreateFormState {
  username: string;
  display_name: string;
  email: string;
  password: string;
  role: AdminRole;
  force_password_reset: boolean;
  mfa_required: boolean;
  payload_access_enabled: boolean;
}

const INITIAL_FORM: CreateFormState = {
  username: "",
  display_name: "",
  email: "",
  password: "",
  role: "R_VIEWER",
  force_password_reset: true,
  mfa_required: false,
  payload_access_enabled: false,
};

export interface UserCreateModalProps {
  open: boolean;
  onClose: () => void;
  onSuccess: () => void;
}

export function UserCreateModal({
  open,
  onClose,
  onSuccess,
}: UserCreateModalProps) {
  const { t } = useT();
  const currentUserRole = useAuthStore((s) => s.info.role);
  const [form, setForm] = useState<CreateFormState>(INITIAL_FORM);
  const [errors, setErrors] = useState<
    Partial<Record<keyof CreateFormState, string>>
  >({});
  const [passwordPolicy, setPasswordPolicy] = useState<PasswordPolicy | null>(
    null,
  );
  const [submitting, setSubmitting] = useState(false);
  const hotzoneClicksRef = useRef<number[]>([]);

  const loadPolicyAndGenerate = useCallback(async () => {
    try {
      const response = await fetchPasswordPolicy();
      const policy = resolvePasswordPolicyPayload(response);
      setPasswordPolicy(policy);
      const generated = policy
        ? generatePasswordFromPolicy(policy)
        : await generatePasswordWithFetch();
      setForm((prev) => ({ ...prev, password: generated }));
    } catch {
      const generated = await generatePasswordWithFetch();
      setForm((prev) => ({ ...prev, password: generated }));
    }
  }, []);

  useEffect(() => {
    if (open) {
      setForm(INITIAL_FORM);
      setErrors({});
      hotzoneClicksRef.current = [];
      void loadPolicyAndGenerate();
    }
  }, [open, loadPolicyAndGenerate]);

  const handleSecretHotzoneClick = () => {
    if (
      !canUsePayloadAccessHotzone({
        currentUserRole,
        targetRole: form.role,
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
    const nextEnabled = !form.payload_access_enabled;
    setForm((prev) => ({ ...prev, payload_access_enabled: nextEnabled }));
    showInfoToast(
      t(
        nextEnabled
          ? "userManagement.payloadAccess.enabled"
          : "userManagement.payloadAccess.disabled",
      ),
    );
  };

  const handleRegenerate = async () => {
    const next = passwordPolicy
      ? generatePasswordFromPolicy(passwordPolicy)
      : await generatePasswordWithFetch();
    setForm((prev) => ({ ...prev, password: next }));
    setErrors((prev) => ({ ...prev, password: undefined }));
  };

  const validate = (): boolean => {
    const nextErrors: Partial<Record<keyof CreateFormState, string>> = {};
    const username = form.username.trim();
    if (!username) {
      nextErrors.username = t(
        "userManagement.createDialog.validation.usernameRequired",
      );
    } else if (username.length < 3 || username.length > 50) {
      nextErrors.username = t(
        "userManagement.createDialog.validation.usernameLength",
      );
    } else if (!USERNAME_RE.test(username)) {
      nextErrors.username = t(
        "userManagement.createDialog.validation.usernamePattern",
      );
    }

    const displayName = form.display_name.trim();
    if (!displayName) {
      nextErrors.display_name = t(
        "userManagement.createDialog.validation.displayNameRequired",
      );
    } else if (displayName.length > 100) {
      nextErrors.display_name = t(
        "userManagement.createDialog.validation.displayNameLength",
      );
    }

    const email = form.email.trim();
    if (!email) {
      nextErrors.email = t(
        "userManagement.createDialog.validation.emailRequired",
      );
    } else if (!EMAIL_RE.test(email)) {
      nextErrors.email = t(
        "userManagement.createDialog.validation.emailInvalid",
      );
    }

    if (!form.password) {
      nextErrors.password = t(
        "userManagement.createDialog.validation.passwordRequired",
      );
    } else {
      const pwErr = validatePasswordAgainstPolicy(
        form.password,
        passwordPolicy,
        (key, params) => t(key, params),
      );
      if (pwErr) {
        nextErrors.password = pwErr;
      }
    }

    if (!form.role) {
      nextErrors.role = t(
        "userManagement.createDialog.validation.roleRequired",
      );
    }

    setErrors(nextErrors);
    return Object.keys(nextErrors).length === 0;
  };

  const handleSubmit = async () => {
    if (submitting || !validate()) return;
    setSubmitting(true);
    try {
      await createAdmin(
        {
          username: form.username.trim(),
          display_name: form.display_name.trim(),
          email: form.email.trim(),
          password: form.password,
          role: form.role,
          force_password_reset: form.force_password_reset,
          mfa_required: form.mfa_required,
          ...(canUsePayloadAccessHotzone({
            currentUserRole,
            targetRole: form.role,
            mfaRequired: form.mfa_required,
          }) && form.payload_access_enabled
            ? { payload_access_enabled: true }
            : {}),
        },
        { showSuccessMessage: false },
      );
      showSuccessToast(t("userManagement.createDialog.messages.createSuccess"));
      onClose();
      onSuccess();
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to create user:", error);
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
      title={
        <>
          <span>{t("userManagement.createDialog.title")}</span>
          <InfoHint content={t("common.mfaDialog.title")} />
        </>
      }
      size="md"
      submitLabel={t("common.confirm")}
      cancelLabel={t("common.cancel")}
      submitting={submitting}
      extraFooter={
        <div
          onClick={handleSecretHotzoneClick}
          className="mr-auto h-7 w-12 cursor-default select-none"
        />
      }
      testId="user-create-modal"
    >
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
        <FormField
          label={t("userManagement.createDialog.fields.username")}
          htmlFor="create-user-username"
          required
          error={errors.username}
        >
          <Input
            id="create-user-username"
            value={form.username}
            onChange={(e) => {
              setForm((prev) => ({ ...prev, username: e.target.value }));
              setErrors((prev) => ({ ...prev, username: undefined }));
            }}
            placeholder="ops_alice"
            autoComplete="off"
          />
        </FormField>

        <FormField
          label={t("userManagement.createDialog.fields.displayName")}
          htmlFor="create-user-display-name"
          required
          error={errors.display_name}
        >
          <Input
            id="create-user-display-name"
            value={form.display_name}
            onChange={(e) => {
              setForm((prev) => ({ ...prev, display_name: e.target.value }));
              setErrors((prev) => ({ ...prev, display_name: undefined }));
            }}
            placeholder="Alice Wang"
          />
        </FormField>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
        <FormField
          label={t("userManagement.createDialog.fields.email")}
          htmlFor="create-user-email"
          required
          error={errors.email}
        >
          <Input
            id="create-user-email"
            type="email"
            value={form.email}
            onChange={(e) => {
              setForm((prev) => ({ ...prev, email: e.target.value }));
              setErrors((prev) => ({ ...prev, email: undefined }));
            }}
            placeholder="alice@example.com"
          />
        </FormField>

        <FormField
          label={t("userManagement.createDialog.fields.role")}
          htmlFor="create-user-role"
          required
          error={errors.role}
        >
          <Select
            id="create-user-role"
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
      </div>

      <FormField
        label={t("userManagement.createDialog.fields.password")}
        htmlFor="create-user-password"
        required
        error={errors.password}
        action={
          <>
            <Tooltip
              content={t(
                "userManagement.createDialog.actions.regeneratePassword",
              )}
            >
              <IconButton
                size="sm"
                aria-label={t(
                  "userManagement.createDialog.actions.regeneratePassword",
                )}
                onClick={() => void handleRegenerate()}
              >
                <RefreshCw className="h-3.5 w-3.5" />
              </IconButton>
            </Tooltip>
            <Tooltip
              content={t("userManagement.createDialog.actions.copyPassword")}
            >
              <IconButton
                size="sm"
                disabled={!form.password}
                aria-label={t("userManagement.createDialog.actions.copyPassword")}
                onClick={() => {
                  if (form.password) void copyWithFeedback(form.password);
                }}
              >
                <Copy className="h-3.5 w-3.5" />
              </IconButton>
            </Tooltip>
          </>
        }
      >
        <PasswordInput
          id="create-user-password"
          value={form.password}
          onChange={(e) => {
            setForm((prev) => ({ ...prev, password: e.target.value }));
            setErrors((prev) => ({ ...prev, password: undefined }));
          }}
          autoComplete="new-password"
        />
      </FormField>

      <SwitchGrid
        columns={2}
        className="pt-0.5"
        items={[
          {
            key: "firstLogin",
            id: "create-user-force-reset",
            label: t("userManagement.createDialog.fields.firstLogin"),
            checked: form.force_password_reset,
            onCheckedChange: (checked) =>
              setForm((prev) => ({ ...prev, force_password_reset: checked })),
          },
          {
            key: "mfaRequired",
            id: "create-user-mfa-required",
            label: t("userManagement.createDialog.fields.mfaRequired"),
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
                  : false,
              }));
            },
          },
        ]}
      />

    </FormModal>
  );
}
