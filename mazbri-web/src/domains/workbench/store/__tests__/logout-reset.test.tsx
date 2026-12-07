import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { useAuthStore } from "@/stores/auth";
import { useWorkbenchStore } from "../useWorkbenchStore";

afterEach(() => {
  useWorkbenchStore.getState().resetStore();
  useAuthStore.setState({
    isLogin: false,
    isLoggingOut: false,
    sessionVerified: false,
    info: {},
    tokenExpiresAt: 0,
    refreshExpiresAt: 0,
  });
});

test("logging out clears useWorkbenchStore draft, endpoints, env, and captured secrets", async () => {
  useAuthStore.setState({
    isLogin: true,
    sessionVerified: true,
    info: { id: "u-1", username: "ops", role: "R_ADMIN" },
  });

  useWorkbenchStore.setState({
    draft: {
      id: "draft-123",
      draft_code: "D-123",
      name: "Sensitive Supplier Draft",
      source: "manual",
      upstream_type: "code_free",
      upstream_url: "https://upstream.example.com",
      config: {},
      endpoints: [],
      status: "draft",
      created_at: new Date().toISOString(),
      updated_at: new Date().toISOString(),
    },
    endpoints: [
      {
        id: "ep-1",
        name: "Pay",
        method: "POST",
        path: "/v1/pay",
      },
    ],
    openTabIds: ["ep-1"],
    activeTabId: "ep-1",
    capturedVars: { access_token: "secret-token-xyz" },
    headerRows: [
      {
        uid: "h-1",
        key: "Authorization",
        value: "Bearer top-secret",
        desc: "",
        enabled: true,
      },
    ],
    urlDraft: "https://upstream.example.com/v1/pay",
  });

  assert.equal(useWorkbenchStore.getState().draft?.id, "draft-123");
  assert.equal(useWorkbenchStore.getState().capturedVars.access_token, "secret-token-xyz");

  await useAuthStore.getState().logOut({ skipRemote: true });

  const after = useWorkbenchStore.getState();
  assert.equal(useAuthStore.getState().isLogin, false);
  assert.equal(after.draft, null);
  assert.deepEqual(after.endpoints, []);
  assert.deepEqual(after.openTabIds, []);
  assert.equal(after.activeTabId, "");
  assert.deepEqual(after.capturedVars, {});
  assert.deepEqual(after.headerRows, []);
  assert.equal(after.urlDraft, "");
});
