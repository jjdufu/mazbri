import { create } from "zustand";
import { fetchLockStatus, lockSession, unlockSession } from "@/api/auth";
import { HttpError } from "@/utils/http/error";

const LEGACY_STORAGE_KEY = "mazbri-lockscreen";
const LOCK_CHANNEL_NAME = "mazbri-lockscreen-sync";

interface LockBroadcastMessage {
  type: "lock_state";
  isLocked: boolean;
}

let lockChannel: BroadcastChannel | null = null;

if (typeof localStorage !== "undefined") {
  try {
    localStorage.removeItem(LEGACY_STORAGE_KEY);
  } catch {
    // Ignore storage errors in restricted contexts.
  }
}

function getLockChannel(): BroadcastChannel | null {
  if (typeof window === "undefined" || typeof BroadcastChannel === "undefined") {
    return null;
  }
  if (!lockChannel) {
    try {
      lockChannel = new BroadcastChannel(LOCK_CHANNEL_NAME);
      lockChannel.onmessage = (event: MessageEvent<LockBroadcastMessage>) => {
        const msg = event.data;
        if (msg && msg.type === "lock_state" && typeof msg.isLocked === "boolean") {
          useLockScreenStore
            .getState()
            .setLocked(msg.isLocked, { broadcast: false });
        }
      };
    } catch {
      lockChannel = null;
    }
  }
  return lockChannel;
}

function broadcastLockState(isLocked: boolean): void {
  const ch = getLockChannel();
  if (!ch) return;
  try {
    ch.postMessage({ type: "lock_state", isLocked } satisfies LockBroadcastMessage);
  } catch {
    // Ignore broadcast errors.
  }
}

export interface LockScreenState {
  isLocked: boolean;
  locking: boolean;
  setLocked: (locked: boolean, options?: { broadcast?: boolean }) => void;
  lock: () => Promise<boolean>;
  unlock: (password: string) => Promise<{ ok: boolean; error?: string }>;
  syncFromServer: (signal?: AbortSignal) => Promise<boolean>;
  reset: () => void;
}

export const useLockScreenStore = create<LockScreenState>()((set, get) => ({
  isLocked: false,
  locking: false,
  setLocked: (locked: boolean, options?: { broadcast?: boolean }) => {
    const prev = get().isLocked;
    if (prev !== locked) {
      set({ isLocked: locked });
    }
    if (options?.broadcast !== false) {
      broadcastLockState(locked);
    }
  },
  lock: async () => {
    if (get().locking || get().isLocked) return get().isLocked;
    set({ locking: true });
    try {
      await lockSession();
      set({ isLocked: true });
      broadcastLockState(true);
      const { useMfaStepUpStore } = await import("@/stores/mfa-step-up");
      useMfaStepUpStore.getState().reset();
      return true;
    } catch {
      return false;
    } finally {
      set({ locking: false });
    }
  },
  unlock: async (password: string) => {
    try {
      await unlockSession(password);
      set({ isLocked: false });
      broadcastLockState(false);
      return { ok: true };
    } catch (error) {
      const msg =
        error instanceof HttpError && error.message
          ? error.message
          : undefined;
      return { ok: false, error: msg };
    }
  },
  syncFromServer: async (signal?: AbortSignal) => {
    const res = await fetchLockStatus(signal);
    const locked = Boolean(res?.locked);
    get().setLocked(locked, { broadcast: false });
    return locked;
  },
  reset: () => {
    set({ isLocked: false, locking: false });
    broadcastLockState(false);
  },
}));

// Initialize BroadcastChannel listener eagerly so background tabs react immediately.
getLockChannel();
