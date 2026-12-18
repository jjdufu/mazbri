import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { useMfaStepUpStore } from "@/stores/mfa-step-up";
import { HttpError, showError } from "@/utils/http/error";
import {
  MfaStepUpCancelledError,
  bindMfaStepUpDialog,
  cancelMfaDialog,
  ensureCategory,
  isMfaStepUpCancelled,
  readMfaDialogView,
  resetMfaDialogQueue,
  submitMfaDialog,
} from "@/utils/http/mfa-dialog-service";
import { isRequestCancelled } from "@/utils/http/useAbortableRequest";
import {
  registerToastSink,
  type ToastPayload,
} from "@/utils/ui/message-guard";

const originalRefresh = useMfaStepUpStore.getState().refresh;
const originalStepUp = useMfaStepUpStore.getState().stepUp;
let unbindDialog: (() => void) | null = null;

afterEach(() => {
  resetMfaDialogQueue();
  unbindDialog?.();
  unbindDialog = null;
  registerToastSink(null, null);
  useMfaStepUpStore.setState({
    refresh: originalRefresh,
    stepUp: originalStepUp,
  });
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
  assert.equal(isRequestCancelled(caught), false);

  // Even if passed into the HTTP error handler guard, cancelled MFA must never surface an error toast.
  if (caught instanceof HttpError && !isMfaStepUpCancelled(caught)) {
    showError(caught, true);
  }
  assert.equal(toasts.length, 0);

  // Repeated cancellation via ensureCategory continues rejecting with MfaStepUpCancelledError and 0 toasts.
  opened = false;
  await assert.rejects(
    () => ensureCategory("key"),
    (err: unknown) => err instanceof MfaStepUpCancelledError,
  );
  assert.equal(toasts.length, 0);
});

test("U1: unmounting MFA host during in-flight stepUp with recoverable error cancels cleanly without deadlocking queue", async () => {
  const toasts: ToastPayload[] = [];
  registerToastSink((payload) => toasts.push(payload), null);

  let rejectInFlight!: (err: unknown) => void;
  let stepUpCalls = 0;

  useMfaStepUpStore.setState({
    refresh: async () => undefined,
    stepUp: async () => {
      stepUpCalls += 1;
      if (stepUpCalls === 1) {
        return await new Promise<never>((_resolve, reject) => {
          rejectInFlight = reject;
        });
      }
      return {
        active: true,
        category: "key",
        remaining_secs: 300,
      };
    },
  });

  let submittedFirst = false;
  unbindDialog = bindMfaStepUpDialog(() => {
    const vm = readMfaDialogView();
    if (vm.visible && !submittedFirst) {
      submittedFirst = true;
      queueMicrotask(() => submitMfaDialog("123456"));
    }
  });

  const firstPromise = ensureCategory("key");
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(stepUpCalls, 1);

  // Unmount host while stepUp is in-flight
  unbindDialog();
  unbindDialog = null;

  // In-flight stepUp fails with a recoverable code
  rejectInFlight(
    new HttpError("invalid code", 400, {
      data: {
        code: "MFA_INVALID_CODE",
        attempts_remaining: 4,
      },
    }),
  );

  let firstErr: unknown = null;
  try {
    await firstPromise;
  } catch (err) {
    firstErr = err;
  }
  assert.ok(
    firstErr instanceof MfaStepUpCancelledError,
    "in-flight host unmount must reject with MfaStepUpCancelledError",
  );
  assert.equal(toasts.length, 0);

  // Re-mount host and ensure subsequent ensureCategory does not deadlock
  let submittedSecond = false;
  unbindDialog = bindMfaStepUpDialog(() => {
    const vm = readMfaDialogView();
    if (vm.visible && !submittedSecond) {
      submittedSecond = true;
      queueMicrotask(() => submitMfaDialog("654321"));
    }
  });

  await ensureCategory("key");
  assert.equal(submittedSecond, true);
  assert.equal(stepUpCalls, 2);
});
