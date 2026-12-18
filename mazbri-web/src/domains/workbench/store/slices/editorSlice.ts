import { $t } from "@/locales";
import { type ConnectorEndpoint, uploadArtifact } from "@/api/upstream-connectors";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { isMaskedSecretValue } from "@/utils/originPinning";
import { showSuccessToast, showWarningToast } from "@/utils/ui/message-guard";
import {
  ensureEndpointAdapterFields,
  fileToBase64,
  mapToKv,
  normalizeMultipartPartList,
  normalizeWorkbenchEndpoint,
  setBodyEncoding,
} from "../../engine/workbenchHelpers";
import {
  selectActiveEp,
  selectActiveEpIdx,
  selectCanWriteWorkbench,
} from "../selectors";
import {
  composeUrlForState,
  createTabRuntime,
  flushActiveBuffersIntoEndpoints,
  kvBuffersForEndpoint,
  workbenchRuntime,
  type WorkbenchGet,
  type WorkbenchInternals,
  type WorkbenchSet,
} from "../runtime";
import type { WorkbenchActions, WorkbenchState } from "../types";

export type EditorSliceActions = Pick<
  WorkbenchActions,
  | "updateDraft"
  | "updateActiveEndpoint"
  | "updateEndpointAt"
  | "setHeaderRows"
  | "setQueryRows"
  | "setGqlVarRows"
  | "setGqlEnumRows"
  | "setUrlFocused"
  | "onUrlInput"
  | "onUrlBlur"
  | "applyCurlPaste"
  | "setConfigForm"
  | "setSupplierTimeoutMs"
  | "setSupplierTlsForm"
  | "setEndpointTlsForm"
  | "setEpAuthProfile"
  | "onCryptoProfileChange"
  | "onBodyEncodingChange"
  | "onAdapterQuickSelect"
  | "uploadArtifactFile"
  | "openEndpointTab"
  | "closeEndpointTab"
  | "switchEndpointByIndex"
  | "addEndpoint"
  | "duplicateEndpoint"
  | "deleteEndpoint"
  | "toggleEndpointGate"
>;

export function createEditorSlice(
  set: WorkbenchSet,
  get: WorkbenchGet,
  internals: WorkbenchInternals,
): EditorSliceActions {
  return {
    updateDraft(patch) {
      set((prev) => {
        if (!prev.draft) return prev;
        const nextDraft = { ...prev.draft, ...patch };
        const ep = selectActiveEp(prev);
        const nextUrl = prev.urlFocused
          ? prev.urlDraft
          : composeUrlForState(nextDraft, ep, prev.queryRows);
        return {
          draft: nextDraft,
          urlDraft: nextUrl,
          urlMissing: nextUrl.trim() ? false : prev.urlMissing,
        };
      });
      if ("upstream_url" in patch) {
        internals.runOriginPinningCheck();
      }
    },

    updateActiveEndpoint(updater) {
      const idx = selectActiveEpIdx(get());
      if (idx < 0) return;
      get().updateEndpointAt(idx, updater);
    },

    updateEndpointAt(index, updater) {
      const prevState = get();
      const target = prevState.endpoints[index];
      if (!target) return;
      const updated = updater({ ...target });
      const adapterChanged = updated.adapter !== target.adapter;
      const normalized = adapterChanged
        ? ensureEndpointAdapterFields({ ...updated })
        : updated;
      const nextEndpoints = [...prevState.endpoints];
      nextEndpoints[index] = normalized;
      const isActive = index === selectActiveEpIdx(prevState);

      const patch: Partial<WorkbenchState> = { endpoints: nextEndpoints };
      if (isActive && adapterChanged) {
        const kv = kvBuffersForEndpoint(normalized);
        patch.gqlVarRows = kv.gqlVarRows;
        patch.gqlEnumRows = kv.gqlEnumRows;
      }
      if (isActive && !prevState.urlFocused) {
        const nextUrl = composeUrlForState(
          prevState.draft,
          normalized,
          prevState.queryRows,
        );
        patch.urlDraft = nextUrl;
        if (nextUrl.trim()) patch.urlMissing = false;
      }
      set(patch);
      if (normalized.base_url !== target.base_url) {
        internals.runOriginPinningCheck();
      }
    },

    setHeaderRows(rows) {
      set({ headerRows: rows });
    },

    setQueryRows(rows) {
      set((prev) => {
        const ep = selectActiveEp(prev);
        const nextUrl = prev.urlFocused
          ? prev.urlDraft
          : composeUrlForState(prev.draft, ep, rows);
        return {
          queryRows: rows,
          urlDraft: nextUrl,
          urlMissing: nextUrl.trim() ? false : prev.urlMissing,
        };
      });
    },

    setGqlVarRows(rows) {
      set({ gqlVarRows: rows });
    },

    setGqlEnumRows(rows) {
      set({ gqlEnumRows: rows });
    },

    setUrlFocused(focused) {
      set({ urlFocused: focused });
    },

    onUrlInput(raw) {
      set((prev) => ({
        urlDraft: raw,
        urlMissing: raw.trim() ? false : prev.urlMissing,
      }));
      internals.applyRequestUrlToState(raw);
    },

    onUrlBlur() {
      const raw = get().urlDraft;
      internals.applyRequestUrlToState(raw);
      const state = get();
      const ep = selectActiveEp(state);
      const composed = composeUrlForState(state.draft, ep, state.queryRows);
      set({
        urlFocused: false,
        urlDraft: composed,
        urlMissing: composed.trim() ? false : state.urlMissing,
      });
    },

    applyCurlPaste(parsed) {
      const src = parsed.endpoints[0];
      const state = get();
      const idx = selectActiveEpIdx(state);
      const ep = selectActiveEp(state);
      if (!src || !state.draft || !ep || idx < 0) return;
      const nextDraft = parsed.upstream_url
        ? { ...state.draft, upstream_url: parsed.upstream_url }
        : state.draft;
      const nextEp: ConnectorEndpoint = {
        ...ep,
        method: src.method || ep.method,
        path: src.path || "/",
        headers: src.headers || {},
        query: src.query || {},
        ...(src.body !== undefined ? { body: src.body } : {}),
        ...(src.body_encoding ? { body_encoding: src.body_encoding } : {}),
        ...(src.body_content_type
          ? { body_content_type: src.body_content_type }
          : {}),
        ...(src.multipart_parts?.length
          ? { multipart_parts: normalizeMultipartPartList(src.multipart_parts) }
          : src.body_encoding && src.body_encoding !== "multipart"
            ? { multipart_parts: undefined }
            : {}),
      };
      if (src.body_encoding === "multipart") {
        nextEp.content_type = "";
        nextEp.crypto = null;
        if (nextEp.wrap && nextEp.wrap !== "none") nextEp.wrap = "none";
      }
      const nextEndpoints = [...state.endpoints];
      nextEndpoints[idx] = nextEp;
      const headerRows = mapToKv(nextEp.headers);
      const queryRows = mapToKv(nextEp.query);
      const urlDraft = composeUrlForState(nextDraft, nextEp, queryRows);
      set({
        draft: nextDraft,
        endpoints: nextEndpoints,
        headerRows,
        queryRows,
        urlDraft,
        urlMissing: urlDraft.trim() ? false : state.urlMissing,
      });
      internals.runOriginPinningCheck();
      showSuccessToast($t("upstreamConnector.pasteCurlOk"));
    },

    setConfigForm(updater) {
      const prevForm = get().configForm;
      const nextForm = updater(prevForm);
      const prevCleared = get().originClearedCredKeys;
      let nextCleared = prevCleared;
      if (prevCleared.length > 0) {
        const creds = nextForm.auth_flow.credentials;
        nextCleared = prevCleared.filter((k) => {
          const row = creds.find((item) => item.key.trim() === k);
          return (
            Boolean(row) &&
            (!row!.value.trim() || isMaskedSecretValue(row!.value))
          );
        });
      }
      set({ configForm: nextForm, originClearedCredKeys: nextCleared });
      if (nextForm.auth_flow.token_url !== prevForm.auth_flow.token_url) {
        internals.runOriginPinningCheck();
      }
    },

    setSupplierTimeoutMs(ms) {
      set({ supplierTimeoutMs: ms });
    },

    setSupplierTlsForm(form) {
      set({ supplierTlsForm: form });
    },

    setEndpointTlsForm(form) {
      set({ endpointTlsForm: form });
    },

    setEpAuthProfile(profile) {
      get().updateActiveEndpoint((ep) => ({
        ...ep,
        auth: {
          ...(ep.auth || {}),
          profile: profile === "inherit" ? "none" : profile,
        },
      }));
    },

    onCryptoProfileChange(value) {
      get().updateActiveEndpoint((ep) => ({
        ...ep,
        crypto: value,
      }));
    },

    onBodyEncodingChange(value) {
      const enc =
        value === "form" ||
        value === "multipart" ||
        value === "none" ||
        value === "json"
          ? value
          : "json";
      get().updateActiveEndpoint((ep) => {
        const nextEp = { ...ep };
        setBodyEncoding(nextEp, enc);
        return nextEp;
      });
    },

    onAdapterQuickSelect(adapter) {
      if (!selectCanWriteWorkbench()) return;
      get().updateActiveEndpoint((ep) => {
        const nextEp = { ...ep, adapter };
        ensureEndpointAdapterFields(nextEp);
        return nextEp;
      });
    },

    async uploadArtifactFile(file) {
      const ep = selectActiveEp(get());
      if (!ep) return;
      const targetEpId = ep.id;
      const seq = workbenchRuntime.sessionSeq;
      set({ uploadingArtifact: true });
      try {
        const content_base64 = await fileToBase64(file);
        const art = await uploadArtifact({
          artifact_type: "fds",
          name: file.name,
          content_base64,
        });
        if (seq !== workbenchRuntime.sessionSeq) return;
        set((state) => ({
          endpoints: state.endpoints.map((cur) =>
            cur.id === targetEpId ? { ...cur, artifact_id: art.id } : cur,
          ),
        }));
        showSuccessToast($t("upstreamConnector.artifactUploaded"));
      } catch (err) {
        if (!isMfaStepUpCancelled(err)) {
          throw err;
        }
      } finally {
        if (seq === workbenchRuntime.sessionSeq) {
          set({ uploadingArtifact: false });
        }
      }
    },

    openEndpointTab(epId) {
      const state = get();
      if (!epId || epId === state.activeTabId) return;
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(state);
      const targetEp =
        flushedEndpoints.find((ep) => ep.id === epId) ?? null;
      if (!targetEp) return;
      const nextOpenTabIds = state.openTabIds.includes(epId)
        ? state.openTabIds
        : [...state.openTabIds, epId];
      const nextTabRuntimeMap = state.tabRuntimeMap[epId]
        ? state.tabRuntimeMap
        : { ...state.tabRuntimeMap, [epId]: createTabRuntime() };
      const kv = kvBuffersForEndpoint(targetEp);
      const urlDraft = composeUrlForState(state.draft, targetEp, kv.queryRows);
      set({
        endpoints: flushedEndpoints,
        openTabIds: nextOpenTabIds,
        activeTabId: epId,
        tabRuntimeMap: nextTabRuntimeMap,
        ...kv,
        urlDraft,
        urlFocused: false,
        urlMissing: urlDraft.trim() ? false : state.urlMissing,
      });
    },

    closeEndpointTab(epId) {
      const state = get();
      const pos = state.openTabIds.indexOf(epId);
      if (pos < 0 || state.openTabIds.length <= 1) return;
      const nextTabs = state.openTabIds.filter((id) => id !== epId);
      if (state.activeTabId === epId) {
        const fallback = nextTabs[Math.max(0, pos - 1)] || nextTabs[0] || "";
        set({ openTabIds: nextTabs });
        if (fallback) get().openEndpointTab(fallback);
      } else {
        set({ openTabIds: nextTabs });
      }
    },

    switchEndpointByIndex(index) {
      const state = get();
      const ep = state.endpoints[index];
      if (!ep) return;
      let epId = ep.id;
      if (!epId) {
        epId = `ep-${index + 1}`;
        const nextEndpoints = [...state.endpoints];
        nextEndpoints[index] = { ...ep, id: epId };
        set({ endpoints: nextEndpoints });
      }
      get().openEndpointTab(epId);
    },

    addEndpoint(defaultTag = "") {
      if (!selectCanWriteWorkbench()) return;
      const state = get();
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(state);
      const created = normalizeWorkbenchEndpoint(
        {
          id: `ep-${Date.now().toString(36)}`,
          name: "",
          method: "POST",
          path: "",
          adapter: "http_json",
          body_content_type: "json",
          body_encoding: "json",
          body: {},
          wrap: "method_biz_content",
          assertions: [],
          captures: [],
          gate: true,
          ...(defaultTag.trim() ? { tag: defaultTag.trim() } : {}),
        },
        flushedEndpoints.length,
      );
      set({ endpoints: [...flushedEndpoints, created] });
      if (created.id) {
        get().openEndpointTab(created.id);
      }
    },

    duplicateEndpoint(index) {
      if (!selectCanWriteWorkbench()) return;
      const state = get();
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(state);
      const src = flushedEndpoints[index];
      if (!src) return;
      const cloned: ConnectorEndpoint = normalizeWorkbenchEndpoint(
        {
          ...(JSON.parse(JSON.stringify(src)) as ConnectorEndpoint),
          id: `ep-${Date.now().toString(36)}`,
          name: `${src.name || "endpoint"}-copy`,
        },
        index + 1,
      );
      const nextEndpoints = [...flushedEndpoints];
      nextEndpoints.splice(index + 1, 0, cloned);
      set({ endpoints: nextEndpoints });
      if (cloned.id) {
        get().openEndpointTab(cloned.id);
      }
    },

    deleteEndpoint(index) {
      if (!selectCanWriteWorkbench()) return;
      const state = get();
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(state);
      if (flushedEndpoints.length <= 1) {
        showWarningToast($t("upstreamConnector.keepOneEndpoint"));
        return;
      }
      const victim = flushedEndpoints[index];
      const victimId = victim?.id || "";
      const nextEndpoints = flushedEndpoints.filter((_, i) => i !== index);
      const nextRuntimeMap = { ...state.tabRuntimeMap };
      if (victimId) {
        workbenchRuntime.tabAbortControllers.get(victimId)?.abort();
        workbenchRuntime.tabAbortControllers.delete(victimId);
        delete nextRuntimeMap[victimId];
      }
      let nextOpenTabIds = victimId
        ? state.openTabIds.filter((id) => id !== victimId)
        : [...state.openTabIds];
      if (!nextOpenTabIds.length && nextEndpoints[0]?.id) {
        nextOpenTabIds = [nextEndpoints[0].id];
      }
      const needSwitch =
        !state.activeTabId ||
        !nextEndpoints.some((e) => e.id === state.activeTabId);
      const nextActiveId = needSwitch
        ? nextOpenTabIds[0] || nextEndpoints[0]?.id || ""
        : state.activeTabId;
      const nextActiveEp =
        nextEndpoints.find((e) => e.id === nextActiveId) ??
        nextEndpoints[0] ??
        null;
      const kv = needSwitch ? kvBuffersForEndpoint(nextActiveEp) : null;
      const nextUrl =
        needSwitch && kv
          ? composeUrlForState(state.draft, nextActiveEp, kv.queryRows)
          : state.urlDraft;
      set({
        endpoints: nextEndpoints,
        tabRuntimeMap: nextRuntimeMap,
        openTabIds: nextOpenTabIds,
        activeTabId: nextActiveId,
        ...(kv || {}),
        urlDraft: nextUrl,
      });
    },

    toggleEndpointGate(index) {
      if (!selectCanWriteWorkbench()) return;
      get().updateEndpointAt(index, (ep) => ({
        ...ep,
        gate: ep.gate === false,
      }));
    },

  };
}
