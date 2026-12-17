import assert from "node:assert/strict";
import { afterEach, mock, test } from "node:test";
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { AdminUser } from "@/types/api/admin";
import httpApi from "@/utils/http";
import { UserDetailDrawer } from "../UserDetailDrawer";
import {
  canUsePayloadAccessHotzone,
  recordHotzoneClick,
  resolveEditPayloadAccessPatch,
} from "../payload-access-hotzone";

let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;

afterEach(async () => {
  mock.restoreAll();
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
});

test("canUsePayloadAccessHotzone enforces R_ADMIN actor, non-R_ADMIN target, and mfaRequired=true", () => {
  assert.equal(
    canUsePayloadAccessHotzone({
      currentUserRole: "R_ADMIN",
      targetRole: "R_VIEWER",
      mfaRequired: true,
    }),
    true,
  );
  assert.equal(
    canUsePayloadAccessHotzone({
      currentUserRole: "R_ADMIN",
      targetRole: "R_FINANCE",
      mfaRequired: true,
    }),
    true,
  );
  assert.equal(
    canUsePayloadAccessHotzone({
      currentUserRole: "R_ADMIN",
      targetRole: "R_ADMIN",
      mfaRequired: true,
    }),
    false,
  );
  assert.equal(
    canUsePayloadAccessHotzone({
      currentUserRole: "R_ADMIN",
      targetRole: "R_VIEWER",
      mfaRequired: false,
    }),
    false,
  );
  assert.equal(
    canUsePayloadAccessHotzone({
      currentUserRole: "R_FINANCE",
      targetRole: "R_VIEWER",
      mfaRequired: true,
    }),
    false,
  );
  assert.equal(
    canUsePayloadAccessHotzone({
      currentUserRole: "R_VIEWER",
      targetRole: "R_VIEWER",
      mfaRequired: true,
    }),
    false,
  );
});

test("recordHotzoneClick triggers on 5th click inside 2000ms sliding window and resets buffer", () => {
  let buf: number[] = [];
  for (let i = 0; i < 4; i += 1) {
    const res = recordHotzoneClick(buf, 1000 + i * 300);
    assert.equal(res.triggered, false);
    buf = res.nextTimestamps;
  }
  assert.equal(buf.length, 4);

  // 5th click within 2000ms of first click (2200 - 1000 = 1200ms)
  const hit = recordHotzoneClick(buf, 2200);
  assert.equal(hit.triggered, true);
  assert.deepEqual(hit.nextTimestamps, []);

  // Old clicks outside 2000ms window expire cleanly
  const stale = recordHotzoneClick([100, 200, 300, 400], 2500);
  assert.equal(stale.triggered, false);
  assert.deepEqual(stale.nextTimestamps, [2500]);
});

test("resolveEditPayloadAccessPatch omits undefined unmodified field and enforces MFA coupling", () => {
  // Undefined and not modified in modal -> omit key so server state is untouched
  assert.equal(
    resolveEditPayloadAccessPatch({
      currentUserRole: "R_ADMIN",
      isSuperAdminTarget: false,
      initialPayloadAccess: undefined,
      currentPayloadAccess: undefined,
      mfaRequired: true,
      modified: false,
    }),
    undefined,
  );

  // Undefined but modified via 5-click hotzone -> send boolean
  assert.equal(
    resolveEditPayloadAccessPatch({
      currentUserRole: "R_ADMIN",
      isSuperAdminTarget: false,
      initialPayloadAccess: undefined,
      currentPayloadAccess: true,
      mfaRequired: true,
      modified: true,
    }),
    true,
  );

  // Loaded true then MFA disabled -> explicitly send false
  assert.equal(
    resolveEditPayloadAccessPatch({
      currentUserRole: "R_ADMIN",
      isSuperAdminTarget: false,
      initialPayloadAccess: true,
      currentPayloadAccess: true,
      mfaRequired: false,
      modified: false,
    }),
    false,
  );

  // Target is R_ADMIN or actor is non-R_ADMIN -> omit
  assert.equal(
    resolveEditPayloadAccessPatch({
      currentUserRole: "R_ADMIN",
      isSuperAdminTarget: true,
      initialPayloadAccess: true,
      currentPayloadAccess: true,
      mfaRequired: true,
      modified: true,
    }),
    undefined,
  );
  assert.equal(
    resolveEditPayloadAccessPatch({
      currentUserRole: "R_FINANCE",
      isSuperAdminTarget: false,
      initialPayloadAccess: true,
      currentPayloadAccess: true,
      mfaRequired: true,
      modified: true,
    }),
    undefined,
  );
});

test("UserDetailDrawer disables edit button until fetchAdminById succeeds (detailLoaded gate)", async () => {
  const initialAdmin: AdminUser = {
    id: "admin-1",
    username: "ops_alice",
    display_name: "Alice",
    email: "alice@example.com",
    role: "R_VIEWER",
    is_active: true,
    force_password_reset: false,
    mfa_enabled: true,
    mfa_required: true,
    password_changed_at: "2026-01-01T00:00:00Z",
    created_at: "2026-01-01T00:00:00Z",
  };

  let resolveFetch!: (user: AdminUser) => void;
  let rejectFetch!: (err: Error) => void;
  let callCount = 0;

  mock.method(httpApi, "get", () => {
    callCount += 1;
    return new Promise<AdminUser>((resolve, reject) => {
      resolveFetch = resolve;
      rejectFetch = reject;
    });
  });

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  await act(async () => {
    root!.render(
      React.createElement(UserDetailDrawer, {
        open: true,
        adminId: "admin-1",
        initialAdmin,
        onClose: () => {},
        onChanged: () => {},
        onDeleted: () => {},
      }),
    );
  });

  assert.equal(callCount, 1);
  const editBtnWhileLoading = document.body.querySelector<HTMLButtonElement>(
    '[data-testid="user-detail-edit-btn"]',
  );
  assert.ok(editBtnWhileLoading);
  assert.equal(
    editBtnWhileLoading.disabled,
    true,
    "Edit button must stay disabled while fetchAdminById is in flight",
  );

  // If detail fetch fails, edit button must remain disabled even though initialAdmin is shown
  await act(async () => {
    rejectFetch(new Error("network failure"));
    await new Promise((r) => setTimeout(r, 10));
  });

  const editBtnAfterError = document.body.querySelector<HTMLButtonElement>(
    '[data-testid="user-detail-edit-btn"]',
  );
  assert.ok(editBtnAfterError);
  assert.equal(
    editBtnAfterError.disabled,
    true,
    "Edit button must remain disabled when fetchAdminById rejects",
  );

  // Re-open with another adminId and resolve successfully
  await act(async () => {
    root!.render(
      React.createElement(UserDetailDrawer, {
        open: true,
        adminId: "admin-2",
        initialAdmin: { ...initialAdmin, id: "admin-2" },
        onClose: () => {},
        onChanged: () => {},
        onDeleted: () => {},
      }),
    );
  });

  assert.equal(callCount, 2);
  await act(async () => {
    resolveFetch({
      ...initialAdmin,
      id: "admin-2",
      payload_access_enabled: true,
    });
    await new Promise((r) => setTimeout(r, 10));
  });

  const editBtnAfterSuccess = document.body.querySelector<HTMLButtonElement>(
    '[data-testid="user-detail-edit-btn"]',
  );
  assert.ok(editBtnAfterSuccess);
  assert.equal(
    editBtnAfterSuccess.disabled,
    false,
    "Edit button becomes enabled only after detail fetch succeeds",
  );
});
