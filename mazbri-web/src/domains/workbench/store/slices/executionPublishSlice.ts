import { $t } from "@/locales";
import { downloadBinary } from "@/utils/archive";
import {
  type AssertionSpec,
  type ConnectorDraft,
  type ConnectorEndpoint,
  type ConnectorRun,
  exportPostman,
  liveRun,
  publishDraft,
  runDraft,
  transformPreview,
} from "@/api/upstream-connectors";
import { copyWithFeedback } from "@/utils/ui/copy-feedback";
import {
  showErrorToast,
  showInfoToast,
  showSuccessToast,
  showWarningToast,
} from "@/utils/ui/message-guard";
import { isHttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  WRITE_METHODS,
  applyEnv,
  autoChannelsFromEndpoints,
  buildCurl,
  isPersistedDraftId,
  mergeImportedEndpoints,
  normalizeWorkbenchEndpoint,
  parseCurl,
  parseOpenApiDocument,
  parsePostmanCollection,
  type ParsedImport,
} from "../../engine/workbenchHelpers";
import {
  buildDraftSnapshotFromState,
  selectActiveEp,
  selectCanWriteWorkbench,
  selectRuntimeEnvMap,
  selectUnresolvedAll,
  selectUnresolvedRun,
} from "../selectors";
import {
  RUN_HTTP,
  buildLocalBlankDraft,
  buildPassedGateSigMap,
  composeUrlForState,
  createTabRuntime,
  flushActiveBuffersIntoEndpoints,
  isRunCancelled,
  kvBuffersForEndpoint,
  syncRouteForDraft,
  workbenchRuntime,
  type WorkbenchGet,
  type WorkbenchInternals,
  type WorkbenchSet,
} from "../runtime";
import type { WorkbenchActions } from "../types";

export type ExecutionPublishSliceActions = Pick<
  WorkbenchActions,
  | "doRun"
  | "doLiveRun"
  | "doTransformPreview"
  | "abortActiveRun"
  | "abortAllRuns"
  | "copyCurl"
  | "doImport"
  | "doExport"
  | "openPublish"
  | "doPublish"
>;

export function createExecutionPublishSlice(
  set: WorkbenchSet,
  get: WorkbenchGet,
  internals: WorkbenchInternals,
): ExecutionPublishSliceActions {
  return {
    async doRun(mode, focusUrl) {
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(get());
      set({ endpoints: flushedEndpoints });
      const state = get();
      const ep = selectActiveEp(state);
      if (!state.draft || !ep || !ep.id) return;
      if (internals.localSendBlock(focusUrl)) return;
      if (internals.blockIfOriginCredsMissing()) return;
      if (internals.blockIfUnresolved(selectUnresolvedRun(state))) return;

      const method = (ep.method || "GET").toUpperCase();
      if (mode === "business" && WRITE_METHODS.has(method)) {
        const ok = await internals.requestConfirm({
          title: $t("upstreamConnector.writeConfirmTitle"),
          description: $t("upstreamConnector.writeConfirmMsg"),
          confirmLabel: $t("common.actions.confirm"),
          danger: true,
        });
        if (!ok) return;
      }

      const tlsMsgs = internals.tlsIssuesAll();
      if (tlsMsgs.length) {
        showWarningToast(tlsMsgs[0]!);
        return;
      }

      const epId = ep.id;
      const { signal, gen } = internals.beginTabRun(epId);
      try {
        if (!internals.appliedRequest()) return;
        const curState = get();
        const curDraft = curState.draft;
        const curEp = selectActiveEp(curState);
        if (!curDraft || !curEp) return;
        const persistedId = isPersistedDraftId(curDraft.id)
          ? curDraft.id
          : null;
        const r = await runDraft(
          persistedId,
          {
            mode,
            endpoint_id: epId,
            assertions: curEp.assertions as AssertionSpec[],
            env_id: curState.envState.activeEnvId,
            captures: curState.capturedVars,
            draft_snapshot: buildDraftSnapshotFromState(curState),
          },
          { signal, ...RUN_HTTP },
        );

        if (!persistedId && r.id && !workbenchRuntime.ephemeralRunIds.includes(r.id)) {
          workbenchRuntime.ephemeralRunIds = [...workbenchRuntime.ephemeralRunIds, r.id];
        }

        set((prev) => {
          const nextCaptured = r.response_preview?.captured
            ? { ...prev.capturedVars, ...r.response_preview.captured }
            : prev.capturedVars;
          const nextDraft =
            Array.isArray(r.gate) && prev.draft
              ? { ...prev.draft, gate: r.gate }
              : prev.draft;
          return {
            draft: nextDraft,
            capturedVars: nextCaptured,
            runs: [r, ...prev.runs].slice(0, 50),
            tabRuntimeMap: {
              ...prev.tabRuntimeMap,
              [epId]: {
                ...(prev.tabRuntimeMap[epId] ?? createTabRuntime()),
                lastRun: r,
              },
            },
          };
        });

        if (Array.isArray(r.gate)) {
          const nextMap = buildPassedGateSigMap(get(), r.gate);
          set({ passedStaticSigMap: nextMap });
        } else if (persistedId) {
          await internals.refreshGate();
        }

        if (r.ok) {
          showSuccessToast($t("upstreamConnector.runOk"));
        } else {
          showErrorToast(
            r.error_message || r.error_code || $t("upstreamConnector.runFail"),
          );
        }
      } catch (err) {
        if (isRunCancelled(err)) {
          showInfoToast($t("upstreamConnector.runCancelled"));
          return;
        }
        showErrorToast(
          isHttpError(err) ? err.message : $t("upstreamConnector.runFail"),
        );
      } finally {
        internals.finishTabRun(epId, gen);
      }
    },

    async doLiveRun() {
      const state = get();
      const ep = selectActiveEp(state);
      const supplierId = state.draft?.linked_supplier_id;
      if (!supplierId || !ep || !ep.id) return;
      const method = (ep.method || "GET").toUpperCase();
      if (WRITE_METHODS.has(method)) {
        const ok = await internals.requestConfirm({
          title: $t("upstreamConnector.writeConfirmTitle"),
          description: $t("upstreamConnector.writeConfirmMsg"),
          confirmLabel: $t("common.actions.confirm"),
          danger: true,
        });
        if (!ok) return;
      }
      const flushed = flushActiveBuffersIntoEndpoints(state);
      set({ endpoints: flushed });
      const epId = ep.id;
      const channelCode = autoChannelsFromEndpoints(flushed).find(
        (c) => c.endpoint_id === epId,
      )?.channel_code;
      if (!channelCode) return;

      const { signal, gen } = internals.beginTabRun(epId);
      try {
        const latestEp = selectActiveEp(get());
        const r = await liveRun(
          supplierId,
          { channel_code: channelCode, payload: latestEp?.body ?? {} },
          { signal, ...RUN_HTTP },
        );
        set((prev) => ({
          runs: [r, ...prev.runs].slice(0, 50),
          tabRuntimeMap: {
            ...prev.tabRuntimeMap,
            [epId]: {
              ...(prev.tabRuntimeMap[epId] ?? createTabRuntime()),
              lastRun: r,
            },
          },
        }));
        if (r.ok) {
          showSuccessToast($t("upstreamConnector.runOk"));
        } else {
          showErrorToast(
            r.error_message || r.error_code || $t("upstreamConnector.runFail"),
          );
        }
      } catch (err) {
        if (isRunCancelled(err)) {
          showInfoToast($t("upstreamConnector.runCancelled"));
          return;
        }
        showErrorToast(
          isHttpError(err) ? err.message : $t("upstreamConnector.runFail"),
        );
      } finally {
        internals.finishTabRun(epId, gen);
      }
    },

    async doTransformPreview() {
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(get());
      set({ endpoints: flushedEndpoints });
      const state = get();
      const ep = selectActiveEp(state);
      if (!state.draft || !ep || !ep.id) return;
      if (internals.blockIfOriginCredsMissing()) return;
      if (internals.blockIfUnresolved(selectUnresolvedRun(state))) return;
      const tlsMsgs = internals.tlsIssuesAll();
      if (tlsMsgs.length) {
        showWarningToast(tlsMsgs[0]!);
        return;
      }

      const epId = ep.id;
      const { signal, gen } = internals.beginTabRun(epId);
      try {
        const flushed = flushActiveBuffersIntoEndpoints(get());
        set({ endpoints: flushed });
        const curState = get();
        const curDraft = curState.draft!;
        const persistedId = isPersistedDraftId(curDraft.id)
          ? curDraft.id
          : null;
        const r = await transformPreview(
          persistedId,
          {
            endpoint_id: epId,
            env_id: curState.envState.activeEnvId,
            captures: curState.capturedVars,
            draft_snapshot: buildDraftSnapshotFromState(curState),
          },
          { signal, ...RUN_HTTP },
        );
        const previewRun: ConnectorRun = {
          id: "preview",
          mode: "transform_preview",
          ok: r.ok,
          latency_ms: 0,
          stages: r.stages || [],
          assertions: [],
          created_at: new Date().toISOString(),
        };
        set((prev) => ({
          tabRuntimeMap: {
            ...prev.tabRuntimeMap,
            [epId]: {
              ...(prev.tabRuntimeMap[epId] ?? createTabRuntime()),
              lastRun: previewRun,
              resTab: "pipeline",
            },
          },
        }));
      } catch (err) {
        if (isRunCancelled(err)) {
          showInfoToast($t("upstreamConnector.runCancelled"));
          return;
        }
        const message = isHttpError(err)
          ? err.message
          : $t("upstreamConnector.runFail");
        const errorRun: ConnectorRun = {
          id: "preview-error",
          mode: "transform_preview",
          ok: false,
          latency_ms: 0,
          stages: [],
          assertions: [],
          error_code: "TRANSFORM_PREVIEW_FAILED",
          error_message: message,
          created_at: new Date().toISOString(),
        };
        set((prev) => ({
          tabRuntimeMap: {
            ...prev.tabRuntimeMap,
            [epId]: {
              ...(prev.tabRuntimeMap[epId] ?? createTabRuntime()),
              lastRun: errorRun,
            },
          },
        }));
        showErrorToast(message);
      } finally {
        internals.finishTabRun(epId, gen);
      }
    },

    abortActiveRun() {
      const id = selectActiveEp(get())?.id;
      if (!id) return;
      workbenchRuntime.tabAbortControllers.get(id)?.abort();
    },

    abortAllRuns() {
      for (const ac of workbenchRuntime.tabAbortControllers.values()) {
        ac.abort();
      }
      workbenchRuntime.tabAbortControllers.clear();
    },

    async copyCurl() {
      const req = internals.appliedRequest();
      const state = get();
      if (!req || !state.draft) return;
      const ep = selectActiveEp(state);
      const base = (ep?.base_url || "").trim() || state.draft.upstream_url;
      const text = buildCurl({
        baseUrl: applyEnv(base, selectRuntimeEnvMap(state)),
        method: req.method,
        path: req.path,
        headers: req.headers,
        query: req.query,
        body: req.body,
        bodyEncoding: req.bodyEncoding,
        multipartParts: req.multipartParts,
      });
      await copyWithFeedback(text);
    },

    async doImport(navigate) {
      if (!selectCanWriteWorkbench()) return;
      if (navigate) workbenchRuntime.lastNavigate = navigate;
      set({ importing: true });
      try {
        const state = get();
        let parsed: ParsedImport;
        if (state.importTab === "curl") {
          parsed = parseCurl(state.importCurlText);
        } else if (state.importTab === "postman") {
          parsed = parsePostmanCollection(JSON.parse(state.importJsonText));
        } else {
          parsed = parseOpenApiDocument(JSON.parse(state.importJsonText));
        }

        if (state.importMode === "merge" && state.draft) {
          const mergedEndpoints = mergeImportedEndpoints(
            state.endpoints,
            parsed.endpoints,
          ).map((ep, i) => normalizeWorkbenchEndpoint(ep, i));
          const nextDraft: ConnectorDraft = {
            ...state.draft,
            ...(parsed.upstream_url && !state.draft.upstream_url.trim()
              ? { upstream_url: parsed.upstream_url }
              : {}),
            ...(parsed.name &&
            (!state.draft.name.trim() ||
              state.draft.name === $t("upstreamConnector.untitledName"))
              ? { name: parsed.name }
              : {}),
          };
          set({
            draft: nextDraft,
            endpoints: mergedEndpoints,
            showImport: false,
          });
          showSuccessToast(
            $t("upstreamConnector.importedMerge", {
              n: parsed.endpoints.length,
            }),
          );
          return;
        }

        if (!(await get().confirmDiscardIfDirty())) {
          return;
        }
        const blank = buildLocalBlankDraft();
        set({ showImport: false });
        await internals.openSession(blank, undefined, { navigate, isEditMode: false });

        const curDraft = get().draft;
        if (curDraft) {
          const importedEndpoints = (parsed.endpoints || []).map((ep, i) =>
            normalizeWorkbenchEndpoint(ep as ConnectorEndpoint, i),
          );
          const firstEp = importedEndpoints[0] ?? null;
          const firstId = firstEp?.id || "";
          const nextDraft: ConnectorDraft = {
            ...curDraft,
            name: parsed.name || "Imported",
            upstream_url: parsed.upstream_url || "",
          };
          const kv = kvBuffersForEndpoint(firstEp);
          const urlDraft = composeUrlForState(nextDraft, firstEp, kv.queryRows);
          set({
            draft: nextDraft,
            endpoints: importedEndpoints,
            openTabIds: firstId ? [firstId] : [],
            activeTabId: firstId,
            ...kv,
            urlDraft,
          });
        }
        showSuccessToast($t("upstreamConnector.imported"));
      } catch (e) {
        showErrorToast((e as Error)?.message || "Import failed");
      } finally {
        set({ importing: false });
      }
    },

    async doExport(navigate) {
      if (!selectCanWriteWorkbench() || !get().draft) return;
      try {
        await get().saveDraft({ silent: true, navigate });
      } catch (err) {
        if (isMfaStepUpCancelled(err)) return;
        showErrorToast($t("upstreamConnector.saveDraftFailed"));
        return;
      }
      const curDraft = get().draft;
      if (!curDraft) return;
      try {
        const col = await exportPostman(curDraft.id);
        downloadBinary(
          `${curDraft.name || "connector"}.postman.json`,
          JSON.stringify(col, null, 2),
          "application/json",
        );
      } catch (err) {
        if (!isMfaStepUpCancelled(err)) {
          throw err;
        }
      }
    },

    async openPublish(navigate) {
      if (!selectCanWriteWorkbench()) return;
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(get());
      set({ endpoints: flushedEndpoints });
      if (internals.blockIfOriginCredsMissing()) return;
      if (internals.blockIfUnresolved(selectUnresolvedAll(get()))) return;

      const cryptoMsgs = internals.cryptoIssuesOnEndpoints();
      if (cryptoMsgs.length) {
        showWarningToast(cryptoMsgs[0]!);
        return;
      }

      set((prev) => ({
        publishResult: null,
        publishChannels: autoChannelsFromEndpoints(prev.endpoints),
        publishForm: prev.draft?.name
          ? { ...prev.publishForm, supplier_name: prev.draft.name }
          : prev.publishForm,
      }));

      try {
        await get().saveDraft({ silent: true, navigate });
      } catch (err) {
        if (isMfaStepUpCancelled(err)) return;
        showErrorToast($t("upstreamConnector.saveDraftFailed"));
        return;
      }
      set({ showPublish: true });
    },

    async doPublish(navigate) {
      const flushedEndpoints = flushActiveBuffersIntoEndpoints(get());
      set({ endpoints: flushedEndpoints });
      const state = get();
      if (!selectCanWriteWorkbench() || !state.draft) return;
      if (internals.blockIfOriginCredsMissing()) return;
      if (internals.blockIfUnresolved(selectUnresolvedAll(state))) return;
      const cryptoMsgs = internals.cryptoIssuesOnEndpoints();
      if (cryptoMsgs.length) {
        showWarningToast(cryptoMsgs[0]!);
        return;
      }
      if (!state.draft.name.trim() || !state.draft.upstream_url.trim()) {
        showWarningToast($t("upstreamConnector.fieldsRequired"));
        return;
      }
      if (
        !state.publishForm.supplier_code.trim() ||
        !state.publishForm.supplier_name.trim()
      ) {
        showWarningToast($t("upstreamConnector.publishFieldsRequired"));
        return;
      }

      set({ publishing: true, publishResult: null });
      try {
        try {
          await get().saveDraft({ silent: true, navigate });
        } catch (err) {
          if (isMfaStepUpCancelled(err)) return;
          showErrorToast($t("upstreamConnector.saveDraftFailed"));
          return;
        }
        const curState = get();
        const curDraft = curState.draft!;
        const pf = curState.publishForm;
        const r = await publishDraft(curDraft.id, {
          mode: pf.mode,
          supplier: {
            supplier_code: pf.supplier_code,
            name: pf.supplier_name,
            status: "active",
          },
          channels:
            pf.mode === "supplier_only"
              ? undefined
              : curState.publishChannels.map((c) => ({
                  endpoint_id: c.endpoint_id,
                  channel_code: c.channel_code,
                  name: c.name,
                  path_prefix: c.path_prefix,
                  cost_price: c.cost_price,
                  qps_limit: c.qps_limit,
                })),
          route:
            pf.mode === "full_onboarding"
              ? {
                  product_ref: { product_id: pf.product_id },
                  priority: 100,
                  weight: 100,
                }
              : undefined,
          options: {
            force: {
              force_publish: pf.force_publish,
              force_reason: pf.force_reason || null,
            },
            fail_if_route_exists: true,
          },
          comment: pf.comment,
        });

        set({ publishResult: r });
        showSuccessToast($t("upstreamConnector.publishOk"));
        if (r.supplier_id) {
          set((prev) =>
            prev.draft
              ? {
                  draft: { ...prev.draft, linked_supplier_id: r.supplier_id },
                  isEditMode: true,
                }
              : prev,
          );
          const updatedDraft = get().draft;
          if (updatedDraft) {
            syncRouteForDraft(updatedDraft, navigate);
          }
        }
      } catch (err) {
        if (isMfaStepUpCancelled(err)) return;
        if (!isHttpError(err)) {
          showErrorToast(
            err instanceof Error && err.message ? err.message : String(err),
          );
        }
      } finally {
        set({ publishing: false });
      }
    },

  };
}
