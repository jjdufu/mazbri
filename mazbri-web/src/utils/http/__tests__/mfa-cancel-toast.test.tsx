import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { useMfaStepUpStore } from "@/stores/mfa-step-up";
import { HttpError, showError } from "@/utils/http/error";
import {
  MfaStepUpCancelledError,
  bindMfaStepUpDialog,
  cancelMfaDialog,
  ensureCategory,
  ensureMfaBeforeOpen,
  isMfaStepUpCancelled,
  readMfaDialogView,
} from "@/utils/http/mfa-dialog-service";
import { isRequestCancelled } from "@/utils/http/useAbortableRequest";
import {
  registerToastSink,
  type ToastPayload,
} from "@/utils/ui/message-guard";

const originalRefresh = useMfaStepUpStore.getState().refresh;
let unbindDialog: (() => void) | null = null;

afterEach(() => {
  unbindDialog?.();
  unbindDialog = null;
  registerToastSink(null, null);
  useMfaStepUpStore.setState({ refresh: originalRefresh });
  useMfaStepUpStore.getState().reset();
});

test("U1: cancelling MFA step-up dialog rejects with MfaStepUpCancelledError and never shows error toast", async () => {
  const toasts: ToastPayload[] = [];
  registerToastSink((payload) => toasts.push(payload), null);

  useMfaStepUpStore.setState({
    refresh: async () => undefined,
  });

  let opened = false;
  unbindDialog = bindMfaStepUpDialog(() => {
    const vm = readMfaDialogView();
    if (vm.visible && !opened) {
      opened = true;
      queueMicrotask(() => cancelMfaDialog(vm.sessionId));
    }
  });

  let caught: unknown = null;
  try {
    await ensureCategory("key");
  } catch (err) {
    caught = err;
  }

  assert.equal(opened, true, "MFA dialog host should have opened");
  assert.ok(caught instanceof MfaStepUpCancelledError);
  assert.equal(isMfaStepUpCancelled(caught), true);
  assert.equal(isRequestCancelled(caught), true);

  // Even if passed into the HTTP error handler guard, cancelled MFA must never surface an error toast.
  if (caught instanceof HttpError && !isMfaStepUpCancelled(caught)) {
    showError(caught, true);
  }
  assert.equal(toasts.length, 0);

  // ensureMfaBeforeOpen converts user cancellation to `false` cleanly.
  opened = false;
  const allowed = await ensureMfaBeforeOpen("key");
  assert.equal(allowed, false);
  assert.equal(toasts.length, 0);
});
