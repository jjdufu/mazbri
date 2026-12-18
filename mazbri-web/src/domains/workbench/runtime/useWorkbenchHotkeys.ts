import { useEffect } from "react";
import { useNavigate } from "react-router";
import { useLockScreenStore } from "@/stores/lockscreen";
import {
  selectActiveRuntime,
  selectCanWriteWorkbench,
  useWorkbenchStore,
} from "../store";

export interface UseWorkbenchHotkeysOptions {
  enabled?: boolean;
}

export function useWorkbenchHotkeys(
  options: UseWorkbenchHotkeysOptions = {},
): void {
  const { enabled = true } = options;
  const navigate = useNavigate();

  useEffect(() => {
    if (!enabled || typeof window === "undefined") return;

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.repeat) return;
      if (useLockScreenStore.getState().isLocked) return;

      const store = useWorkbenchStore.getState();
      const meta = e.ctrlKey || e.metaKey;
      if (!meta) return;

      if (e.key === "Enter") {
        e.preventDefault();
        if (!selectCanWriteWorkbench(store)) return;
        const rt = selectActiveRuntime(store);
        if (rt.running) {
          store.abortActiveRun();
        } else {
          void store.doRun("business");
        }
        return;
      }

      const lower = e.key.toLowerCase();
      if (lower === "s") {
        e.preventDefault();
        if (selectCanWriteWorkbench(store)) {
          void store.saveDraftExplicit(navigate);
        }
      } else if (lower === "b" && !e.shiftKey && !e.altKey) {
        const target = e.target as HTMLElement | null;
        const tag = target?.tagName;
        if (
          tag === "INPUT" ||
          tag === "TEXTAREA" ||
          target?.isContentEditable
        ) {
          return;
        }
        e.preventDefault();
        store.toggleSidebar();
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [enabled, navigate]);
}
