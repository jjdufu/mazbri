import { type FormEvent, useEffect, useState } from "react";
import { Lock, Unlock } from "lucide-react";
import {
  Button,
  Card,
  FormField,
  PasswordInput,
  cn,
} from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { useLockScreenStore } from "@/stores/lockscreen";
import { showErrorToast } from "@/utils/ui/message-guard";

export function LockScreen() {
  const { t } = useT();
  const username = useAuthStore(
    (s) => s.info.username || s.info.userName || "User",
  );
  const logOut = useAuthStore((s) => s.logOut);
  const isLocked = useLockScreenStore((s) => s.isLocked);
  const unlock = useLockScreenStore((s) => s.unlock);

  const [unlockPassword, setUnlockPassword] = useState("");
  const [unlockError, setUnlockError] = useState<string | undefined>(undefined);
  const [unlocking, setUnlocking] = useState(false);
  const [shaking, setShaking] = useState(false);

  useEffect(() => {
    if (typeof document === "undefined") return;
    if (!isLocked) {
      setUnlockPassword("");
      setUnlockError(undefined);
      return;
    }
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    return () => {
      document.body.style.overflow = prevOverflow;
    };
  }, [isLocked]);

  const triggerShake = () => {
    setShaking(false);
    requestAnimationFrame(() => {
      setShaking(true);
      setTimeout(() => setShaking(false), 500);
    });
  };

  const handleUnlockSubmit = async (event?: FormEvent) => {
    event?.preventDefault();
    if (!unlockPassword.trim()) {
      setUnlockError(t("lockScreen.unlock.passwordLabel"));
      return;
    }
    setUnlocking(true);
    setUnlockError(undefined);
    try {
      const result = await unlock(unlockPassword);
      if (result.ok) {
        setUnlockPassword("");
        return;
      }
      setUnlockPassword("");
      const message = result.error || t("lockScreen.pwdError");
      setUnlockError(message);
      showErrorToast(message);
      triggerShake();
    } finally {
      setUnlocking(false);
    }
  };

  if (!isLocked) return null;

  return (
    <div
      data-testid="lock-screen-overlay"
      role="dialog"
      aria-modal="true"
      className="fixed inset-0 z-[70] flex items-center justify-center mazbri-lock-backdrop p-4"
    >
      <div
        aria-hidden="true"
        className="pointer-events-none absolute inset-8 mazbri-lock-dots"
      />
      <Card
        className={cn(
          "relative z-10 w-full max-w-[356px] rounded-xl p-6 space-y-4 mazbri-glass-card",
          shaking && "animate-mazbri-shake",
        )}
      >
        <div className="flex flex-col items-center gap-2 text-center">
          <div className="inline-flex h-11 w-11 items-center justify-center rounded-full bg-xblue-soft text-xblue">
            <Lock className="h-5 w-5" />
          </div>
          <div className="text-base font-semibold text-foreground">
            {username}
          </div>
        </div>

        <form
          onSubmit={(e) => void handleUnlockSubmit(e)}
          className="space-y-3.5"
        >
          <input
            type="text"
            name="username"
            value={username}
            autoComplete="username"
            readOnly
            tabIndex={-1}
            aria-hidden="true"
            className="hidden"
          />
          <FormField
            label={t("lockScreen.unlock.passwordLabel")}
            htmlFor="lock-screen-unlock-input"
            error={unlockError}
          >
            <PasswordInput
              id="lock-screen-unlock-input"
              name="unlock_password"
              value={unlockPassword}
              autoFocus
              autoComplete="current-password"
              placeholder={t("lockScreen.unlock.inputPlaceholder")}
              data-testid="lock-screen-unlock-input"
              onChange={(e) => {
                setUnlockPassword(e.target.value);
                if (unlockError) setUnlockError(undefined);
              }}
            />
          </FormField>

          <Button
            type="submit"
            variant="primary"
            loading={unlocking}
            data-testid="lock-screen-unlock-btn"
            className="w-full"
          >
            <Unlock className="h-3.5 w-3.5" />
            {t("lockScreen.unlock.btnText")}
          </Button>

          <div className="text-center">
            <Button
              type="button"
              variant="ghost"
              size="sm"
              data-testid="lock-screen-logout-btn"
              onClick={() => void logOut()}
            >
              {t("lockScreen.unlock.backBtnText")}
            </Button>
          </div>
        </form>
      </Card>
    </div>
  );
}
