import type { SplitDirection } from "../../engine/workbenchHelpers";
import { selectActiveEp } from "../selectors";
import {
  createTabRuntime,
  persistIdeLayout,
  type WorkbenchGet,
  type WorkbenchSet,
} from "../runtime";
import type { WorkbenchActions } from "../types";

export type LayoutSliceActions = Pick<
  WorkbenchActions,
  | "setSidebarPanel"
  | "setSidebarCollapsed"
  | "toggleSidebar"
  | "openSidebarTo"
  | "setResponseCollapsed"
  | "toggleResponseCollapsed"
  | "toggleSplitDirection"
  | "setEnvDrawerOpen"
  | "setShowImport"
  | "setShowPublish"
  | "setShowCommands"
  | "setShowShortcuts"
  | "setImportTab"
  | "setImportMode"
  | "setImportCurlText"
  | "setImportJsonText"
  | "updatePublishForm"
  | "setPublishChannels"
  | "resolveConfirm"
  | "setReqTab"
  | "setResTab"
>;

export function createLayoutSlice(
  set: WorkbenchSet,
  get: WorkbenchGet,
): LayoutSliceActions {
  return {
    setSidebarPanel(panel) {
      if (panel === "env") {
        set({ envDrawerOpen: true });
        return;
      }
      set((prev) => {
        const next = { ...prev, activeSidebarPanel: panel };
        persistIdeLayout(next);
        return { activeSidebarPanel: panel };
      });
    },

    setSidebarCollapsed(collapsed) {
      set((prev) => {
        const next = { ...prev, sidebarCollapsed: collapsed };
        persistIdeLayout(next);
        return { sidebarCollapsed: collapsed };
      });
    },

    toggleSidebar() {
      get().setSidebarCollapsed(!get().sidebarCollapsed);
    },

    openSidebarTo(panel) {
      if (panel === "env") {
        set({ envDrawerOpen: true });
        return;
      }
      set((prev) => {
        const next = {
          ...prev,
          activeSidebarPanel: panel,
          sidebarCollapsed: false,
        };
        persistIdeLayout(next);
        return { activeSidebarPanel: panel, sidebarCollapsed: false };
      });
    },

    setResponseCollapsed(collapsed) {
      set((prev) => {
        const next = { ...prev, responseCollapsed: collapsed };
        persistIdeLayout(next);
        return { responseCollapsed: collapsed };
      });
    },

    toggleResponseCollapsed() {
      get().setResponseCollapsed(!get().responseCollapsed);
    },

    toggleSplitDirection() {
      set((prev) => {
        const responseSplitDir: SplitDirection =
          prev.responseSplitDir === "vertical" ? "horizontal" : "vertical";
        const next = { ...prev, responseSplitDir };
        persistIdeLayout(next);
        return { responseSplitDir };
      });
    },

    setEnvDrawerOpen(open) {
      set({ envDrawerOpen: open });
    },

    setShowImport(open) {
      set({ showImport: open });
    },

    setShowPublish(open) {
      set({ showPublish: open });
    },

    setShowCommands(open) {
      set({ showCommands: open });
    },

    setShowShortcuts(open) {
      set({ showShortcuts: open });
    },

    setImportTab(tab) {
      set({ importTab: tab });
    },

    setImportMode(mode) {
      set({ importMode: mode });
    },

    setImportCurlText(text) {
      set({ importCurlText: text });
    },

    setImportJsonText(text) {
      set({ importJsonText: text });
    },

    updatePublishForm(patch) {
      set((prev) => ({
        publishForm: { ...prev.publishForm, ...patch },
      }));
    },

    setPublishChannels(channels) {
      set({ publishChannels: channels });
    },

    resolveConfirm(ok) {
      const cur = get().confirmState;
      if (!cur) return;
      set({ confirmState: null });
      cur.resolve(ok);
    },

    setReqTab(tab) {
      const ep = selectActiveEp(get());
      const id = ep?.id;
      if (!id) return;
      set((prev) => ({
        tabRuntimeMap: {
          ...prev.tabRuntimeMap,
          [id]: {
            ...(prev.tabRuntimeMap[id] ?? createTabRuntime()),
            reqTab: tab,
          },
        },
      }));
    },

    setResTab(tab) {
      const ep = selectActiveEp(get());
      const id = ep?.id;
      if (!id) return;
      set((prev) => ({
        tabRuntimeMap: {
          ...prev.tabRuntimeMap,
          [id]: {
            ...(prev.tabRuntimeMap[id] ?? createTabRuntime()),
            resTab: tab,
          },
        },
      }));
    },

  };
}
