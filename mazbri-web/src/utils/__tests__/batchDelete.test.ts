import assert from "node:assert/strict";
import { test } from "node:test";
import { runSerialBatchDelete } from "../batchDelete";
import { HttpError } from "../http/error";
import { MfaStepUpCancelledError } from "../http/mfa-cancelled";
import { ApiStatus } from "../http/status";

test("runSerialBatchDelete continues on item error and keeps remaining failed IDs", async () => {
  const errors: string[] = [];
  const res = await runSerialBatchDelete(
    ["a", "b", "c"],
    async (id) => {
      if (id === "b") throw new Error("boom");
    },
    (id) => errors.push(id),
  );
  assert.deepEqual(res.deleted, ["a", "c"]);
  assert.deepEqual(res.remaining, ["b"]);
  assert.equal(res.aborted, false);
  assert.deepEqual(errors, ["b"]);
});

test("runSerialBatchDelete breaks immediately on MFA cancellation or HTTP 401", async () => {
  const visitedMfa: string[] = [];
  const mfaRes = await runSerialBatchDelete(["1", "2", "3"], async (id) => {
    visitedMfa.push(id);
    if (id === "2") throw new MfaStepUpCancelledError();
  });
  assert.deepEqual(visitedMfa, ["1", "2"]);
  assert.deepEqual(mfaRes.deleted, ["1"]);
  assert.deepEqual(mfaRes.remaining, ["2", "3"]);
  assert.equal(mfaRes.aborted, true);

  const visited401: string[] = [];
  const authRes = await runSerialBatchDelete(["x", "y", "z"], async (id) => {
    visited401.push(id);
    if (id === "x") throw new HttpError("Unauthorized", ApiStatus.unauthorized);
  });
  assert.deepEqual(visited401, ["x"]);
  assert.deepEqual(authRes.deleted, []);
  assert.deepEqual(authRes.remaining, ["x", "y", "z"]);
  assert.equal(authRes.aborted, true);
});
