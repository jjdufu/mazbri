import { useCallback, useEffect, useMemo, useRef } from "react";
import { HttpError } from "./error";
import { isMfaStepUpCancelled } from "./mfa-cancelled";

export function isRequestCancelled(error: unknown): boolean {
  if (isMfaStepUpCancelled(error)) return true;
  if (error instanceof HttpError && error.cancelled) return true;
  if (error instanceof DOMException && error.name === "AbortError") return true;
  if (error && typeof error === "object") {
    const rec = error as { name?: unknown; code?: unknown };
    if (rec.name === "AbortError" || rec.name === "CanceledError") return true;
    if (rec.code === "ERR_CANCELED") return true;
  }
  return false;
}

export interface AbortableRequestHandle {
  signal: AbortSignal;
  isCurrent: () => boolean;
}

export interface AbortableRequestSlot {
  /** Aborts any in-flight request in this slot and returns a fresh AbortSignal + sequence check. */
  begin: () => AbortableRequestHandle;
  /** Aborts the currently active request and invalidates its sequence token. */
  abort: () => void;
}

/**
 * Coordinates an AbortController + monotonic sequence guard for an async request stream.
 * Automatically aborts superseded requests on every `begin()` and on component unmount.
 */
export function useAbortableRequest(): AbortableRequestSlot {
  const controllerRef = useRef<AbortController | null>(null);
  const seqRef = useRef(0);

  const abort = useCallback(() => {
    seqRef.current += 1;
    controllerRef.current?.abort();
    controllerRef.current = null;
  }, []);

  const begin = useCallback((): AbortableRequestHandle => {
    seqRef.current += 1;
    const seq = seqRef.current;
    controllerRef.current?.abort();
    const controller = new AbortController();
    controllerRef.current = controller;
    return {
      signal: controller.signal,
      isCurrent: () => seqRef.current === seq && !controller.signal.aborted,
    };
  }, []);

  useEffect(() => abort, [abort]);

  return useMemo(() => ({ begin, abort }), [begin, abort]);
}
