import { $t } from "@/locales";
import {
  type ConnectorDraft,
  createDraft,
  draftFromSupplier,
  getDraft,
  listDrafts,
  previewDraftFromSupplier,
  updateDraft,
} from "@/api/upstream-connectors";
import { fetchSupplierById, fetchSuppliers } from "@/api/supplier";
import { resolveUpstreamType } from "@/domains/upstream-supply/supplier-form";
import {
  showErrorToast,
  showSuccessToast,
  showWarningToast,
} from "@/utils/ui/message-guard";
import { isHttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import {
  CODE_FREE_UPSTREAM_TYPE,
  genSessionCode,
  isPersistedDraftId,
  tlsSpecToForm,
} from "../../engine/workbenchHelpers";
import {
  buildDraftSnapshotFromState,
  computeSnapshotSig,
  selectActiveEp,
  selectCanWriteWorkbench,
  selectDirty,
} from "../selectors";
import {
  buildLocalBlankDraft,
  buildPassedGateSigMap,
  captureOriginBaselineFrom,
  createInitialState,
  flushActiveBuffersIntoEndpoints,
  isRunCancelled,
  leaveForMicroservice,
  parseApiConfig,
  syncRouteForDraft,
  workbenchRuntime,
  type WorkbenchGet,
  type WorkbenchInternals,
  type WorkbenchSet,
} from "../runtime";
import type { WorkbenchActions, WorkbenchState } from "../types";

export type SessionSliceActions = Pick<
  WorkbenchActions,
  | "refreshSwitcherOptions"
  | "bootstrap"
  | "createBlankSession"
  | "switchToDraft"
  | "switchToSupplier"
  | "saveDraft"
  | "saveDraftExplicit"
  | "resyncFromLiveSupplier"
  | "confirmDiscardIfDirty"
  | "resetStore"
>;

export function createSessionSlice(
  set: WorkbenchSet,
  get: WorkbenchGet,
  internals: WorkbenchInternals,
): SessionSliceActions {
  return {
    async refreshSwitcherOptions() {
      set({ switcherLoading: true });
      try {
        const [draftRes, supRes] = await Promise.allSettled([
          listDrafts({ page: 1, page_size: 30 }),
          fetchSuppliers({ page: 1, page_size: 50 }),
        ]);
        const patch: Partial<WorkbenchState> = {};
        if (draftRes.status === "fulfilled") {
          patch.recentDrafts = draftRes.value.drafts || [];
        }
        if (supRes.status === "fulfilled") {
          patch.transparentSuppliers = (supRes.value.suppliers || []).filter(
            (s) => resolveUpstreamType(s) !== "microservice",
          );
        }
        set(patch);
      } finally {
        set({ switcherLoading: false });
      }
    },

    async bootstrap(params, navigate) {
      workbenchRuntime.lastNavigate = navigate;
      const canWrite = selectCanWriteWorkbench();
      try {
        await internals.runLatestSession(async (signal, isLatest) => {
          const supplierId = (params.supplierId || "").trim();
          const sessionId = (params.sessionId || "").trim();

          if (supplierId) {
            const sup = await fetchSupplierById(supplierId, signal);
            if (!isLatest()) return;
            if (resolveUpstreamType(sup) === "microservice") {
              leaveForMicroservice(supplierId, navigate);
              return;
            }
            const d = canWrite
              ? await draftFromSupplier(supplierId, { signal })
              : await previewDraftFromSupplier(supplierId, { signal });
            if (!isLatest()) return;
            await internals.openSession(d, sup, {
              signal,
              isLatest,
              navigate,
              isEditMode: true,
            });
            return;
          }

          if (sessionId) {
            const d = await getDraft(sessionId, { signal });
            if (!isLatest()) return;
            await internals.openSession(d, undefined, {
              signal,
              isLatest,
              navigate,
              isEditMode: Boolean(d.linked_supplier_id),
            });
            return;
          }

          if (!canWrite) {
            set({ draft: null, isEditMode: false });
            void get().refreshSwitcherOptions();
            return;
          }

          await internals.openSession(buildLocalBlankDraft(), undefined, {
            signal,
            isLatest,
            navigate,
            isEditMode: false,
          });
        });
      } catch (e) {
        if (isRunCancelled(e)) return;
        set({ draft: null });
        showErrorToast(
          (e as Error)?.message || $t("upstreamConnector.bootstrapFailed"),
        );
      }
    },

    async createBlankSession(navigate) {
      if (!selectCanWriteWorkbench()) return;
      if (!(await get().confirmDiscardIfDirty())) return;
      if (navigate) workbenchRuntime.lastNavigate = navigate;
      workbenchRuntime.sessionAbortController?.abort();
      workbenchRuntime.sessionSeq += 1;
      await internals.openSession(buildLocalBlankDraft(), undefined, {
        navigate,
        isEditMode: false,
      });
    },

    async switchToDraft(draftId, navigate) {
      if (!draftId || draftId === get().draft?.id) return;
      if (!(await get().confirmDiscardIfDirty())) return;
      if (navigate) workbenchRuntime.lastNavigate = navigate;
      try {
        await internals.runLatestSession(async (signal, isLatest) => {
          const d = await getDraft(draftId, { signal });
          if (!isLatest()) return;
          await internals.openSession(d, undefined, {
            signal,
            isLatest,
            navigate,
            isEditMode: Boolean(d.linked_supplier_id),
          });
        });
      } catch (e) {
        if (isRunCancelled(e)) return;
        showErrorToast(
          (e as Error)?.message || $t("upstreamConnector.bootstrapFailed"),
        );
      }
    },

    async switchToSupplier(supplierId, navigate) {
      if (!supplierId || supplierId === get().draft?.linked_supplier_id) return;
      if (!(await get().confirmDiscardIfDirty())) return;
      if (navigate) workbenchRuntime.lastNavigate = navigate;
      const canWrite = selectCanWriteWorkbench();
      try {
        await internals.runLatestSession(async (signal, isLatest) => {
          const sup = await fetchSupplierById(supplierId, signal);
          if (!isLatest()) return;
          if (resolveUpstreamType(sup) === "microservice") {
            leaveForMicroservice(supplierId, navigate);
            return;
          }
          const d = canWrite
            ? await draftFromSupplier(supplierId, { signal })
            : await previewDraftFromSupplier(supplierId, { signal });
          if (!isLatest()) return;
          await internals.openSession(d, sup, {
            signal,
            isLatest,
            navigate,
            isEditMode: true,
          });
        });
      } catch (e) {
        if (isRunCancelled(e)) return;
        showErrorToast(
          (e as Error)?.message || $t("upstreamConnector.bootstrapFailed"),
        );
      }
    },

    async saveDraft(opts) {
      if (opts?.navigate) workbenchRuntime.lastNavigate = opts.navigate;
      if (!selectCanWriteWorkbench() || !get().draft || get().saving) return;
      if (internals.blockIfOriginCredsMissing()) {
        set({ saveError: true });
        throw new Error($t("upstreamConnector.originChangedCredRequired"));
      }
      const tlsMsgs = internals.tlsIssuesAll();
      if (tlsMsgs.length) {
        if (!opts?.silent) showWarningToast(tlsMsgs[0]!);
        set({ saveError: true });
        throw new Error(tlsMsgs[0]);
      }
      const seq = workbenchRuntime.sessionSeq;
      set({ saving: true });
      try {
        const flushedEndpoints = flushActiveBuffersIntoEndpoints(get());
        set({ endpoints: flushedEndpoints });
        const curState = get();
        const curDraft = curState.draft!;
        const body = buildDraftSnapshotFromState(curState);
        const reqOpts = { showErrorMessage: !opts?.silent };

        const updated = isPersistedDraftId(curDraft.id)
          ? await updateDraft(curDraft.id, body, reqOpts)
          : await createDraft(
              {
                draft_code: curDraft.draft_code || genSessionCode(),
                name: body.name || $t("upstreamConnector.untitledName"),
                upstream_type: CODE_FREE_UPSTREAM_TYPE,
                upstream_url: body.upstream_url,
                config: body.config,
                endpoints: body.endpoints,
                workbench_env: body.workbench_env,
                source: "manual",
                claim_run_ids: workbenchRuntime.ephemeralRunIds,
              },
              reqOpts,
            );

        if (seq !== workbenchRuntime.sessionSeq) return;
        workbenchRuntime.ephemeralRunIds = [];
        const latestEndpoints = [...get().endpoints];
        if (Array.isArray(updated.endpoints)) {
          updated.endpoints.forEach((srvEp, i) => {
            if (latestEndpoints[i]) {
              latestEndpoints[i] = {
                ...latestEndpoints[i]!,
                tls: srvEp.tls ?? undefined,
              };
            }
          });
        }
        const mergedDraft: ConnectorDraft = {
          ...curDraft,
          ...updated,
          endpoints: latestEndpoints,
          upstream_type: CODE_FREE_UPSTREAM_TYPE,
        };
        const parsedCfg = updated.config
          ? parseApiConfig(updated.config as Record<string, unknown>)
          : null;
        const activeEp = selectActiveEp({
          endpoints: latestEndpoints,
          activeTabId: get().activeTabId,
        });

        set(() => ({
          draft: mergedDraft,
          endpoints: latestEndpoints,
          ...(parsedCfg || {}),
          endpointTlsForm: tlsSpecToForm(activeEp?.tls ?? null),
          originClearedCredKeys: [],
          saveError: false,
          lastSavedAt: Date.now(),
        }));

        const afterState = get();
        captureOriginBaselineFrom(
          afterState.draft,
          afterState.configForm,
          afterState.endpoints,
        );
        const passedStaticSigMap = buildPassedGateSigMap(
          afterState,
          updated.gate,
        );
        const savedSnapshotSig = computeSnapshotSig(afterState);
        set({ passedStaticSigMap, savedSnapshotSig });

        if (!opts?.skipRouteSync) {
          syncRouteForDraft(mergedDraft, opts?.navigate);
        }
        void get().refreshSwitcherOptions();
        if (!opts?.silent) {
          showSuccessToast($t("common.feedback.saveSuccess"));
        }
      } catch (err) {
        if (seq !== workbenchRuntime.sessionSeq) return;
        if (!isMfaStepUpCancelled(err)) {
          set({ saveError: true });
        }
        throw err;
      } finally {
        if (seq === workbenchRuntime.sessionSeq) {
          set({ saving: false });
        }
      }
    },

    async saveDraftExplicit(navigate) {
      if (!selectCanWriteWorkbench() || !get().draft) return;
      try {
        await get().saveDraft({ silent: false, navigate });
      } catch {
        // Error feedback already handled in saveDraft
      }
    },

    async resyncFromLiveSupplier(navigate) {
      const targetSupplierId = get().draft?.linked_supplier_id;
      if (!selectCanWriteWorkbench() || !targetSupplierId) return;
      if (navigate) workbenchRuntime.lastNavigate = navigate;
      const confirmed = await internals.requestConfirm({
        title: $t("upstreamConnector.resyncFromLive"),
        description: $t("upstreamConnector.resyncFromLiveConfirm"),
        confirmLabel: $t("common.actions.confirm"),
        danger: true,
      });
      if (!confirmed) return;
      try {
        const done = await internals.runLatestSession(async (signal, isLatest) => {
          const d = await draftFromSupplier(targetSupplierId, {
            force_resync: true,
            signal,
          });
          if (!isLatest()) return false;
          return await internals.openSession(d, undefined, {
            signal,
            isLatest,
            navigate,
            isEditMode: true,
          });
        });
        if (done) {
          showSuccessToast($t("upstreamConnector.resyncOk"));
        }
      } catch (e) {
        if (isRunCancelled(e)) return;
        showErrorToast(
          isHttpError(e)
            ? e.message
            : $t("upstreamConnector.bootstrapFailed"),
        );
      }
    },


    async confirmDiscardIfDirty() {
      const state = get();
      if (!selectDirty(state)) return true;
      return await internals.requestConfirm({
        title: $t("upstreamConnector.leaveUnsavedTitle"),
        description: $t("upstreamConnector.leaveUnsavedMessage"),
        confirmLabel: $t("upstreamConnector.leaveConfirmExit"),
        danger: true,
      });
    },

    resetStore() {
      get().abortAllRuns();
      workbenchRuntime.sessionAbortController?.abort();
      workbenchRuntime.sessionAbortController = null;
      workbenchRuntime.sessionSeq += 1;
      workbenchRuntime.initialUpstreamUrl = "";
      workbenchRuntime.initialTokenUrl = "";
      workbenchRuntime.initialEndpointBaseUrls = {};
      workbenchRuntime.ephemeralRunIds = [];
      const curConfirm = get().confirmState;
      if (curConfirm?.open) {
        curConfirm.resolve(false);
      }
      set(createInitialState());
    },
  };
}
