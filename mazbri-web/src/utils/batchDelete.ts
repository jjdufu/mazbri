import { isSessionLockedError } from "@/utils/http";
import { HttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { ApiStatus } from "@/utils/http/status";

export interface SerialBatchDeleteResult<T extends string = string> {
  deleted: T[];
  remaining: T[];
  aborted: boolean;
}

/**
 * Serial batch deletion with partial-failure recovery:
 * - Breaks immediately on MFA step-up cancellation, HTTP 401, or 403 SESSION_LOCKED.
 * - Preserves undeleted IDs in `remaining` so callers can refresh on partial success and keep failed selections.
 */
export async function runSerialBatchDelete<T extends string = string>(
  ids: readonly T[],
  deleteItem: (id: T) => Promise<unknown>,
  onItemError?: (id: T, error: unknown) => void,
): Promise<SerialBatchDeleteResult<T>> {
  const deleted: T[] = [];
  const remaining: T[] = [];
  let aborted = false;

  for (let i = 0; i < ids.length; i += 1) {
    const id = ids[i]!;
    if (aborted) {
      remaining.push(id);
      continue;
    }
    try {
      await deleteItem(id);
      deleted.push(id);
    } catch (error) {
      remaining.push(id);
      const isUnauthorized =
        error instanceof HttpError && error.code === ApiStatus.unauthorized;
      if (
        isMfaStepUpCancelled(error) ||
        isUnauthorized ||
        isSessionLockedError(error)
      ) {
        aborted = true;
        continue;
      }
      onItemError?.(id, error);
    }
  }

  return { deleted, remaining, aborted };
}
