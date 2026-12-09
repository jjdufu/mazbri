import { create } from "zustand";
import { fetchSystemSettings } from "@/api/settings";
import type { SystemSettings } from "@/types/api";

export interface WatermarkState {
  visible: boolean;
  siteName: string;
  tenantGatewayUrl: string;
  loaded: boolean;
  setVisible: (visible: boolean) => void;
  toggleVisible: () => void;
  applySettings: (settings: SystemSettings) => void;
  loadFromServer: (force?: boolean) => Promise<SystemSettings | null>;
  reset: () => void;
}

function syncDocumentTitle(siteName: string): void {
  if (typeof document === "undefined") return;
  document.title = siteName.trim() || "mazbri";
}

export const useWatermarkStore = create<WatermarkState>((set, get) => ({
  visible: false,
  siteName: "",
  tenantGatewayUrl: "",
  loaded: false,
  setVisible: (visible: boolean) => {
    set({ visible });
  },
  toggleVisible: () => {
    set((state) => ({ visible: !state.visible }));
  },
  applySettings: (settings: SystemSettings) => {
    set((state) => {
      const nextSiteName =
        typeof settings.site_name === "string"
          ? settings.site_name
          : state.siteName;
      syncDocumentTitle(nextSiteName);
      return {
        visible:
          typeof settings.watermark_visible === "boolean"
            ? settings.watermark_visible
            : state.visible,
        siteName: nextSiteName,
        tenantGatewayUrl:
          typeof settings.tenant_gateway_url === "string"
            ? settings.tenant_gateway_url
            : state.tenantGatewayUrl,
        loaded: true,
      };
    });
  },
  loadFromServer: async (force = false) => {
    if (!force && get().loaded) {
      return null;
    }
    const settings = await fetchSystemSettings(force);
    get().applySettings(settings);
    return settings;
  },
  reset: () => {
    syncDocumentTitle("");
    set({
      visible: false,
      siteName: "",
      tenantGatewayUrl: "",
      loaded: false,
    });
  },
}));
