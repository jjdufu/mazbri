import { $t } from "@/locales";
import { downloadBinary } from "@/utils/archive";
import { showSuccessToast } from "@/utils/ui/message-guard";
import {
  createNamedEnv,
  exportWorkbenchEnvJson,
  importWorkbenchEnvJson,
} from "../../engine/workbenchHelpers";
import { selectActiveEp, selectCanWriteWorkbench } from "../selectors";
import {
  createTabRuntime,
  type WorkbenchGet,
  type WorkbenchSet,
} from "../runtime";
import type { WorkbenchActions } from "../types";

export type EnvHistorySliceActions = Pick<
  WorkbenchActions,
  | "setEnvState"
  | "setActiveEnv"
  | "addNamedEnv"
  | "deleteNamedEnv"
  | "exportEnvToFile"
  | "importEnvFromText"
  | "clearCapturedVars"
  | "removeCapturedVar"
  | "selectHistoryRun"
>;

export function createEnvHistorySlice(
  set: WorkbenchSet,
  get: WorkbenchGet,
): EnvHistorySliceActions {
  return {
    setEnvState(updater) {
      set((prev) => ({ envState: updater(prev.envState) }));
    },

    setActiveEnv(id) {
      set((prev) => ({
        envState: { ...prev.envState, activeEnvId: id || null },
      }));
    },

    addNamedEnv(name) {
      if (!selectCanWriteWorkbench()) return;
      const created = createNamedEnv(name);
      set((prev) => ({
        envState: {
          ...prev.envState,
          environments: [...prev.envState.environments, created],
          activeEnvId: created.id,
        },
      }));
    },

    deleteNamedEnv(id) {
      if (!selectCanWriteWorkbench()) return;
      set((prev) => {
        const environments = prev.envState.environments.filter(
          (e) => e.id !== id,
        );
        const activeEnvId =
          prev.envState.activeEnvId === id
            ? (environments[0]?.id ?? null)
            : prev.envState.activeEnvId;
        return {
          envState: {
            ...prev.envState,
            environments,
            activeEnvId,
          },
        };
      });
    },

    exportEnvToFile() {
      if (!selectCanWriteWorkbench()) return;
      const state = get();
      const doc = exportWorkbenchEnvJson(state.envState, state.draft?.name);
      downloadBinary(
        `${state.draft?.name || "workbench"}.env.json`,
        JSON.stringify(doc, null, 2),
        "application/json",
      );
    },

    importEnvFromText(rawText) {
      if (!selectCanWriteWorkbench()) return;
      const next = importWorkbenchEnvJson(rawText, get().envState);
      set({ envState: next });
      showSuccessToast($t("upstreamConnector.envImportOk"));
    },

    clearCapturedVars() {
      set({ capturedVars: {} });
    },

    removeCapturedVar(name) {
      set((prev) => {
        const next = { ...prev.capturedVars };
        delete next[name];
        return { capturedVars: next };
      });
    },

    selectHistoryRun(run) {
      const state = get();
      const ep = state.endpoints.find(
        (e) =>
          run.endpoint_key &&
          (e.id === run.endpoint_key ||
            e.name === run.endpoint_key ||
            e.path === run.endpoint_key),
      );
      const targetId = ep?.id || selectActiveEp(state)?.id || "";
      if (ep?.id && ep.id !== state.activeTabId) {
        get().openEndpointTab(ep.id);
      }
      if (targetId) {
        set((prev) => ({
          responseCollapsed: false,
          tabRuntimeMap: {
            ...prev.tabRuntimeMap,
            [targetId]: {
              ...(prev.tabRuntimeMap[targetId] ?? createTabRuntime()),
              lastRun: run,
            },
          },
        }));
      } else {
        set({ responseCollapsed: false });
      }
    },

  };
}
