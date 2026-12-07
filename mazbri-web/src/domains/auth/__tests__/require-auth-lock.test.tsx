import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router";
import { RequireAuth } from "@/router";
import { useAuthStore } from "@/stores/auth";
import { useLockScreenStore } from "@/stores/lockscreen";
import httpClient from "@/utils/http";
import { HttpError } from "@/utils/http/error";

const originalGet = httpClient.get.bind(httpClient);
let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
}

function mountProtectedRoute() {
  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);
  return root;
}

afterEach(async () => {
  httpClient.get = originalGet;
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
  useLockScreenStore.getState().reset();
  useAuthStore.setState({
    isLogin: false,
    isLoggingOut: false,
    sessionVerified: false,
    info: {},
    tokenExpiresAt: 0,
    refreshExpiresAt: 0,
  });
});

test("RequireAuth re-verifies session on reload before mounting Outlet", async () => {
  const calls: string[] = [];
  httpClient.get = (async <T,>(config: { url?: string }): Promise<T> => {
    calls.push(String(config.url ?? ""));
    if (String(config.url).endsWith("/lock-status")) {
      return { locked: false } as T;
    }
    if (String(config.url).endsWith("/me")) {
      return {
        id: "admin-1",
        username: "root",
        role: "R_ADMIN",
        is_active: true,
        mfa_enabled: true,
        mfa_required: false,
      } as T;
    }
    throw new Error(`Unexpected GET ${config.url}`);
  }) as typeof httpClient.get;

  useAuthStore.setState({
    isLogin: true,
    sessionVerified: false,
    info: { id: "admin-1", username: "root", role: "R_ADMIN" },
    tokenExpiresAt: 0,
    refreshExpiresAt: 0,
  });

  const r = mountProtectedRoute();
  await act(async () => {
    r.render(
      <MemoryRouter initialEntries={["/dashboard"]}>
        <Routes>
          <Route element={<RequireAuth />}>
            <Route
              path="/dashboard"
              element={<div data-testid="protected-outlet">DASHBOARD</div>}
            />
          </Route>
        </Routes>
      </MemoryRouter>,
    );
    await flushMicrotasks();
  });

  assert.ok(calls.some((u) => u.endsWith("/lock-status")));
  assert.ok(calls.some((u) => u.endsWith("/me")));
  assert.equal(useAuthStore.getState().sessionVerified, true);
  assert.equal(
    mountEl?.querySelector('[data-testid="protected-outlet"]')?.textContent,
    "DASHBOARD",
  );
});

test("RequireAuth unmounts Outlet and shows LockScreen on 403 SESSION_LOCKED", async () => {
  httpClient.get = (async <T,>(config: { url?: string }): Promise<T> => {
    if (String(config.url).endsWith("/lock-status")) {
      return { locked: false } as T;
    }
    if (String(config.url).endsWith("/me")) {
      throw new HttpError("Session locked", 403, {
        data: { code: "SESSION_LOCKED" },
      });
    }
    throw new Error(`Unexpected GET ${config.url}`);
  }) as typeof httpClient.get;

  useAuthStore.setState({
    isLogin: true,
    sessionVerified: false,
    info: { id: "admin-1", username: "root", role: "R_ADMIN" },
    tokenExpiresAt: 0,
    refreshExpiresAt: 0,
  });

  const r = mountProtectedRoute();
  await act(async () => {
    r.render(
      <MemoryRouter initialEntries={["/dashboard"]}>
        <Routes>
          <Route element={<RequireAuth />}>
            <Route
              path="/dashboard"
              element={<div data-testid="protected-outlet">SECRET_DATA</div>}
            />
          </Route>
        </Routes>
      </MemoryRouter>,
    );
    await flushMicrotasks();
  });

  assert.equal(useLockScreenStore.getState().isLocked, true);
  assert.equal(
    mountEl?.querySelector('[data-testid="protected-outlet"]'),
    null,
    "Outlet must be unmounted while session is locked",
  );
  assert.ok(
    mountEl?.querySelector('[data-testid="lock-screen-overlay"]'),
    "LockScreen overlay must render when 403 SESSION_LOCKED occurs",
  );
});
