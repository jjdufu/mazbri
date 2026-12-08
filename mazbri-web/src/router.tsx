import { useEffect, useState } from "react";
import {
  Navigate,
  Outlet,
  createBrowserRouter,
  useLocation,
} from "react-router";
import { fetchGetUserInfo } from "@/api/auth";
import { AppShell, resolveDefaultHomePath } from "@/components/layout";
import { LockScreen } from "@/components/layout/LockScreen";
import { WatermarkOverlay } from "@/components/layout/WatermarkOverlay";
import { NotFoundPage } from "@/domains/auth/ExceptionPage";
import { authRoutes } from "@/domains/auth/routes";
import { billingRoutes } from "@/domains/billing/routes";
import { callbacksRoutes } from "@/domains/callbacks/routes";
import { controlPanelRoutes } from "@/domains/control-panel/routes";
import { opsRoutes } from "@/domains/ops/routes";
import { productsRoutes } from "@/domains/products/routes";
import { tenantsRoutes } from "@/domains/tenants/routes";
import { upstreamSupplyRoutes } from "@/domains/upstream-supply/routes";
import { workbenchRoutes } from "@/domains/workbench/routes";
import { useT } from "@/locales";
import { registerAuthLogoutRedirect, useAuthStore } from "@/stores/auth";
import { useLockScreenStore } from "@/stores/lockscreen";
import { isSessionLockedError } from "@/utils/http";

export function RequireAuth() {
  const location = useLocation();
  const { t } = useT();
  const isLogin = useAuthStore((s) => s.isLogin);
  const sessionVerified = useAuthStore((s) => s.sessionVerified);
  const setSessionVerified = useAuthStore((s) => s.setSessionVerified);
  const isRefreshExpired = useAuthStore((s) => s.isRefreshExpired);
  const clearUserState = useAuthStore((s) => s.clearUserState);
  const userId = useAuthStore((s) => s.info.id);
  const userRole = useAuthStore((s) => s.info.role);
  const setUserInfo = useAuthStore((s) => s.setUserInfo);
  const logOut = useAuthStore((s) => s.logOut);
  const isLocked = useLockScreenStore((s) => s.isLocked);
  const sessionExpired = isLogin && isRefreshExpired();
  const needsVerification =
    isLogin && !sessionExpired && (!sessionVerified || !userId || !userRole);
  const [verifying, setVerifying] = useState(needsVerification && !isLocked);

  useEffect(() => {
    if (sessionExpired) {
      clearUserState();
    }
  }, [sessionExpired, clearUserState]);

  useEffect(() => {
    if (!needsVerification || isLocked) {
      setVerifying(false);
      return;
    }
    const controller = new AbortController();
    let active = true;
    setVerifying(true);
    useLockScreenStore
      .getState()
      .syncFromServer(controller.signal)
      .then((locked) => {
        if (!active || locked) return;
        return fetchGetUserInfo(controller.signal).then((user) => {
          if (!active) return;
          setUserInfo(user);
          setSessionVerified(true);
        });
      })
      .catch((err) => {
        if (!active || controller.signal.aborted) return;
        if (isSessionLockedError(err)) {
          useLockScreenStore.getState().setLocked(true, { broadcast: false });
          return;
        }
        void logOut({ skipRemote: true });
      })
      .finally(() => {
        if (active) setVerifying(false);
      });
    return () => {
      active = false;
      controller.abort();
    };
  }, [needsVerification, isLocked, setUserInfo, setSessionVerified, logOut]);

  if (!isLogin || sessionExpired) {
    const redirect = `${location.pathname}${location.search}`;
    const target =
      redirect && redirect !== "/" && !redirect.startsWith("/auth/login")
        ? `/auth/login?redirect=${encodeURIComponent(redirect)}`
        : "/auth/login";
    return <Navigate to={target} replace />;
  }

  if ((needsVerification || verifying) && !isLocked) {
    return (
      <div className="min-h-screen flex items-center justify-center bg-canvas-bg text-muted-foreground text-xs">
        {t("layout.loading")}
      </div>
    );
  }

  if (isLocked) {
    return (
      <>
        <LockScreen />
        <WatermarkOverlay />
      </>
    );
  }

  return (
    <>
      <Outlet />
      <WatermarkOverlay />
    </>
  );
}

function IndexRedirect() {
  const role = useAuthStore((s) => s.info.role);
  return <Navigate to={resolveDefaultHomePath(role)} replace />;
}

export const router = createBrowserRouter([
  ...authRoutes,
  {
    element: <RequireAuth />,
    children: [
      ...workbenchRoutes,
      {
        element: <AppShell />,
        children: [
          {
            index: true,
            element: <IndexRedirect />,
          },
          ...tenantsRoutes,
          ...productsRoutes,
          ...upstreamSupplyRoutes,
          ...callbacksRoutes,
          ...billingRoutes,
          ...opsRoutes,
          ...controlPanelRoutes,
        ],
      },
    ],
  },
  {
    path: "*",
    element: <NotFoundPage />,
  },
]);

registerAuthLogoutRedirect(() => {
  const { pathname, search } = router.state.location;
  if (pathname === "/auth/login") return;
  const redirect = `${pathname}${search}`;
  const target =
    redirect && redirect !== "/"
      ? `/auth/login?redirect=${encodeURIComponent(redirect)}`
      : "/auth/login";
  void router.navigate(target, { replace: true });
});
