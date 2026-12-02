import { useEffect } from "react";
import { InfoHint, cn } from "@/components/ui";
import { useT } from "@/locales";
import { useMfaStepUpStore } from "@/stores/mfa-step-up";
import { usePersonalSecurityStore } from "@/stores/personal-security";

export interface MfaRequiredHintProps {
  className?: string;
}

export function MfaRequiredHint({ className }: MfaRequiredHintProps) {
  const { t } = useT();
  const loaded = useMfaStepUpStore((s) => s.loaded);
  const mfaEnabled = useMfaStepUpStore((s) => s.mfaEnabled);
  const refresh = useMfaStepUpStore((s) => s.refresh);
  const openDrawer = usePersonalSecurityStore((s) => s.openDrawer);

  useEffect(() => {
    if (!loaded) {
      void refresh().catch(() => undefined);
    }
  }, [loaded, refresh]);

  if (!loaded || mfaEnabled) return null;

  return (
    <div
      className={cn(
        "flex items-center justify-end gap-1.5 text-xs",
        className,
      )}
    >
      <InfoHint tone="warning" content={t("mfaRequiredHint.notEnabled")} />
      <button
        type="button"
        onClick={() => openDrawer("mfa")}
        className="font-medium text-primary underline-offset-2 hover:underline cursor-pointer"
      >
        {t("mfaRequiredHint.goToSetup")}
      </button>
    </div>
  );
}
