import type { StoreApi } from "zustand";
import { $t } from "@/locales";
import {
  type ConnectorDraft,
  type ConnectorEndpoint,
  type ConnectorRun,
  type DraftGateItem,
  getDraft,
  listRuns,
} from "@/api/upstream-connectors";
import { fetchSupplierById, type Supplier } from "@/api/supplier";
import {
  type SupplierConfigForm,
  createEmptyAuthFlow,
} from "@/domains/upstream-supply/supplier-form";
import {
  canonicalOrigin,
  clearMaskedKvEntries,
  hasOriginChanged,
} from "@/utils/originPinning";
import { showWarningToast } from "@/utils/ui/message-guard";
import { isHttpError } from "@/utils/http/error";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { isSessionHttpAuthActive } from "../engine/authMatrix";
import { invalidationFromApi } from "@/utils/authInvalidation";
import {
  parseCryptoProfile,
  validateCryptoProfileClient,
} from "../engine/cryptoProfileHelpers";
import {
  CODE_FREE_UPSTREAM_TYPE,
  applyEnv,
  applyEnvValue,
  asCodeFreeDraft,
  blankWorkbenchEndpoint,
  composeRequestUrl,
  defaultBodyContentType,
  emptyTlsForm,
  ensureEndpointAdapterFields,
  entriesToKv,
  genSessionCode,
  isLegalHttpMethod,
  isMicroserviceUpstream,
  isPersistedDraftId,
  kvToMap,
  mapToKv,
  mergeQueryFromMap,
  normalizeCaptureList,
  normalizeWorkbenchEndpoint,
  normalizeWorkbenchEnvDoc,
  recordFromUnknown,
  resolvedBodyEncoding,
  serializeMultipartParts,
  tlsFormToSpec,
  tlsSpecToForm,
  trySplitRequestUrl,
  validateTlsFormClient,
  type KvRow,
  type SplitDirection,
  type TlsFormState,
} from "../engine/workbenchHelpers";
import {
  DEFAULT_TAB_RUNTIME,
  computeSnapshotSig,
  projectEndpointsFromState,
  selectActiveEp,
  selectActiveEpIdx,
  selectCanWriteWorkbench,
  selectRequiredCredKeys,
  selectRuntimeEnvMap,
  selectStaticEnvMap,
  staticEndpointGateSigFromState,
} from "./selectors";
import type {
  EndpointTabRuntime,
  PublishFormState,
  SidebarPanelId,
  WorkbenchNavigate,
  WorkbenchState,
  WorkbenchStore,
} from "./types";

export const WORKBENCH_PATH = "/operations/upstream-supply/workbench";
const LEGACY_LAYOUT_STORAGE_KEY = "mazbri:wb:ide-layout";
const LAYOUT_STORAGE_KEY = "mazbri:wb:ide-layout:v2";
export const RUN_HTTP = { showErrorMessage: false as const, timeout: 120_000 };

export type WorkbenchSet = StoreApi<WorkbenchStore>["setState"];
export type WorkbenchGet = StoreApi<WorkbenchStore>["getState"];

// Non-serializable module-level coordination state (outside Zustand)
export const workbenchRuntime = {
  tabAbortControllers: new Map<string, AbortController>(),
  sessionAbortController: null as AbortController | null,
  sessionSeq: 0,
  initialUpstreamUrl: "",
  initialTokenUrl: "",
  initialEndpointBaseUrls: {} as Record<string, string>,
  ephemeralRunIds: [] as string[],
  lastNavigate: null as WorkbenchNavigate | null,
};

export function createTabRuntime(): EndpointTabRuntime {
  return { ...DEFAULT_TAB_RUNTIME };
}

export function readPersistedIdeLayout(): {
  sidebarPanel: SidebarPanelId;
  sidebarCollapsed: boolean;
  responseCollapsed: boolean;
  responseSplitDir: SplitDirection;
} {
  const defaults = {
    sidebarPanel: "endpoints" as SidebarPanelId,
    sidebarCollapsed: false,
    responseCollapsed: false,
    responseSplitDir: "horizontal" as SplitDirection,
  };
  if (typeof localStorage === "undefined") return defaults;
  try {
    if (localStorage.getItem(LEGACY_LAYOUT_STORAGE_KEY)) {
      localStorage.removeItem(LEGACY_LAYOUT_STORAGE_KEY);
    }
    const raw = localStorage.getItem(LAYOUT_STORAGE_KEY);
    if (!raw) return defaults;
    const p = JSON.parse(raw) as Record<string, unknown>;
    const panel = p.sidebarPanel;
    const sidebarPanel: SidebarPanelId =
      panel === "endpoints" || panel === "gate" || panel === "history"
        ? panel
        : "endpoints";
    return {
      sidebarPanel,
      sidebarCollapsed: Boolean(p.sidebarCollapsed),
      responseCollapsed: Boolean(p.responseCollapsed),
      responseSplitDir:
        p.responseSplitDir === "vertical" ? "vertical" : "horizontal",
    };
  } catch {
    return defaults;
  }
}

export function persistIdeLayout(
  state: Pick<
    WorkbenchState,
    | "activeSidebarPanel"
    | "sidebarCollapsed"
    | "responseCollapsed"
    | "responseSplitDir"
  >,
): void {
  if (typeof localStorage === "undefined") return;
  try {
    const existingRaw = localStorage.getItem(LAYOUT_STORAGE_KEY);
    const existing =
      existingRaw && existingRaw.startsWith("{")
        ? (JSON.parse(existingRaw) as Record<string, unknown>)
        : {};
    localStorage.setItem(
      LAYOUT_STORAGE_KEY,
      JSON.stringify({
        ...existing,
        sidebarPanel:
          state.activeSidebarPanel === "env"
            ? "endpoints"
            : state.activeSidebarPanel,
        sidebarCollapsed: state.sidebarCollapsed,
        responseCollapsed: state.responseCollapsed,
        responseSplitDir: state.responseSplitDir,
      }),
    );
  } catch {
    // Ignore storage quota or restricted context errors
  }
}

export function createInitialPublishForm(): PublishFormState {
  return {
    mode: "supplier_channels",
    supplier_code: "",
    supplier_name: "",
    product_id: "",
    force_publish: false,
    force_reason: "",
    comment: "",
  };
}

export function createInitialConfigForm(): SupplierConfigForm {
  return {
    upstream_type: CODE_FREE_UPSTREAM_TYPE,
    auth_flow: createEmptyAuthFlow(),
  };
}

export function createInitialState(): WorkbenchState {
  const layout = readPersistedIdeLayout();
  return {
    activeSidebarPanel: layout.sidebarPanel,
    sidebarCollapsed: layout.sidebarCollapsed,
    responseCollapsed: layout.responseCollapsed,
    responseSplitDir: layout.responseSplitDir,
    envDrawerOpen: false,

    draft: null,
    recentDrafts: [],
    transparentSuppliers: [],
    switcherLoading: false,
    bootstrapping: false,
    saving: false,
    saveError: false,
    lastSavedAt: null,
    savedSnapshotSig: "",
    isEditMode: false,
    endpoints: [],
    openTabIds: [],
    activeTabId: "",
    tabRuntimeMap: {},
    runs: [],
    envState: {
      activeEnvId: null,
      globalRows: [],
      environments: [],
    },
    capturedVars: {},

    headerRows: [],
    queryRows: [],
    gqlVarRows: [],
    gqlEnumRows: [],
    urlDraft: "",
    urlFocused: false,
    urlMissing: false,
    uploadingArtifact: false,
    configForm: createInitialConfigForm(),
    supplierTimeoutMs: 15000,
    supplierTlsForm: emptyTlsForm(),
    endpointTlsForm: emptyTlsForm(),
    originClearedCredKeys: [],
    passedStaticSigMap: {},

    importing: false,
    publishing: false,
    showImport: false,
    showPublish: false,
    showCommands: false,
    showShortcuts: false,
    importTab: "curl",
    importMode: "merge",
    importCurlText: "",
    importJsonText: "",
    publishForm: createInitialPublishForm(),
    publishChannels: [],
    publishResult: null,
    confirmState: null,
  };
}

export function parseApiConfig(cfg: Record<string, unknown>): {
  configForm: SupplierConfigForm;
  supplierTimeoutMs: number;
  supplierTlsForm: TlsFormState;
} {
  const auth = (cfg.auth_flow || {}) as Record<string, unknown>;
  const creds = (auth.credentials || {}) as Record<string, string>;
  const credsList = Object.entries(creds).map(([key, value]) => ({
    key,
    value: String(value ?? ""),
  }));
  const rawProfile = String(auth.profile || "");
  const httpActive = isSessionHttpAuthActive(Boolean(auth.enabled), rawProfile);
  const timeouts = (cfg.timeouts || {}) as Record<string, unknown>;
  const supplierTimeoutMs =
    typeof timeouts.total_ms === "number" && timeouts.total_ms > 0
      ? timeouts.total_ms
      : 15000;
  const supplierTlsForm = tlsSpecToForm(
    cfg.tls as Record<string, unknown> | null | undefined,
  );
  const emptyFlow = createEmptyAuthFlow();
  const configForm: SupplierConfigForm = {
    upstream_type: CODE_FREE_UPSTREAM_TYPE,
    auth_flow: {
      ...emptyFlow,
      enabled: httpActive,
      profile: rawProfile,
      token_url: String(auth.token_url || ""),
      token_path: String(auth.token_path || ""),
      method: String(auth.method || "POST"),
      headers: mapToKv(auth.headers as Record<string, string> | undefined),
      request_body_tpl: String(auth.request_body_tpl || ""),
      credentials: credsList.length ? credsList : emptyFlow.credentials,
      token_jsonpath: String(auth.token_jsonpath || "$.token"),
      expiry_jsonpath: String(auth.expiry_jsonpath || "$.expires_in"),
      inject_to: String(auth.inject_to || "header"),
      inject_key: String(auth.inject_key || "Authorization"),
      inject_value_format: String(auth.inject_value_format || "Bearer {}"),
      jwt: {
        ...emptyFlow.jwt,
        ...((auth.jwt as Record<string, unknown>) || {}),
      } as SupplierConfigForm["auth_flow"]["jwt"],
      digest: {
        ...emptyFlow.digest,
        ...((auth.digest as Record<string, unknown>) || {}),
      } as SupplierConfigForm["auth_flow"]["digest"],
      aws: {
        ...emptyFlow.aws,
        ...((auth.aws as Record<string, unknown>) || {}),
      } as SupplierConfigForm["auth_flow"]["aws"],
      hawk: {
        ...emptyFlow.hawk,
        ...((auth.hawk as Record<string, unknown>) || {}),
      } as SupplierConfigForm["auth_flow"]["hawk"],
      invalidation: invalidationFromApi(auth.invalidation),
    },
  };
  return { configForm, supplierTimeoutMs, supplierTlsForm };
}

export function kvBuffersForEndpoint(ep: ConnectorEndpoint | null): {
  headerRows: KvRow[];
  queryRows: KvRow[];
  gqlVarRows: KvRow[];
  gqlEnumRows: KvRow[];
  endpointTlsForm: TlsFormState;
} {
  return {
    headerRows: entriesToKv(ep?.header_entries, ep?.headers || {}),
    queryRows: entriesToKv(ep?.query_entries, ep?.query || {}),
    gqlVarRows: mapToKv(recordFromUnknown(ep?.graphql?.variables_map)),
    gqlEnumRows: mapToKv(recordFromUnknown(ep?.graphql?.enum_map)),
    endpointTlsForm: tlsSpecToForm(ep?.tls ?? null),
  };
}

export function flushActiveBuffersIntoEndpoints(
  state: WorkbenchState,
): ConnectorEndpoint[] {
  const activeIdx = selectActiveEpIdx(state);
  if (activeIdx < 0) return state.endpoints;
  const ep = state.endpoints[activeIdx];
  if (!ep) return state.endpoints;
  const nextEp: ConnectorEndpoint = {
    ...ep,
    header_entries: state.headerRows.map((r) => ({
      key: r.key,
      value: r.value,
      desc: r.desc ?? "",
      enabled: r.enabled !== false,
    })),
    query_entries: state.queryRows.map((r) => ({
      key: r.key,
      value: r.value,
      desc: r.desc ?? "",
      enabled: r.enabled !== false,
    })),
    headers: kvToMap(state.headerRows),
    query: kvToMap(state.queryRows),
    tls: tlsFormToSpec(state.endpointTlsForm),
    captures: normalizeCaptureList(ep.captures),
  };
  if (nextEp.adapter === "graphql") {
    ensureEndpointAdapterFields(nextEp);
    nextEp.graphql = {
      ...(nextEp.graphql || {}),
      variables_map: kvToMap(state.gqlVarRows),
      enum_map: kvToMap(state.gqlEnumRows),
    };
  }
  const nextList = [...state.endpoints];
  nextList[activeIdx] = nextEp;
  return nextList;
}

export function composeUrlForState(
  draft: ConnectorDraft | null,
  ep: ConnectorEndpoint | null,
  queryRows: KvRow[],
): string {
  const base = (ep?.base_url || "").trim() || draft?.upstream_url || "";
  return composeRequestUrl(base, ep?.path || "", queryRows);
}

export function captureOriginBaselineFrom(
  draft: ConnectorDraft | null,
  configForm: SupplierConfigForm,
  endpoints: ConnectorEndpoint[],
): void {
  workbenchRuntime.initialUpstreamUrl = draft?.upstream_url ?? "";
  workbenchRuntime.initialTokenUrl = configForm.auth_flow.token_url ?? "";
  const epBases: Record<string, string> = {};
  endpoints.forEach((ep, idx) => {
    const key = ep.id || `ep-${idx + 1}`;
    epBases[key] = ep.base_url ?? "";
  });
  workbenchRuntime.initialEndpointBaseUrls = epBases;
}

export function buildPassedGateSigMap(
  state: WorkbenchState,
  gateItems: DraftGateItem[] | undefined,
): Record<string, string> {
  const projected = projectEndpointsFromState(state);
  const nextMap: Record<string, string> = {};
  projected.forEach((ep, i) => {
    const id = ep.id || `ep-${i + 1}`;
    const hit = (gateItems || []).find(
      (g) =>
        g.endpoint_key &&
        (g.endpoint_key === ep.id ||
          g.endpoint_key === ep.name ||
          g.endpoint_key === ep.path ||
          g.endpoint_key === id),
    );
    if (hit?.met) {
      nextMap[id] = staticEndpointGateSigFromState(state, ep);
    }
  });
  return nextMap;
}

export function buildLocalBlankDraft(): ConnectorDraft {
  const now = new Date().toISOString();
  return {
    id: "",
    draft_code: genSessionCode(),
    name: "",
    description: null,
    upstream_type: CODE_FREE_UPSTREAM_TYPE,
    upstream_url: "",
    config: {
      upstream_type: CODE_FREE_UPSTREAM_TYPE,
      timeouts: { total_ms: 15000 },
    },
    endpoints: [blankWorkbenchEndpoint(0)],
    status: "draft",
    source: "manual",
    linked_supplier_id: null,
    created_by: null,
    created_at: now,
    updated_at: now,
  };
}

export function isRunCancelled(err: unknown): boolean {
  if (isMfaStepUpCancelled(err)) {
    return true;
  }
  if (isHttpError(err)) {
    return (
      err.cancelled || err.message === $t("httpMsg.requestCancelled")
    );
  }
  return (
    err instanceof DOMException && err.name === "AbortError"
  );
}

export function syncRouteForDraft(
  d: ConnectorDraft,
  navigate?: WorkbenchNavigate,
): void {
  const nav = navigate ?? workbenchRuntime.lastNavigate;
  if (!nav) return;
  if (d.linked_supplier_id) {
    nav(
      `${WORKBENCH_PATH}?supplier_id=${encodeURIComponent(d.linked_supplier_id)}`,
      { replace: true },
    );
    return;
  }
  if (!isPersistedDraftId(d.id)) {
    nav(WORKBENCH_PATH, { replace: true });
    return;
  }
  nav(`${WORKBENCH_PATH}?session=${encodeURIComponent(d.id)}`, {
    replace: true,
  });
}

export function leaveForMicroservice(
  supplierId?: string | null,
  navigate?: WorkbenchNavigate,
): void {
  showWarningToast($t("upstreamConnector.transparentOnly"));
  const nav = navigate ?? workbenchRuntime.lastNavigate;
  if (!nav) return;
  if (supplierId) {
    nav(`/operations/upstream-supply/suppliers/${encodeURIComponent(supplierId)}`, {
      replace: true,
    });
    return;
  }
  nav("/operations/upstream-supply?tab=suppliers", { replace: true });
}


export function createWorkbenchInternals(set: WorkbenchSet, get: WorkbenchGet) {
  function runOriginPinningCheck(): void {
    const state = get();
    if (!selectCanWriteWorkbench() || !state.draft || state.bootstrapping) {
      return;
    }
    const env = selectStaticEnvMap(state);
    const baseOrigin = canonicalOrigin(applyEnv(workbenchRuntime.initialUpstreamUrl, env), {
      defaultScheme: "https",
    });
    const upstreamChanged = hasOriginChanged(
      applyEnv(workbenchRuntime.initialUpstreamUrl, env),
      applyEnv(state.draft.upstream_url ?? "", env),
      { defaultScheme: "https" },
    );
    const tokenChanged = hasOriginChanged(
      applyEnv(workbenchRuntime.initialTokenUrl, env),
      applyEnv(state.configForm.auth_flow.token_url ?? "", env),
      {
        defaultScheme: "https",
        fallbackInitialOrigin: baseOrigin || undefined,
      },
    );
    const epOriginChanged = state.endpoints.some((ep, idx) => {
      const key = ep.id || `ep-${idx + 1}`;
      const initialBase = workbenchRuntime.initialEndpointBaseUrls[key] ?? "";
      return hasOriginChanged(
        applyEnv(initialBase, env),
        applyEnv(ep.base_url ?? "", env),
        {
          defaultScheme: "https",
          fallbackInitialOrigin: baseOrigin || undefined,
        },
      );
    });
    if (!upstreamChanged && !tokenChanged && !epOriginChanged) return;

    const clonedCreds = state.configForm.auth_flow.credentials.map((c) => ({
      ...c,
    }));
    const clonedHeaders = state.configForm.auth_flow.headers.map((h) => ({
      ...h,
    }));
    const cleared = clearMaskedKvEntries(clonedCreds);
    const clearedHeaders = clearMaskedKvEntries(clonedHeaders);
    if (cleared.length === 0 && clearedHeaders.length === 0) return;

    set((prev) => ({
      configForm: {
        ...prev.configForm,
        auth_flow: {
          ...prev.configForm.auth_flow,
          credentials: clonedCreds,
          headers: clonedHeaders,
        },
      },
      originClearedCredKeys:
        cleared.length > 0
          ? Array.from(new Set([...prev.originClearedCredKeys, ...cleared]))
          : prev.originClearedCredKeys,
    }));
  }

  function requestConfirm(opts: {
    title: string;
    description: string;
    confirmLabel?: string;
    danger?: boolean;
  }): Promise<boolean> {
    const existing = get().confirmState;
    if (existing?.open) {
      existing.resolve(false);
    }
    return new Promise<boolean>((resolve) => {
      set({
        confirmState: {
          open: true,
          title: opts.title,
          description: opts.description,
          confirmLabel: opts.confirmLabel,
          danger: opts.danger,
          resolve,
        },
      });
    });
  }

  function blockIfOriginCredsMissing(): boolean {
    const state = get();
    if (!selectRequiredCredKeys(state).length) return false;
    get().setReqTab("auth");
    showWarningToast($t("upstreamConnector.originChangedCredRequired"));
    return true;
  }

  function blockIfUnresolved(names: string[]): boolean {
    if (!names.length) return false;
    showWarningToast(
      $t("upstreamConnector.unresolvedVarsBlock", { vars: names.join(", ") }),
    );
    return true;
  }

  function cryptoIssuesOnEndpoints(): string[] {
    const msgs: string[] = [];
    for (const ep of get().endpoints) {
      if (!ep.crypto) continue;
      const issues = validateCryptoProfileClient(parseCryptoProfile(ep.crypto));
      for (const issue of issues) {
        msgs.push(
          `${ep.name || ep.path || ep.id || "endpoint"}: ${issue.message}`,
        );
      }
    }
    return msgs;
  }

  function tlsIssuesAll(): string[] {
    const state = get();
    const flushed = flushActiveBuffersIntoEndpoints(state);
    set({ endpoints: flushed });
    const msgs: string[] = [];
    for (const code of validateTlsFormClient(state.supplierTlsForm)) {
      msgs.push(
        `${$t("upstreamConnector.tlsSupplierSection")}: ${$t(`upstreamConnector.tlsErr.${code}`)}`,
      );
    }
    for (const ep of flushed) {
      if (!ep.tls) continue;
      const form = tlsSpecToForm(ep.tls);
      for (const code of validateTlsFormClient(form)) {
        msgs.push(
          `${ep.name || ep.path || ep.id || "endpoint"}: ${$t(`upstreamConnector.tlsErr.${code}`)}`,
        );
      }
    }
    return msgs;
  }

  function beginTabRun(epId: string): { signal: AbortSignal; gen: number } {
    workbenchRuntime.tabAbortControllers.get(epId)?.abort();
    const ac = new AbortController();
    workbenchRuntime.tabAbortControllers.set(epId, ac);
    let nextGen = 1;
    set((prev) => {
      const cur = prev.tabRuntimeMap[epId] ?? createTabRuntime();
      nextGen = cur.runGen + 1;
      const nextLayout = {
        activeSidebarPanel: prev.activeSidebarPanel,
        sidebarCollapsed: prev.sidebarCollapsed,
        responseCollapsed: false,
        responseSplitDir: prev.responseSplitDir,
      };
      persistIdeLayout(nextLayout);
      return {
        responseCollapsed: false,
        tabRuntimeMap: {
          ...prev.tabRuntimeMap,
          [epId]: {
            ...cur,
            running: true,
            runGen: nextGen,
          },
        },
      };
    });
    return { signal: ac.signal, gen: nextGen };
  }

  function finishTabRun(epId: string, gen: number): void {
    const cur = get().tabRuntimeMap[epId];
    if (!cur || cur.runGen !== gen) return;
    workbenchRuntime.tabAbortControllers.delete(epId);
    set((prev) => {
      const latest = prev.tabRuntimeMap[epId];
      if (!latest || latest.runGen !== gen) return prev;
      return {
        tabRuntimeMap: {
          ...prev.tabRuntimeMap,
          [epId]: {
            ...latest,
            running: false,
          },
        },
      };
    });
  }

  async function refreshGate(): Promise<void> {
    const curDraft = get().draft;
    if (!curDraft || !isPersistedDraftId(curDraft.id)) return;
    try {
      const d = await getDraft(curDraft.id);
      set((prev) =>
        prev.draft && prev.draft.id === curDraft.id
          ? { draft: { ...prev.draft, gate: d.gate } }
          : prev,
      );
    } catch {
      // Ignore transient refresh failure
    }
  }

  async function runLatestSession<T>(
    task: (signal: AbortSignal, isLatest: () => boolean) => Promise<T>,
  ): Promise<T | undefined> {
    workbenchRuntime.sessionAbortController?.abort();
    const ac = new AbortController();
    workbenchRuntime.sessionAbortController = ac;
    const seq = ++workbenchRuntime.sessionSeq;
    const isLatest = () => seq === workbenchRuntime.sessionSeq && !ac.signal.aborted;
    set({ bootstrapping: true });
    try {
      return await task(ac.signal, isLatest);
    } finally {
      if (seq === workbenchRuntime.sessionSeq) {
        set({ bootstrapping: false });
      }
    }
  }

  async function openSession(
    rawDraft: ConnectorDraft,
    prefetchedSupplier?: Supplier,
    opts?: {
      signal?: AbortSignal;
      isLatest?: () => boolean;
      navigate?: WorkbenchNavigate;
      isEditMode?: boolean;
    },
  ): Promise<boolean> {
    const isLatest = opts?.isLatest ?? (() => true);
    if (!isLatest()) return false;
    if (isMicroserviceUpstream(rawDraft) && rawDraft.linked_supplier_id) {
      set({ draft: null });
      leaveForMicroservice(rawDraft.linked_supplier_id, opts?.navigate);
      return false;
    }
    const coerced = isMicroserviceUpstream(rawDraft);
    const d = coerced ? asCodeFreeDraft(rawDraft) : rawDraft;

    get().abortAllRuns();
    workbenchRuntime.ephemeralRunIds = [];

    const normalizedDraft: ConnectorDraft = {
      ...d,
      upstream_type: CODE_FREE_UPSTREAM_TYPE,
      endpoints: Array.isArray(d.endpoints) ? d.endpoints : [],
      config: { ...(d.config || {}), upstream_type: CODE_FREE_UPSTREAM_TYPE },
    };
    const { configForm, supplierTimeoutMs, supplierTlsForm } = parseApiConfig(
      (normalizedDraft.config || {}) as Record<string, unknown>,
    );
    const normalizedEndpoints = (normalizedDraft.endpoints || []).map(
      (ep, i) => normalizeWorkbenchEndpoint(ep, i),
    );
    const firstEp = normalizedEndpoints[0] ?? null;
    const firstId = firstEp?.id || "";

    const nextPublishForm: PublishFormState = {
      ...get().publishForm,
      supplier_code: "",
      supplier_name: normalizedDraft.name,
    };
    let resolvedDraftName = normalizedDraft.name;

    if (d.linked_supplier_id) {
      try {
        const sup =
          prefetchedSupplier?.id === d.linked_supplier_id
            ? prefetchedSupplier
            : await fetchSupplierById(d.linked_supplier_id, opts?.signal);
        if (!isLatest()) return false;
        nextPublishForm.supplier_code = sup.supplier_code;
        nextPublishForm.supplier_name = sup.name;
        resolvedDraftName = sup.name;
      } catch {
        if (!isLatest()) return false;
        nextPublishForm.supplier_code = d.draft_code
          .replace(/^from-/i, "")
          .replace(/-[a-f0-9]{6}$/i, "")
          .toUpperCase();
        nextPublishForm.supplier_name = d.name;
      }
    } else {
      nextPublishForm.supplier_code =
        d.name
          .replace(/[^A-Za-z0-9_-]/g, "-")
          .replace(/-+/g, "-")
          .replace(/^-|-$/g, "")
          .toUpperCase()
          .slice(0, 32) || genSessionCode().toUpperCase();
      nextPublishForm.supplier_name = d.name;
    }

    normalizedDraft.name = resolvedDraftName;
    const envState = normalizeWorkbenchEnvDoc(d.workbench_env ?? []);
    const kvBuffers = kvBuffersForEndpoint(firstEp);
    const urlDraft = composeUrlForState(
      normalizedDraft,
      firstEp,
      kvBuffers.queryRows,
    );

    let loadedRuns: ConnectorRun[] = [];
    if (isPersistedDraftId(d.id)) {
      try {
        loadedRuns =
          (await listRuns(
            d.id,
            opts?.signal ? { signal: opts.signal } : undefined,
          )) || [];
        if (!isLatest()) return false;
      } catch {
        if (!isLatest()) return false;
        loadedRuns = [];
      }
    }

    const nextTabRuntimeMap: Record<string, EndpointTabRuntime> = {};
    for (const ep of normalizedEndpoints) {
      if (!ep.id) continue;
      const hit = loadedRuns.find(
        (r) =>
          r.endpoint_key &&
          (r.endpoint_key === ep.id ||
            r.endpoint_key === ep.name ||
            r.endpoint_key === ep.path),
      );
      nextTabRuntimeMap[ep.id] = {
        ...createTabRuntime(),
        lastRun: hit ?? null,
      };
    }
    if (firstId && nextTabRuntimeMap[firstId] && !nextTabRuntimeMap[firstId]!.lastRun && loadedRuns[0]) {
      nextTabRuntimeMap[firstId] = {
        ...nextTabRuntimeMap[firstId]!,
        lastRun: loadedRuns[0],
      };
    }

    const nextCaptured: Record<string, string> = {};
    for (const r of [...loadedRuns].reverse()) {
      const cap = r.response_preview?.captured;
      if (cap && typeof cap === "object") {
        Object.assign(nextCaptured, cap);
      }
    }

    captureOriginBaselineFrom(
      normalizedDraft,
      configForm,
      normalizedEndpoints,
    );

    set({
      draft: normalizedDraft,
      isEditMode: opts?.isEditMode ?? Boolean(normalizedDraft.linked_supplier_id),
      configForm,
      supplierTimeoutMs,
      supplierTlsForm,
      endpoints: normalizedEndpoints,
      openTabIds: firstId ? [firstId] : [],
      activeTabId: firstId,
      tabRuntimeMap: nextTabRuntimeMap,
      runs: loadedRuns,
      envState,
      capturedVars: nextCaptured,
      ...kvBuffers,
      urlDraft,
      urlFocused: false,
      urlMissing: false,
      originClearedCredKeys: [],
      publishForm: nextPublishForm,
      publishResult: null,
      saveError: false,
      lastSavedAt: isPersistedDraftId(d.id)
        ? Date.parse(d.updated_at) || Date.now()
        : null,
    });

    const latestState = get();
    const passedStaticSigMap = buildPassedGateSigMap(latestState, d.gate);
    const savedSnapshotSig = coerced ? "" : computeSnapshotSig(latestState);
    set({ passedStaticSigMap, savedSnapshotSig });

    syncRouteForDraft(normalizedDraft, opts?.navigate);
    void get().refreshSwitcherOptions();
    return true;
  }

  function applyRequestUrlToState(raw: string): void {
    const state = get();
    const ep = selectActiveEp(state);
    const idx = selectActiveEpIdx(state);
    if (!state.draft || !ep || idx < 0) return;
    const parts = trySplitRequestUrl(raw);
    if (!parts) return;

    let nextDraft = state.draft;
    const nextEp: ConnectorEndpoint = { ...ep, path: parts.path };
    if (!raw.trim()) {
      if ((ep.base_url || "").trim()) {
        nextEp.base_url = "";
      } else if (state.endpoints.length <= 1) {
        nextDraft = { ...state.draft, upstream_url: "" };
      }
    } else if (parts.base) {
      if ((ep.base_url || "").trim()) {
        nextEp.base_url = parts.base;
      } else {
        nextDraft = { ...state.draft, upstream_url: parts.base };
      }
    }
    const nextEndpoints = [...state.endpoints];
    nextEndpoints[idx] = nextEp;
    const nextQueryRows = mergeQueryFromMap(parts.query, state.queryRows);
    set({
      draft: nextDraft,
      endpoints: nextEndpoints,
      queryRows: nextQueryRows,
    });
    runOriginPinningCheck();
  }

  function localSendBlock(focusUrl?: () => void): boolean {
    const state = get();
    const ep = selectActiveEp(state);
    const url = (
      state.urlDraft ||
      ep?.base_url ||
      state.draft?.upstream_url ||
      ""
    ).trim();
    if (!url) {
      set({ urlMissing: true, responseCollapsed: false });
      showWarningToast($t("upstreamConnector.urlRequired"));
      focusUrl?.();
      return true;
    }
    set({ urlMissing: false });
    const method = (ep?.method || "GET").trim();
    if (!isLegalHttpMethod(method)) {
      showWarningToast($t("upstreamConnector.methodInvalid"));
      return true;
    }
    return false;
  }

  function appliedRequest() {
    const flushed = flushActiveBuffersIntoEndpoints(get());
    set({ endpoints: flushed });
    const state = get();
    const ep = selectActiveEp(state);
    if (!ep) return null;
    const env = selectRuntimeEnvMap(state);
    const path = applyEnv(ep.path || "/", env);
    const headers: Record<string, string> = {};
    Object.entries(ep.headers || {}).forEach(([k, v]) => {
      headers[applyEnv(k, env)] = applyEnv(String(v), env);
    });
    const query: Record<string, string> = {};
    Object.entries(ep.query || {}).forEach(([k, v]) => {
      query[applyEnv(k, env)] = applyEnv(String(v), env);
    });
    let body: unknown = ep.body;
    if (defaultBodyContentType(ep) === "none") {
      body = undefined;
    } else if (typeof body === "string") {
      body = applyEnv(body, env);
    } else if (body != null) {
      body = applyEnvValue(body, env);
    }
    const bodyEncoding = resolvedBodyEncoding(ep);
    const multipartParts =
      bodyEncoding === "multipart"
        ? serializeMultipartParts(ep.multipart_parts).map((p) => ({
            ...p,
            ...(p.default_filename
              ? { default_filename: applyEnv(p.default_filename, env) }
              : {}),
            ...(p.content_type
              ? { content_type: applyEnv(p.content_type, env) }
              : {}),
          }))
        : undefined;
    return {
      method: ep.method || "GET",
      path,
      headers,
      query,
      body,
      bodyEncoding,
      multipartParts,
    };
  }

  return {
    runOriginPinningCheck,
    requestConfirm,
    blockIfOriginCredsMissing,
    blockIfUnresolved,
    cryptoIssuesOnEndpoints,
    tlsIssuesAll,
    beginTabRun,
    finishTabRun,
    refreshGate,
    runLatestSession,
    openSession,
    applyRequestUrlToState,
    localSendBlock,
    appliedRequest,
  };
}

export type WorkbenchInternals = ReturnType<typeof createWorkbenchInternals>;
