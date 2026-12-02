import React, { useCallback, useEffect, useImperativeHandle, useMemo, useState } from "react";
import { Loader2, ShieldCheck } from "lucide-react";
import {
  fetchPasswordPolicy,
  updatePasswordPolicy,
  type UpdatePasswordPolicyRequest,
} from "@/api/audit";
import {
  InfoHint,
  NumberInput,
  SettingRow,
  SettingsSectionCard,
  Switch,
} from "@/components/ui";
import { useT } from "@/locales";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  DEFAULT_SPECIAL_CHARS,
  resolvePasswordPolicyPayload,
} from "@/utils/password";
import { logger } from "@/utils/sys/logger";
import { showSuccessToast } from "@/utils/ui/message-guard";

interface PasswordPolicyFormState {
  min_length: number;
  max_length: number;
  require_uppercase: boolean;
  require_lowercase: boolean;
  require_digit: boolean;
  require_special_char: boolean;
  max_age_days: number;
  warning_days: number;
  prevent_reuse_count: number;
  max_login_attempts: number;
  lockout_duration_minutes: number;
}

const DEFAULT_POLICY: PasswordPolicyFormState = {
  min_length: 8,
  max_length: 128,
  require_uppercase: true,
  require_lowercase: true,
  require_digit: true,
  require_special_char: false,
  max_age_days: 90,
  warning_days: 7,
  prevent_reuse_count: 5,
  max_login_attempts: 5,
  lockout_duration_minutes: 30,
};

export interface SecurityPolicyTabHandle {
  saveDirty: () => Promise<boolean>;
  resetDirty: () => void;
}

export interface SecurityPolicyTabProps {
  onDirtyChange: (dirty: boolean) => void;
  onSavingChange?: (saving: boolean) => void;
  actionRef?: React.Ref<SecurityPolicyTabHandle>;
}

export function SecurityPolicyTab({
  onDirtyChange,
  onSavingChange,
  actionRef,
}: SecurityPolicyTabProps) {
  const { t } = useT();
  const [loading, setLoading] = useState(false);

  const [policyForm, setPolicyForm] =
    useState<PasswordPolicyFormState>(DEFAULT_POLICY);
  const [policyBaseline, setPolicyBaseline] =
    useState<PasswordPolicyFormState | null>(null);
  const [savingPolicy, setSavingPolicy] = useState(false);

  const loadPolicy = useCallback(async () => {
    setLoading(true);
    try {
      const policyRes = await fetchPasswordPolicy();
      const policy = resolvePasswordPolicyPayload(policyRes);
      if (policy) {
        const nextPolicy: PasswordPolicyFormState = {
          min_length: policy.min_length,
          max_length: policy.max_length,
          require_uppercase: policy.require_uppercase,
          require_lowercase: policy.require_lowercase,
          require_digit: policy.require_digit,
          require_special_char: policy.require_special_char,
          max_age_days: policy.max_age_days,
          warning_days: policy.warning_days,
          prevent_reuse_count: policy.prevent_reuse_count,
          max_login_attempts: policy.max_login_attempts,
          lockout_duration_minutes: policy.lockout_duration_minutes,
        };
        setPolicyForm(nextPolicy);
        setPolicyBaseline(nextPolicy);
      }
    } catch (error) {
      logger.error("Failed to load platform security policy:", error);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void loadPolicy();
  }, [loadPolicy]);

  const isPolicyDirty = useMemo(
    () =>
      policyBaseline !== null &&
      JSON.stringify(policyForm) !== JSON.stringify(policyBaseline),
    [policyForm, policyBaseline],
  );

  useEffect(() => {
    onDirtyChange(isPolicyDirty);
    return () => onDirtyChange(false);
  }, [isPolicyDirty, onDirtyChange]);

  useEffect(() => {
    onSavingChange?.(savingPolicy);
  }, [savingPolicy, onSavingChange]);

  const handleSavePasswordPolicy = useCallback(async (): Promise<boolean> => {
    if (savingPolicy) return false;
    setSavingPolicy(true);
    try {
      const payload: UpdatePasswordPolicyRequest = {
        min_length: policyForm.min_length,
        max_length: policyForm.max_length,
        require_uppercase: policyForm.require_uppercase,
        require_lowercase: policyForm.require_lowercase,
        require_digit: policyForm.require_digit,
        require_special_char: policyForm.require_special_char,
        max_age_days: policyForm.max_age_days,
        warning_days: policyForm.warning_days,
        prevent_reuse_count: policyForm.prevent_reuse_count,
        max_login_attempts: policyForm.max_login_attempts,
        lockout_duration_minutes: policyForm.lockout_duration_minutes,
      };
      await updatePasswordPolicy(payload);
      const nextBaseline = { ...policyForm };
      setPolicyForm(nextBaseline);
      setPolicyBaseline(nextBaseline);
      showSuccessToast(t("securityPolicy.messages.savedSuccess"));
      return true;
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to save password policy:", error);
      }
      return false;
    } finally {
      setSavingPolicy(false);
    }
  }, [policyForm, savingPolicy, t]);

  const handleSaveDirty = useCallback(async (): Promise<boolean> => {
    if (!isPolicyDirty) return true;
    return handleSavePasswordPolicy();
  }, [isPolicyDirty, handleSavePasswordPolicy]);

  const handleResetDirty = useCallback(() => {
    if (policyBaseline) {
      setPolicyForm(policyBaseline);
    }
  }, [policyBaseline]);

  useImperativeHandle(
    actionRef,
    () => ({
      saveDirty: handleSaveDirty,
      resetDirty: handleResetDirty,
    }),
    [handleSaveDirty, handleResetDirty],
  );

  if (loading && !policyBaseline) {
    return (
      <div className="flex items-center justify-center py-16 text-xs text-muted-foreground gap-2">
        <Loader2 className="h-4 w-4 animate-spin text-primary" />
        <span>{t("layout.loading")}</span>
      </div>
    );
  }

  return (
    <section data-testid="security-policy-tab">
      <SettingsSectionCard
        testId="security-policy-card"
        title={t("systemSettings.tabs.security")}
        icon={<ShieldCheck className="h-4 w-4" />}
        info={t("securityPolicy.hints.cardOverview")}
      >
        <div className="grid grid-cols-1 md:grid-cols-2 gap-x-10 gap-y-3">
          <div className="space-y-3">
            <SettingRow
              label={t("securityPolicy.fields.minLength")}
              layout="inline"
            >
              <NumberInput
                value={policyForm.min_length}
                min={6}
                max={32}
                onChange={(next) =>
                  setPolicyForm((prev) => ({ ...prev, min_length: next }))
                }
                aria-label={t("securityPolicy.fields.minLength")}
                className="w-36"
              />
            </SettingRow>

            <SettingRow
              label={t("securityPolicy.fields.maxLength")}
              layout="inline"
            >
              <NumberInput
                value={policyForm.max_length}
                min={32}
                max={256}
                onChange={(next) =>
                  setPolicyForm((prev) => ({ ...prev, max_length: next }))
                }
                aria-label={t("securityPolicy.fields.maxLength")}
                className="w-36"
              />
            </SettingRow>

            <SettingRow
              label={t("securityPolicy.fields.passwordValidity")}
              hint={t("securityPolicy.hints.expiration")}
              layout="inline"
            >
              <NumberInput
                value={policyForm.max_age_days}
                min={0}
                max={365}
                onChange={(next) =>
                  setPolicyForm((prev) => ({ ...prev, max_age_days: next }))
                }
                aria-label={t("securityPolicy.fields.passwordValidity")}
                className="w-36"
              />
            </SettingRow>

            <SettingRow
              label={t("securityPolicy.fields.expirationWarning")}
              dimmed={policyForm.max_age_days === 0}
              layout="inline"
            >
              <NumberInput
                value={policyForm.warning_days}
                min={0}
                max={30}
                disabled={policyForm.max_age_days === 0}
                onChange={(next) =>
                  setPolicyForm((prev) => ({ ...prev, warning_days: next }))
                }
                aria-label={t("securityPolicy.fields.expirationWarning")}
                className="w-36"
              />
            </SettingRow>
          </div>

          <div className="space-y-3">
            <SettingRow
              label={t("securityPolicy.fields.historyCheck")}
              layout="inline"
            >
              <NumberInput
                value={policyForm.prevent_reuse_count}
                min={0}
                max={24}
                onChange={(next) =>
                  setPolicyForm((prev) => ({
                    ...prev,
                    prevent_reuse_count: next,
                  }))
                }
                aria-label={t("securityPolicy.fields.historyCheck")}
                className="w-36"
              />
            </SettingRow>

            <SettingRow
              label={t("securityPolicy.fields.lockThreshold")}
              hint={t("securityPolicy.hints.lockThreshold")}
              layout="inline"
            >
              <NumberInput
                value={policyForm.max_login_attempts}
                min={3}
                max={10}
                onChange={(next) =>
                  setPolicyForm((prev) => ({
                    ...prev,
                    max_login_attempts: next,
                  }))
                }
                aria-label={t("securityPolicy.fields.lockThreshold")}
                className="w-36"
              />
            </SettingRow>

            <SettingRow
              label={t("securityPolicy.fields.lockDuration")}
              layout="inline"
            >
              <NumberInput
                value={policyForm.lockout_duration_minutes}
                min={5}
                max={1440}
                onChange={(next) =>
                  setPolicyForm((prev) => ({
                    ...prev,
                    lockout_duration_minutes: next,
                  }))
                }
                aria-label={t("securityPolicy.fields.lockDuration")}
                className="w-36"
              />
            </SettingRow>

            <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 min-h-[32px]">
              <div className="inline-flex items-center gap-2">
                <label
                  htmlFor="policy-require-uppercase"
                  className="text-xs font-medium text-foreground/90 cursor-pointer select-none whitespace-nowrap"
                >
                  {t("securityPolicy.fields.requireUppercase")}
                </label>
                <Switch
                  id="policy-require-uppercase"
                  checked={policyForm.require_uppercase}
                  onCheckedChange={(checked) =>
                    setPolicyForm((prev) => ({
                      ...prev,
                      require_uppercase: checked,
                    }))
                  }
                  aria-label={t("securityPolicy.fields.requireUppercase")}
                />
              </div>

              <div className="inline-flex items-center gap-2">
                <label
                  htmlFor="policy-require-lowercase"
                  className="text-xs font-medium text-foreground/90 cursor-pointer select-none whitespace-nowrap"
                >
                  {t("securityPolicy.fields.requireLowercase")}
                </label>
                <Switch
                  id="policy-require-lowercase"
                  checked={policyForm.require_lowercase}
                  onCheckedChange={(checked) =>
                    setPolicyForm((prev) => ({
                      ...prev,
                      require_lowercase: checked,
                    }))
                  }
                  aria-label={t("securityPolicy.fields.requireLowercase")}
                />
              </div>

              <div className="inline-flex items-center gap-2">
                <label
                  htmlFor="policy-require-digit"
                  className="text-xs font-medium text-foreground/90 cursor-pointer select-none whitespace-nowrap"
                >
                  {t("securityPolicy.fields.requireDigit")}
                </label>
                <Switch
                  id="policy-require-digit"
                  checked={policyForm.require_digit}
                  onCheckedChange={(checked) =>
                    setPolicyForm((prev) => ({
                      ...prev,
                      require_digit: checked,
                    }))
                  }
                  aria-label={t("securityPolicy.fields.requireDigit")}
                />
              </div>

              <div className="inline-flex items-center gap-2">
                <span className="inline-flex items-center gap-1">
                  <label
                    htmlFor="policy-require-special"
                    className="text-xs font-medium text-foreground/90 cursor-pointer select-none whitespace-nowrap"
                  >
                    {t("securityPolicy.fields.requireSpecialChar")}
                  </label>
                  <InfoHint
                    content={t("securityPolicy.hints.defaultSpecialChars", {
                      chars: DEFAULT_SPECIAL_CHARS,
                    })}
                  />
                </span>
                <Switch
                  id="policy-require-special"
                  checked={policyForm.require_special_char}
                  onCheckedChange={(checked) =>
                    setPolicyForm((prev) => ({
                      ...prev,
                      require_special_char: checked,
                    }))
                  }
                  aria-label={t("securityPolicy.fields.requireSpecialChar")}
                />
              </div>
            </div>
          </div>
        </div>
      </SettingsSectionCard>
    </section>
  );
}
