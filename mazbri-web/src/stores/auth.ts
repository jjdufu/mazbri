import { create } from "zustand";
import { persist } from "zustand/middleware";
import type { AdminUser } from "@/types/api";
import { resetCaCertificateCache } from "@/api/certificate";
import { resetCanonicalServiceNamesCache } from "@/api/service-names";
import { resetSystemSettingsCache } from "@/api/settings";
import { useLockScreenStore } from "@/stores/lockscreen";
import { usePersonalSecurityStore } from "@/stores/personal-security";
import { useWatermarkStore } from "@/stores/watermark";

const LAST_USER_ID_KEY = "sys-last-user-id";

export type AuthUserInfo = Partial<AdminUser> & {
  userName?: string;
  roles?: string[];
  buttons?: string[];
  isSuperAdmin?: boolean;
};

type LogoutRedirectHandler = () => void;
let logoutRedirectHandler: LogoutRedirectHandler | null = null;

type WorkbenchResetHandler = () => void;
let workbenchResetHandler: WorkbenchResetHandler | null = null;

/** Stage 2 router registers the login redirect callback here to avoid circular imports. */
export function registerAuthLogoutRedirect(
  handler: LogoutRedirectHandler | null,
): void {
  logoutRedirectHandler = handler;
}

/** Registers workbench store reset callback without pulling workbench into initial bundle. */
export function registerWorkbenchResetHandler(
  handler: WorkbenchResetHandler | null,
): void {
  workbenchResetHandler = handler;
}

function resetWorkbenchIfLoaded(): void {
  try {
    workbenchResetHandler?.();
  } catch {
    // Ignore reset errors during teardown.
  }
}

export interface AuthState {
  isLogin: boolean;
  isLoggingOut: boolean;
  sessionVerified: boolean;
  info: AuthUserInfo;
  tokenExpiresAt: number;
  refreshExpiresAt: number;
  setUserInfo: (newInfo: AdminUser) => void;
  setLoginStatus: (status: boolean) => void;
  setSessionVerified: (verified: boolean) => void;
  setToken: (
    accessToken?: string,
    expiresIn?: number,
    refreshToken?: string,
    refreshExpiresIn?: number,
  ) => void;
  isRefreshExpired: () => boolean;
  clearUserState: () => void;
  logOut: (options?: { skipRemote?: boolean }) => Promise<void>;
}

export const useAuthStore = create<AuthState>()(
  persist(
    (set, get) => ({
      isLogin: false,
      isLoggingOut: false,
      sessionVerified: false,
      info: {},
      tokenExpiresAt: 0,
      refreshExpiresAt: 0,
      setUserInfo: (newInfo: AdminUser) => {
        const prevUserId = get().info.id;
        let lastStoredUserId: string | null = null;
        if (typeof localStorage !== "undefined") {
          try {
            lastStoredUserId = localStorage.getItem(LAST_USER_ID_KEY);
          } catch {
            // Ignore storage errors in restricted contexts.
          }
        }
        if (
          (prevUserId && prevUserId !== newInfo.id) ||
          (lastStoredUserId && lastStoredUserId !== String(newInfo.id))
        ) {
          resetWorkbenchIfLoaded();
        }
        if (newInfo.id && typeof localStorage !== "undefined") {
          try {
            localStorage.setItem(LAST_USER_ID_KEY, String(newInfo.id));
          } catch {
            // Ignore storage errors in restricted contexts.
          }
        }
        set({
          info: {
            ...newInfo,
            userName: newInfo.username,
            roles: [newInfo.role],
            buttons: [],
            isSuperAdmin: newInfo.role === "R_ADMIN",
          },
        });
      },
      setLoginStatus: (status: boolean) => {
        set({ isLogin: status });
      },
      setSessionVerified: (verified: boolean) => {
        set({ sessionVerified: verified });
      },
      setToken: (
        _accessToken?: string,
        expiresIn?: number,
        _refreshToken?: string,
        refreshExpiresIn?: number,
      ) => {
        const nowSecs = Math.floor(Date.now() / 1000);
        const next: Partial<AuthState> = {};
        if (typeof expiresIn === "number" && expiresIn > 0) {
          next.tokenExpiresAt = nowSecs + Math.floor(expiresIn);
        }
        if (typeof refreshExpiresIn === "number" && refreshExpiresIn > 0) {
          next.refreshExpiresAt = nowSecs + Math.floor(refreshExpiresIn);
        }
        if (Object.keys(next).length > 0) {
          set(next);
        }
      },
      isRefreshExpired: () => {
        const expiresAt = get().refreshExpiresAt;
        if (!expiresAt || expiresAt <= 0) return false;
        return Math.floor(Date.now() / 1000) >= expiresAt;
      },
      clearUserState: () => {
        const currentUserId = get().info.id;
        if (currentUserId && typeof localStorage !== "undefined") {
          try {
            localStorage.setItem(LAST_USER_ID_KEY, String(currentUserId));
          } catch {
            // Ignore storage errors in restricted contexts.
          }
        }
        set({
          info: {},
          isLogin: false,
          sessionVerified: false,
          tokenExpiresAt: 0,
          refreshExpiresAt: 0,
        });
        resetWorkbenchIfLoaded();
        resetCanonicalServiceNamesCache();
        resetCaCertificateCache();
        resetSystemSettingsCache();
        useLockScreenStore.getState().reset();
        usePersonalSecurityStore.getState().closeDrawer();
        useWatermarkStore.getState().reset();
      },
      logOut: async (options?: { skipRemote?: boolean }) => {
        set({ isLoggingOut: true });
        try {
          const { useMfaStepUpStore } = await import("@/stores/mfa-step-up");
          useMfaStepUpStore.getState().reset();
          if (!options?.skipRemote) {
            try {
              const { logout: apiLogout } = await import("@/api/auth");
              await apiLogout({});
            } catch {
              // Ignore remote logout errors when tearing down local session.
            }
          }
          get().clearUserState();
          logoutRedirectHandler?.();
        } finally {
          set({ isLoggingOut: false });
        }
      },
    }),
    {
      name: "mazbri-auth",
      partialize: (state) => ({
        isLogin: state.isLogin,
        info: state.info,
        tokenExpiresAt: state.tokenExpiresAt,
        refreshExpiresAt: state.refreshExpiresAt,
      }),
    },
  ),
);
