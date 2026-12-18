import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { HttpError } from "@/utils/http/error";
import { MfaStepUpCancelledError } from "@/utils/http/mfa-cancelled";
import { runResourceCsvImport } from "@/utils/resource-csv";
import { registerToastSink, type ToastPayload } from "@/utils/ui/message-guard";

afterEach(() => {
  registerToastSink(null, null);
});

test("U1: runResourceCsvImport aborts immediately on MfaStepUpCancelledError without toast when zero imported", async () => {
  const toasts: ToastPayload[] = [];
  registerToastSink((payload) => toasts.push(payload), null);

  let calls = 0;
  let caught: unknown = null;
  try {
    await runResourceCsvImport(
      [{ id: 1 }, { id: 2 }, { id: 3 }],
      async () => {
        calls += 1;
        throw new MfaStepUpCancelledError();
      },
    );
  } catch (err) {
    caught = err;
  }

  assert.equal(calls, 1, "must break immediately instead of prompting N times");
  assert.ok(caught instanceof MfaStepUpCancelledError);
  assert.equal(toasts.length, 0, "must not emit failure toast on MFA cancel");
});

test("runResourceCsvImport stops on HTTP 401 and preserves partial count", async () => {
  const toasts: ToastPayload[] = [];
  registerToastSink((payload) => toasts.push(payload), null);

  let calls = 0;
  const result = await runResourceCsvImport(
    [{ id: 1 }, { id: 2 }, { id: 3 }],
    async (item: { id: number }) => {
      calls += 1;
      if (item.id === 2) {
        throw new HttpError("Unauthorized", 401);
      }
    },
  );

  assert.equal(calls, 2);
  assert.deepEqual(result, { imported: 1, failed: 1 });
  assert.equal(toasts.length, 1);
});
