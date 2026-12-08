import { Suspense, useEffect, useMemo, useState } from "react";
import { Outlet, useLocation } from "react-router";
import { AlertTriangle } from "lucide-react";
import { Button } from "@/components/ui";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { useLockScreenStore } from "@/stores/lockscreen";
import { useMfaStepUpStore } from "@/stores/mfa-step-up";
import { usePersonalSecurityStore } from "@/stores/personal-security";
import { useWatermarkStore } from "@/stores/watermark";
import { GlobalCommandPalette } from "./GlobalCommandPalette";
import { MfaStepUpHost } from "./MfaStepUpHost";
import { PageHeaderSlotContext } from "./PageHeaderActions";
import { PersonalSecurityDrawer } from "./PersonalSecurityDrawer";
import { Sidebar } from "./Sidebar";
import { Topbar } from "./Topbar";
import { resolveActiveMenuItem, resolveMenuPageHeader } from "./menuConfig";

const SIDEBAR_COLLAPSED_KEY = "mazbri-sidebar-collapsed";

function readInitialCollapsed(): boolean {
  if (typeof localStorage === "undefined") return false;
  try {
    return localStorage.getItem(SIDEBAR_COLLAPSED_KEY) === "1";
  } catch {
    return false;
  }
}

export function AppShell() {
  const location = useLocation();
  const { t } = useT();
  const isLogin = useAuthStore((s) => s.isLogin);
  const passwordExpiryWarning = useAuthStore(
    (s) => s.info.password_expiry_warning,
  );
  const passwordExpiresInDays = useAuthStore(
    (s) => s.info.password_expires_in_days,
  );
  const isLocked = useLockScreenStore((s) => s.isLocked);
  const [collapsed, setCollapsed] = useState<boolean>(readInitialCollapsed);
  const [cmdkOpen, setCmdkOpen] = useState(false);
  const [mainScrolled, setMainScrolled] = useState(false);
  const [headerTabsEl, setHeaderTabsEl] = useState<HTMLDivElement | null>(null);
  const [headerActionsEl, setHeaderActionsEl] = useState<HTMLDivElement | null>(
    null,
  );

  const pageHeader = useMemo(
    () => resolveMenuPageHeader(location.pathname),
    [location.pathname],
  );
  const activeMenuItem = useMemo(
    () => pageHeader ?? resolveActiveMenuItem(location.pathname),
    [pageHeader, location.pathname],
  );
  const topbarTitle = activeMenuItem ? t(activeMenuItem.titleKey) : undefined;

  const headerSlotValue = useMemo(
    () => ({
      hasHost: Boolean(pageHeader),
      tabsSlotEl: pageHeader ? headerTabsEl : null,
      slotEl: pageHeader ? headerActionsEl : null,
    }),
    [pageHeader, headerTabsEl, headerActionsEl],
  );

  useEffect(() => {
    if (typeof localStorage === "undefined") return;
    try {
      localStorage.setItem(SIDEBAR_COLLAPSED_KEY, collapsed ? "1" : "0");
    } catch {
      // Ignore storage errors in restricted contexts.
    }
  }, [collapsed]);

  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (isLocked) return;
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && !e.altKey) {
        const key = e.key.toLowerCase();
        if (key === "k") {
          e.preventDefault();
          setCmdkOpen((prev) => !prev);
          return;
        }
        if (key === "b") {
          const tag = (e.target as HTMLElement | null)?.tagName;
          if (
            tag === "INPUT" ||
            tag === "TEXTAREA" ||
            (e.target as HTMLElement | null)?.isContentEditable
          ) {
            return;
          }
          e.preventDefault();
          setCollapsed((prev) => !prev);
        }
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [isLocked]);

  useEffect(() => {
    if (!isLogin || isLocked) return;
    void useWatermarkStore
      .getState()
      .loadFromServer()
      .catch(() => undefined);
    void useMfaStepUpStore
      .getState()
      .refresh()
      .catch(() => undefined);
  }, [isLogin, isLocked]);

  useEffect(() => {
    setMainScrolled(false);
  }, [location.pathname]);

  return (
    <div className="flex h-screen w-full overflow-hidden mazbri-frame-surface text-foreground">
      <Sidebar
        collapsed={collapsed}
        onToggleCollapse={() => setCollapsed((prev) => !prev)}
      />

      {/* Right-Hand Floating Rounded Inset Workspace Sheet (xBlueNode borderless parity + Mazbri glass) */}
      <div className="flex-1 min-w-0 flex flex-col mazbri-canvas-surface mazbri-inset-sheet md:my-2 md:mr-2 md:rounded-xl overflow-hidden">
        <Topbar
          pageTitle={topbarTitle}
          isPrimaryHeading={Boolean(pageHeader)}
          scrolled={mainScrolled}
          onOpenCommandPalette={() => setCmdkOpen(true)}
        />
        <main
          onScroll={(e) => {
            const next = e.currentTarget.scrollTop > 8;
            if (next !== mainScrolled) setMainScrolled(next);
          }}
          className="relative z-10 flex flex-col flex-1 overflow-auto scroll-pt-14 px-5 pb-5 pt-[56px] md:px-6 md:pb-6 md:pt-[58px] min-w-0"
        >
          {passwordExpiryWarning && (
            <div
              role="alert"
              data-testid="password-expiry-warning"
              className="mb-3 flex flex-wrap items-center justify-between gap-2 rounded-lg border border-warning/35 bg-warning-bg/70 px-3 py-2 text-xs text-warning-fg shrink-0"
            >
              <span className="inline-flex items-center gap-1.5 font-medium">
                <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                {typeof passwordExpiresInDays === "number" &&
                passwordExpiresInDays > 0
                  ? t("accountSecurity.password.expiryWarningDays", {
                      days: passwordExpiresInDays,
                    })
                  : t("accountSecurity.password.expiryWarningSoon")}
              </span>
              <Button
                type="button"
                variant="outline"
                size="xs"
                onClick={() =>
                  usePersonalSecurityStore.getState().openDrawer("password")
                }
              >
                {t("accountSecurity.password.changeAction")}
              </Button>
            </div>
          )}
          {pageHeader && (
            <div
              data-testid="page-sub-header"
              className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 pb-1 mb-3 shrink-0 [&:not(:has(>*>*))]:hidden"
            >
              <div
                ref={setHeaderTabsEl}
                className="peer flex flex-wrap items-center gap-1 min-w-0 empty:hidden"
              />
              <div
                ref={setHeaderActionsEl}
                className="flex flex-wrap items-center justify-end gap-2 ml-auto peer-empty:ml-0 peer-empty:flex-1 peer-empty:justify-between min-w-0 empty:hidden"
              />
            </div>
          )}
          <PageHeaderSlotContext.Provider value={headerSlotValue}>
            <div className="flex flex-col flex-1 min-h-0 min-w-0">
              {!isLocked && (
                <Suspense fallback={<div className="flex flex-1 items-center justify-center py-12 text-xs text-muted-foreground">{t("layout.loading")}</div>}>
                  <Outlet />
                </Suspense>
              )}
            </div>
          </PageHeaderSlotContext.Provider>
        </main>
      </div>

      <GlobalCommandPalette open={cmdkOpen} onOpenChange={setCmdkOpen} />
      <PersonalSecurityDrawer />
      <MfaStepUpHost />
    </div>
  );
}
