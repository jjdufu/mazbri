import { create } from "zustand";
import { registerWorkbenchResetHandler } from "@/stores/auth";
import { createInitialState, createWorkbenchInternals } from "./runtime";
import { createEditorSlice } from "./slices/editorSlice";
import { createEnvHistorySlice } from "./slices/envHistorySlice";
import { createExecutionPublishSlice } from "./slices/executionPublishSlice";
import { createLayoutSlice } from "./slices/layoutSlice";
import { createSessionSlice } from "./slices/sessionSlice";
import type { WorkbenchStore } from "./types";

export const useWorkbenchStore = create<WorkbenchStore>()((set, get) => {
  const internals = createWorkbenchInternals(set, get);
  return {
    ...createInitialState(),
    ...createLayoutSlice(set, get),
    ...createEditorSlice(set, get, internals),
    ...createEnvHistorySlice(set, get),
    ...createSessionSlice(set, get, internals),
    ...createExecutionPublishSlice(set, get, internals),
  };
});

registerWorkbenchResetHandler(() => {
  useWorkbenchStore.getState().resetStore();
});
