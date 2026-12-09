import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useParams, useSearchParams } from "react-router";
import {
  Loader2,
  Pencil,
  Plug,
  Plus,
  Server,
  ShieldCheck,
  Trash2,
} from "lucide-react";
import { fetchChannels } from "@/api/route-management";
import {
  deleteSupplier,
  fetchSupplierById,
  updateSupplier,
  type Supplier,
} from "@/api/supplier";
import {
  Badge,
  Button,
  ConfirmDialog,
  CopyableText,
  DetailKeyValueGrid,
  DetailSection,
  EntityDetailCard,
  EntityDetailLayout,
  FormField,
  IconButton,
  InlineSwitch,
  Input,
  PasswordInput,
  RefreshButton,
  Select,
  SettingRow,
  StickySaveDock,
  Textarea,
  cn,
  type TabOption,
} from "@/components/ui";
import { $t, useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { EMPTY_PLACEHOLDER, formatDateTime } from "@/utils/format";
import { isMfaStepUpCancelled } from "@/utils/http/mfa-cancelled";
import { encodeFilters } from "@/utils/list-query/serialize";
import { isBizRole } from "@/utils/ops/roles";
import {
  canonicalOrigin,
  clearMaskedKvEntries,
  hasOriginChanged,
  isMaskedSecretValue,
} from "@/utils/originPinning";
import { formatUrlDisplay, stripUrlScheme } from "@/utils/sensitive";
import { logger } from "@/utils/sys/logger";
import { showErrorToast, showSuccessToast } from "@/utils/ui/message-guard";
import { ChannelListTab } from "./ChannelListTab";
import { InjectPreviewCard } from "./components/InjectPreviewCard";
import { JsonPathHelper } from "./components/JsonPathHelper";
import {
  buildSupplierUpdatePayload,
  createEmptySupplierForm,
  resolveUpstreamType,
  supplierToForm,
  type SupplierFormModel,
} from "./supplier-form";

type SupplierDetailTab = "basic" | "channels";

function resolveSupplierTab(raw: string | null): SupplierDetailTab {
  if (raw === "channels") return "channels";
  return "basic";
}

export function SupplierDetailPage() {
  const { t } = useT();
  const navigate = useNavigate();
  const { id } = useParams<{ id: string }>();
  const [searchParams, setSearchParams] = useSearchParams();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = isBizRole(role);

  const supplierId = (id ?? "").trim();
  const activeTab = resolveSupplierTab(searchParams.get("tab"));
  const [visitedTabs, setVisitedTabs] = useState<Set<SupplierDetailTab>>(
    () => new Set([activeTab]),
  );
  const [channelCount, setChannelCount] = useState<number | undefined>(
    undefined,
  );
  const [overviewRefreshToken, setOverviewRefreshToken] = useState(0);

  useEffect(() => {
    setVisitedTabs((prev) => {
      if (prev.has(activeTab)) return prev;
      const next = new Set(prev);
      next.add(activeTab);
      return next;
    });
  }, [activeTab]);

  const handleTabChange = useCallback(
    (next: SupplierDetailTab) => {
      const nextParams = new URLSearchParams(searchParams);
      if (next === "basic") {
        nextParams.delete("tab");
      } else {
        nextParams.set("tab", next);
      }
      setSearchParams(nextParams, { replace: true });
    },
    [searchParams, setSearchParams],
  );

  const [loading, setLoading] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [editing, setEditing] = useState(false);
  const [supplier, setSupplier] = useState<Supplier | null>(null);
  const [form, setForm] = useState<SupplierFormModel>(() =>
    createEmptySupplierForm(),
  );
  const [editBaseline, setEditBaseline] = useState("");
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [deleting, setDeleting] = useState(false);

  const initialUpstreamUrlRef = useRef("");
  const initialTokenUrlRef = useRef("");
  const editingRef = useRef(editing);
  editingRef.current = editing;
  const [originClearedKeys, setOriginClearedKeys] = useState<Set<string>>(
    () => new Set(),
  );

  const captureOriginBaseline = useCallback((model: SupplierFormModel) => {
    initialUpstreamUrlRef.current = model.upstream_url;
    initialTokenUrlRef.current = model.config.auth_flow.token_url;
    setOriginClearedKeys(new Set());
  }, []);

  const loadData = useCallback(async (options?: { force?: boolean }) => {
    if (!supplierId) return;
    setLoading(true);
    try {
      const data = await fetchSupplierById(supplierId);
      setSupplier(data);
      if (data.supplier_code) {
        void fetchChannels(
          {
            page: 1,
            page_size: 1,
            filters: encodeFilters([
              { field: "supplier_code", op: "eq", value: data.supplier_code },
            ]).filters,
          },
          { showErrorMessage: false },
        )
          .then((res) => setChannelCount(res.pagination?.total ?? 0))
          .catch(() => undefined);
      }
      if (options?.force || !editingRef.current) {
        const nextForm = supplierToForm(data);
        setForm(nextForm);
        setEditBaseline(JSON.stringify(nextForm));
        captureOriginBaseline(nextForm);
      }
    } catch (error) {
      logger.error("Failed to load supplier:", error);
      showErrorToast($t("supplier.detail.loadFailed"));
    } finally {
      setLoading(false);
    }
  }, [supplierId, captureOriginBaseline]);

  useEffect(() => {
    void loadData();
  }, [loadData]);

  useEffect(() => {
    if (searchParams.has("edit") && supplier && !editing && canWrite) {
      const nextForm = supplierToForm(supplier);
      setForm(nextForm);
      setEditBaseline(JSON.stringify(nextForm));
      captureOriginBaseline(nextForm);
      setEditing(true);
    }
  }, [searchParams, supplier, editing, canWrite, captureOriginBaseline]);

  // Origin pinning: clear masked credentials if upstream_url or token_url origin changed
  useEffect(() => {
    if (!editing) return;
    const scheme = form.upstream_type === "transparent" ? "https" : "http";
    const baseOrigin = canonicalOrigin(initialUpstreamUrlRef.current, {
      defaultScheme: scheme,
    });
    const upstreamChanged = hasOriginChanged(
      initialUpstreamUrlRef.current,
      form.upstream_url,
      { defaultScheme: scheme },
    );
    const tokenChanged = hasOriginChanged(
      initialTokenUrlRef.current,
      form.config.auth_flow.token_url,
      {
        defaultScheme: "https",
        fallbackInitialOrigin: baseOrigin || undefined,
      },
    );
    if (!upstreamChanged && !tokenChanged) return;

    const credsCopy = form.config.auth_flow.credentials.map((c) => ({ ...c }));
    const headersCopy = form.config.auth_flow.headers.map((h) => ({ ...h }));
    const cleared = clearMaskedKvEntries(credsCopy);
    const clearedHeaders = clearMaskedKvEntries(headersCopy);
    if (cleared.length === 0 && clearedHeaders.length === 0) return;

    setForm((prev) => ({
      ...prev,
      config: {
        ...prev.config,
        auth_flow: {
          ...prev.config.auth_flow,
          credentials: credsCopy,
          headers: headersCopy,
        },
      },
    }));
    if (cleared.length > 0) {
      setOriginClearedKeys((prev) => {
        const next = new Set(prev);
        for (const k of cleared) next.add(k);
        return next;
      });
    }
  }, [
    editing,
    form.upstream_url,
    form.config.auth_flow.token_url,
    form.upstream_type,
  ]);

  const upstreamType = editing
    ? form.upstream_type
    : supplier
      ? resolveUpstreamType(supplier)
      : "microservice";

  const upstreamTypeLabel =
    upstreamType === "transparent"
      ? t("supplier.upstreamOptions.transparent")
      : t("supplier.upstreamOptions.microservice");

  const statusValue = editing ? form.status : supplier?.status || "";
  const statusLabel = useMemo(() => {
    if (statusValue === "active") return t("common.status.active");
    if (statusValue === "inactive") return t("common.status.disabled");
    if (statusValue === "suspended") return t("common.status.suspended");
    return statusValue || EMPTY_PLACEHOLDER;
  }, [statusValue, t]);

  const statusBadgeKey =
    statusValue === "active"
      ? "ACTIVE"
      : statusValue === "suspended"
        ? "SUSPENDED"
        : "DISABLED";

  const contractId =
    (supplier?.config as { contract_id?: string } | undefined)?.contract_id ||
    "";
  const authFlow = supplier?.config?.auth_flow;
  const credentialEntries = useMemo<[string, string][]>(() => {
    const creds = authFlow?.credentials;
    if (!creds || typeof creds !== "object") return [];
    return Object.entries(creds).map(([k, v]) => [k, String(v)]);
  }, [authFlow]);

  const hasActiveHttpAuth = useMemo(() => {
    if (!authFlow?.enabled) return false;
    const p = String(authFlow.profile || "").trim();
    if (p && p !== "none" && p !== "skip") return true;
    return Boolean(authFlow.token_url?.trim());
  }, [authFlow]);

  const isVaultOnly = !hasActiveHttpAuth && credentialEntries.length > 0;

  const enterEdit = () => {
    if (!supplier) return;
    if (activeTab !== "basic") {
      handleTabChange("basic");
    }
    const nextForm = supplierToForm(supplier);
    setForm(nextForm);
    setEditBaseline(JSON.stringify(nextForm));
    captureOriginBaseline(nextForm);
    setErrors({});
    setEditing(true);
  };

  const cancelEdit = () => {
    if (supplier) {
      const nextForm = supplierToForm(supplier);
      setForm(nextForm);
      captureOriginBaseline(nextForm);
    }
    setErrors({});
    setEditing(false);
    if (searchParams.has("edit")) {
      const next = new URLSearchParams(searchParams);
      next.delete("edit");
      setSearchParams(next, { replace: true });
    }
  };

  const handleUrlBlur = () => {
    setForm((prev) => {
      if (prev.upstream_type === "transparent") {
        const trimmed = prev.upstream_url.trim();
        if (
          trimmed &&
          !trimmed.startsWith("http://") &&
          !trimmed.startsWith("https://")
        ) {
          return { ...prev, upstream_url: `https://${trimmed}` };
        }
        return prev;
      }
      return { ...prev, upstream_url: stripUrlScheme(prev.upstream_url) };
    });
  };

  const validate = (): boolean => {
    const next: Record<string, string> = {};
    if (!form.supplier_code.trim()) {
      next.supplier_code = t("supplier.validation.codeRequired");
    }
    if (!form.name.trim()) {
      next.name = t("supplier.validation.nameRequired");
    }
    if (!form.upstream_url.trim()) {
      next.upstream_url = t("supplier.validation.accessAddressRequired");
    }
    if (
      form.upstream_type === "microservice" &&
      !(form.config.contract_id || "").trim()
    ) {
      next.contract_id = t("supplier.validation.contractIdRequired");
      showErrorToast(t("supplier.validation.contractIdRequired"));
    }
    for (const [idx, cred] of form.config.auth_flow.credentials.entries()) {
      const k = cred.key.trim();
      if (k && originClearedKeys.has(k) && !cred.value.trim()) {
        next[`cred_${idx}`] = t(
          "supplier.validation.credentialRequiredOnOriginChange",
        );
      }
    }
    setErrors(next);
    if (Object.keys(next).length > 0) return false;

    if (form.config.auth_flow.enabled) {
      if (!form.config.auth_flow.token_url.trim()) {
        showErrorToast(t("upstreamOnboarding.validation.authTokenUrl"));
        return false;
      }
      if (!form.config.auth_flow.token_jsonpath.trim()) {
        showErrorToast(t("upstreamOnboarding.validation.authTokenPath"));
        return false;
      }
      if (!form.config.auth_flow.inject_key.trim()) {
        showErrorToast(t("upstreamOnboarding.validation.authInjectKey"));
        return false;
      }
    }
    return true;
  };

  const handleSave = async () => {
    if (!validate() || submitting) return;
    setSubmitting(true);
    try {
      const updated = await updateSupplier(
        supplierId,
        buildSupplierUpdatePayload(form),
      );
      setSupplier(updated);
      const nextForm = supplierToForm(updated);
      setForm(nextForm);
      setEditBaseline(JSON.stringify(nextForm));
      captureOriginBaseline(nextForm);
      setEditing(false);
      showSuccessToast(t("common.feedback.saveSuccess"));
      if (searchParams.has("edit")) {
        const next = new URLSearchParams(searchParams);
        next.delete("edit");
        setSearchParams(next, { replace: true });
      }
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to update supplier:", error);
      }
    } finally {
      setSubmitting(false);
    }
  };

  const handleConfirmDelete = async () => {
    if (!supplier || deleting) return;
    setDeleting(true);
    try {
      await deleteSupplier(supplier.id);
      showSuccessToast(t("common.feedback.deleteSuccess"));
      navigate("/operations/upstream-supply?tab=suppliers");
    } catch (error) {
      if (!isMfaStepUpCancelled(error)) {
        logger.error("Failed to delete supplier:", error);
      }
    } finally {
      setDeleting(false);
    }
  };

  const updateAuthFlow = (
    patch: Partial<SupplierFormModel["config"]["auth_flow"]>,
  ) => {
    setForm((prev) => ({
      ...prev,
      config: {
        ...prev.config,
        auth_flow: { ...prev.config.auth_flow, ...patch },
      },
    }));
  };

  const addressLabel =
    upstreamType === "transparent"
      ? t("supplier.fields.targetAddress")
      : t("supplier.fields.accessAddress");

  const detailTabs = useMemo<TabOption<SupplierDetailTab>[]>(
    () => [
      {
        key: "basic",
        label: t("supplier.detail.basicInfoTitle"),
        icon: <Server className="h-3.5 w-3.5" />,
        testId: "supplier-tab-basic",
      },
      {
        key: "channels",
        label: t("routes.fields.upstreamChannel"),
        icon: <Plug className="h-3.5 w-3.5" />,
        count: channelCount,
        testId: "supplier-tab-channels",
      },
    ],
    [t, channelCount],
  );

  const lockedSupplier = useMemo(
    () =>
      supplier
        ? {
            id: supplier.id,
            code: supplier.supplier_code,
            name: supplier.name,
          }
        : undefined,
    [supplier],
  );

  return (
    <>
      <EntityDetailLayout<SupplierDetailTab>
        title={supplier?.name || supplier?.supplier_code || EMPTY_PLACEHOLDER}
        code={supplier?.supplier_code}
        status={statusBadgeKey}
        statusLabel={statusLabel}
        badges={
          editing ? (
            <Badge variant="warning">{t("supplier.detail.editingBadge")}</Badge>
          ) : undefined
        }
        onBack={() => navigate("/operations/upstream-supply?tab=suppliers")}
        tabs={detailTabs}
        activeTab={activeTab}
        onTabChange={handleTabChange}
        actions={
          editing && canWrite ? (
            <Button
              type="button"
              variant="outline"
              size="md"
              disabled={submitting}
              onClick={cancelEdit}
            >
              {t("common.cancel")}
            </Button>
          ) : (
            <>
              {canWrite && upstreamType === "transparent" && (
                <Button
                  type="button"
                  variant="outline"
                  size="md"
                  onClick={() =>
                    navigate(
                      `/operations/upstream-supply/workbench?supplier_id=${encodeURIComponent(supplierId)}`,
                    )
                  }
                  data-testid="supplier-detail-workbench-btn"
                >
                  <Plug className="h-3.5 w-3.5" />
                  {t("upstreamConnector.workbench")}
                </Button>
              )}
              {canWrite && (
                <>
                  <Button
                    type="button"
                    variant="primary"
                    size="md"
                    disabled={!supplier}
                    onClick={enterEdit}
                    data-testid="supplier-detail-edit-btn"
                  >
                    <Pencil className="h-3.5 w-3.5" />
                    {t("common.actions.edit")}
                  </Button>
                  <Button
                    type="button"
                    variant="danger"
                    size="md"
                    disabled={!supplier}
                    onClick={() => setDeleteOpen(true)}
                    data-testid="supplier-detail-delete-btn"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                    {t("common.actions.delete")}
                  </Button>
                </>
              )}
              <RefreshButton
                onRefresh={() => {
                  void loadData();
                  setOverviewRefreshToken((v) => v + 1);
                }}
                loading={loading}
              />
            </>
          )
        }
        testId="supplier-detail-page"
      >
        <div
          className={
            activeTab === "basic" ? "flex flex-col gap-4 pb-6 min-w-0" : "hidden"
          }
        >
        {/* Basic Info Card */}
        <EntityDetailCard
          title={t("supplier.detail.basicInfoTitle")}
          icon={<Server className="h-4 w-4" />}
          testId="supplier-basic-info-card"
        >
          {loading && !supplier ? (
            <div className="flex items-center justify-center py-10">
              <Loader2 className="h-5 w-5 animate-spin text-primary" />
            </div>
          ) : editing ? (
            <div className="grid grid-cols-1 md:grid-cols-2 gap-x-10 gap-y-3">
              <div className="space-y-3">
                <SettingRow
                  label={t("supplier.fields.code")}
                  htmlFor="supplier-edit-code"
                  required
                  error={errors.supplier_code}
                  layout="inline"
                >
                  <Input
                    id="supplier-edit-code"
                    value={form.supplier_code}
                    onChange={(e) =>
                      setForm((p) => ({
                        ...p,
                        supplier_code: e.target.value,
                      }))
                    }
                    placeholder={t("supplier.form.codePlaceholder")}
                    className="w-60 sm:w-72 font-mono-tech"
                  />
                </SettingRow>

                <SettingRow
                  label={t("supplier.fields.name")}
                  htmlFor="supplier-edit-name"
                  required
                  error={errors.name}
                  layout="inline"
                >
                  <Input
                    id="supplier-edit-name"
                    value={form.name}
                    onChange={(e) =>
                      setForm((p) => ({ ...p, name: e.target.value }))
                    }
                    placeholder={t("supplier.form.namePlaceholder")}
                    className="w-60 sm:w-72"
                  />
                </SettingRow>

                <SettingRow
                  label={addressLabel}
                  htmlFor="supplier-edit-url"
                  required
                  error={errors.upstream_url}
                  layout="inline"
                >
                  <Input
                    id="supplier-edit-url"
                    value={form.upstream_url}
                    onChange={(e) =>
                      setForm((p) => ({
                        ...p,
                        upstream_url: e.target.value,
                      }))
                    }
                    onBlur={handleUrlBlur}
                    placeholder={
                      upstreamType === "transparent"
                        ? t("supplier.form.targetAddressPlaceholder")
                        : t("supplier.form.accessAddressPlaceholder")
                    }
                    className="w-60 sm:w-72 font-mono-tech"
                  />
                </SettingRow>
              </div>

              <div className="space-y-3">
                <SettingRow label={t("supplier.fields.id")} layout="inline">
                  <span className="text-xs">
                    {supplier?.id ? (
                      <CopyableText value={supplier.id} truncate />
                    ) : (
                      EMPTY_PLACEHOLDER
                    )}
                  </span>
                </SettingRow>

                <SettingRow
                  label={t("supplier.fields.upstreamType")}
                  hint={t("supplier.form.typeLockedHint")}
                  layout="inline"
                >
                  <Badge
                    variant={
                      upstreamType === "transparent" ? "xblue" : "outline"
                    }
                  >
                    {upstreamTypeLabel}
                  </Badge>
                </SettingRow>

                <SettingRow
                  label={t("supplier.fields.status")}
                  layout="inline"
                >
                  <Select
                    value={form.status}
                    onChange={(e) =>
                      setForm((p) => ({ ...p, status: e.target.value }))
                    }
                    className="w-60 sm:w-72"
                    options={[
                      {
                        value: "active",
                        label: t("common.status.active"),
                        text: t("common.status.active"),
                      },
                      {
                        value: "inactive",
                        label: t("common.status.disabled"),
                        text: t("common.status.disabled"),
                      },
                      {
                        value: "suspended",
                        label: t("common.status.suspended"),
                        text: t("common.status.suspended"),
                      },
                    ]}
                  />
                </SettingRow>

                {upstreamType !== "transparent" && (
                  <SettingRow
                    label={t("supplier.fields.contractId")}
                    htmlFor="supplier-edit-contract"
                    required
                    error={errors.contract_id}
                    layout="inline"
                  >
                    <Input
                      id="supplier-edit-contract"
                      value={form.config.contract_id ?? ""}
                      onChange={(e) =>
                        setForm((p) => ({
                          ...p,
                          config: {
                            ...p.config,
                            contract_id: e.target.value,
                          },
                        }))
                      }
                      placeholder={t("supplier.placeholders.contractId")}
                      className="w-60 sm:w-72 font-mono-tech"
                    />
                  </SettingRow>
                )}
              </div>
            </div>
          ) : (
            <div className="grid grid-cols-1 md:grid-cols-2 gap-x-10 gap-y-2">
              <DetailKeyValueGrid
                variant="between"
                items={[
                  {
                    key: "id",
                    label: t("supplier.fields.id"),
                    value: supplier?.id ? (
                      <CopyableText value={supplier.id} truncate />
                    ) : (
                      EMPTY_PLACEHOLDER
                    ),
                  },
                  {
                    key: "upstreamType",
                    label: t("supplier.fields.upstreamType"),
                    value: (
                      <Badge
                        variant={
                          upstreamType === "transparent" ? "xblue" : "outline"
                        }
                      >
                        {upstreamTypeLabel}
                      </Badge>
                    ),
                  },
                  {
                    key: "address",
                    label: addressLabel,
                    value: supplier?.upstream_url ? (
                      <CopyableText
                        value={supplier.upstream_url}
                        displayText={
                          upstreamType === "transparent"
                            ? supplier.upstream_url
                            : formatUrlDisplay(supplier.upstream_url)
                        }
                      />
                    ) : (
                      EMPTY_PLACEHOLDER
                    ),
                  },
                ]}
              />

              <DetailKeyValueGrid
                variant="between"
                items={[
                  upstreamType !== "transparent"
                    ? {
                        key: "contractId",
                        label: t("supplier.fields.contractId"),
                        mono: true,
                        value: contractId || EMPTY_PLACEHOLDER,
                      }
                    : null,
                  {
                    key: "createdAt",
                    label: t("common.fields.createdAt"),
                    mono: true,
                    value: formatDateTime(supplier?.created_at),
                  },
                  {
                    key: "updatedAt",
                    label: t("common.fields.updatedAt"),
                    mono: true,
                    value: formatDateTime(supplier?.updated_at),
                  },
                ]}
              />
            </div>
          )}
        </EntityDetailCard>

        {/* Integration / Auth Config Card (Transparent Upstream) */}
        {upstreamType === "transparent" && (
          <EntityDetailCard
            title={t("supplier.detail.advancedInfoTitle")}
            icon={<ShieldCheck className="h-4 w-4" />}
            actions={
              editing ? (
                <InlineSwitch
                  label={t("supplier.detail.authSectionTitle")}
                  checked={form.config.auth_flow.enabled}
                  onCheckedChange={(checked) =>
                    updateAuthFlow({ enabled: checked })
                  }
                />
              ) : hasActiveHttpAuth ? (
                <Badge variant="success">
                  {t("supplier.detail.authSectionTitle")} ·{" "}
                  {t("supplier.detail.enabled")}
                </Badge>
              ) : isVaultOnly ? (
                <Badge variant="outline">
                  {t("upstreamConnector.authVaultOnlyTag", {
                    n: credentialEntries.length,
                  })}
                </Badge>
              ) : (
                <Badge variant="neutral">
                  {t("supplier.detail.authSectionTitle")} ·{" "}
                  {t("supplier.detail.disabled")}
                </Badge>
              )
            }
            testId="supplier-integration-card"
          >
            {editing ? (
              <div className="space-y-4">
                <div
                  className={cn(
                    "grid grid-cols-1 md:grid-cols-2 gap-x-8 gap-y-3.5 transition-opacity",
                    !form.config.auth_flow.enabled && "opacity-50",
                  )}
                >
                  <div className="space-y-3.5">
                    <FormField label={t("supplier.config.tokenUrl")}>
                      <div className="grid grid-cols-[96px_minmax(0,1fr)] gap-2">
                        <Select
                          value={form.config.auth_flow.method}
                          disabled={!form.config.auth_flow.enabled}
                          onChange={(e) =>
                            updateAuthFlow({ method: e.target.value })
                          }
                          aria-label={t("supplier.config.method")}
                          className="w-full"
                          options={[
                            { value: "POST", label: "POST", text: "POST" },
                            { value: "GET", label: "GET", text: "GET" },
                          ]}
                        />
                        <Input
                          value={form.config.auth_flow.token_url}
                          disabled={!form.config.auth_flow.enabled}
                          placeholder="https://api.upstream.com/get/token"
                          onChange={(e) =>
                            updateAuthFlow({ token_url: e.target.value })
                          }
                          className="font-mono-tech"
                        />
                      </div>
                    </FormField>

                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                      <FormField label={t("supplier.config.tokenJsonpath")}>
                        <div className="flex items-center gap-1.5">
                          <Input
                            value={form.config.auth_flow.token_jsonpath}
                            disabled={!form.config.auth_flow.enabled}
                            placeholder="$.token"
                            onChange={(e) =>
                              updateAuthFlow({
                                token_jsonpath: e.target.value,
                              })
                            }
                            className="font-mono-tech"
                          />
                          <JsonPathHelper
                            disabled={!form.config.auth_flow.enabled}
                            onSelect={(path) =>
                              updateAuthFlow({ token_jsonpath: path })
                            }
                          />
                        </div>
                      </FormField>

                      <FormField label={t("supplier.config.expiryJsonpath")}>
                        <div className="flex items-center gap-1.5">
                          <Input
                            value={form.config.auth_flow.expiry_jsonpath}
                            disabled={!form.config.auth_flow.enabled}
                            placeholder="$.expires_in"
                            onChange={(e) =>
                              updateAuthFlow({
                                expiry_jsonpath: e.target.value,
                              })
                            }
                            className="font-mono-tech"
                          />
                          <JsonPathHelper
                            disabled={!form.config.auth_flow.enabled}
                            onSelect={(path) =>
                              updateAuthFlow({ expiry_jsonpath: path })
                            }
                          />
                        </div>
                      </FormField>
                    </div>
                  </div>

                  <div className="space-y-3.5">
                    <FormField label={t("supplier.config.injectKey")}>
                      <div className="grid grid-cols-[104px_minmax(0,1fr)] gap-2">
                        <Select
                          value={form.config.auth_flow.inject_to}
                          disabled={!form.config.auth_flow.enabled}
                          onChange={(e) =>
                            updateAuthFlow({ inject_to: e.target.value })
                          }
                          className="w-full"
                          options={[
                            { value: "header", label: "Header", text: "Header" },
                            { value: "query", label: "Query", text: "Query" },
                            { value: "body", label: "Body", text: "Body" },
                          ]}
                        />
                        <Input
                          value={form.config.auth_flow.inject_key}
                          disabled={!form.config.auth_flow.enabled}
                          placeholder="Authorization"
                          onChange={(e) =>
                            updateAuthFlow({ inject_key: e.target.value })
                          }
                          className="font-mono-tech"
                        />
                      </div>
                    </FormField>

                    <FormField label={t("supplier.config.injectFormat")}>
                      <Input
                        value={form.config.auth_flow.inject_value_format}
                        disabled={!form.config.auth_flow.enabled}
                        placeholder="Bearer {}"
                        onChange={(e) =>
                          updateAuthFlow({
                            inject_value_format: e.target.value,
                          })
                        }
                        className="font-mono-tech"
                      />
                    </FormField>
                  </div>
                </div>

                <div className="grid grid-cols-1 md:grid-cols-2 gap-x-8 gap-y-4 border-t border-border-subtle/55 pt-3.5">
                  <FormField label={t("supplier.config.credentials")}>
                    <div className="space-y-2">
                      {form.config.auth_flow.credentials.length > 0 && (
                        <div className="space-y-2">
                          {form.config.auth_flow.credentials.map(
                            (cred, idx) => (
                              <div
                                key={idx}
                                className="grid grid-cols-[2fr_3fr_auto] items-start gap-2"
                              >
                                <Input
                                  value={cred.key}
                                  placeholder={t("supplier.config.credKey")}
                                  className="font-mono-tech"
                                  onChange={(e) => {
                                    const nextCreds =
                                      form.config.auth_flow.credentials.map(
                                        (item, i) =>
                                          i === idx
                                            ? { ...item, key: e.target.value }
                                            : item,
                                      );
                                    updateAuthFlow({ credentials: nextCreds });
                                  }}
                                />
                                <div>
                                  <PasswordInput
                                    value={cred.value}
                                    placeholder={t("supplier.config.credValue")}
                                    onChange={(e) => {
                                      const nextVal = e.target.value;
                                      const nextCreds =
                                        form.config.auth_flow.credentials.map(
                                          (item, i) =>
                                            i === idx
                                              ? { ...item, value: nextVal }
                                              : item,
                                        );
                                      updateAuthFlow({
                                        credentials: nextCreds,
                                      });
                                      const k = cred.key.trim();
                                      if (
                                        k &&
                                        nextVal.trim() &&
                                        !isMaskedSecretValue(nextVal) &&
                                        originClearedKeys.has(k)
                                      ) {
                                        setOriginClearedKeys((prev) => {
                                          const nextSet = new Set(prev);
                                          nextSet.delete(k);
                                          return nextSet;
                                        });
                                      }
                                    }}
                                  />
                                  {errors[`cred_${idx}`] && (
                                    <p className="mt-1 text-[11px] text-danger-fg">
                                      {errors[`cred_${idx}`]}
                                    </p>
                                  )}
                                </div>
                                <IconButton
                                  size="sm"
                                  aria-label={t("common.actions.delete")}
                                  onClick={() => {
                                    const removed =
                                      form.config.auth_flow.credentials[idx];
                                    if (
                                      removed?.key.trim() &&
                                      originClearedKeys.has(removed.key.trim())
                                    ) {
                                      setOriginClearedKeys((prev) => {
                                        const nextSet = new Set(prev);
                                        nextSet.delete(removed.key.trim());
                                        return nextSet;
                                      });
                                    }
                                    updateAuthFlow({
                                      credentials:
                                        form.config.auth_flow.credentials.filter(
                                          (_, i) => i !== idx,
                                        ),
                                    });
                                  }}
                                  className="mt-0.5 text-danger-fg hover:text-danger-fg hover:bg-danger-fg/10"
                                >
                                  <Trash2 className="h-3.5 w-3.5" />
                                </IconButton>
                              </div>
                            ),
                          )}
                        </div>
                      )}
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        onClick={() =>
                          updateAuthFlow({
                            credentials: [
                              ...form.config.auth_flow.credentials,
                              { key: "", value: "" },
                            ],
                          })
                        }
                      >
                        <Plus className="h-3.5 w-3.5" />
                        {t("supplier.config.addCredential")}
                      </Button>
                    </div>
                  </FormField>

                  <div
                    className={cn(
                      "space-y-3 transition-opacity",
                      !form.config.auth_flow.enabled && "opacity-50",
                    )}
                  >
                    <FormField label={t("supplier.config.requestBodyTpl")}>
                      <Textarea
                        rows={2}
                        value={form.config.auth_flow.request_body_tpl}
                        disabled={!form.config.auth_flow.enabled}
                        placeholder={t("supplier.config.requestBodyTplHint")}
                        onChange={(e) =>
                          updateAuthFlow({
                            request_body_tpl: e.target.value,
                          })
                        }
                        className="font-mono-tech"
                      />
                    </FormField>

                    {form.config.auth_flow.enabled && (
                      <InjectPreviewCard
                        compact
                        injectTo={form.config.auth_flow.inject_to}
                        injectKey={form.config.auth_flow.inject_key}
                        injectValueFormat={
                          form.config.auth_flow.inject_value_format
                        }
                      />
                    )}
                  </div>
                </div>
              </div>
            ) : hasActiveHttpAuth ? (
              <div className="space-y-3.5">
                <div className="grid grid-cols-1 md:grid-cols-2 gap-x-10 gap-y-2">
                  <DetailKeyValueGrid
                    variant="between"
                    items={[
                      {
                        key: "tokenUrl",
                        label: t("supplier.config.tokenUrl"),
                        value: authFlow?.token_url ? (
                          <CopyableText value={authFlow.token_url} />
                        ) : (
                          EMPTY_PLACEHOLDER
                        ),
                      },
                      {
                        key: "method",
                        label: t("supplier.config.method"),
                        mono: true,
                        value: authFlow?.method || EMPTY_PLACEHOLDER,
                      },
                      {
                        key: "credentials",
                        label: t("supplier.config.credentials"),
                        value:
                          credentialEntries.length > 0 ? (
                            <span className="inline-flex flex-wrap justify-end gap-1.5">
                              {credentialEntries.map(([k, v]) => (
                                <Badge
                                  key={k}
                                  variant="outline"
                                  className="font-mono-tech"
                                >
                                  {k}={v}
                                </Badge>
                              ))}
                            </span>
                          ) : (
                            <span className="text-muted-foreground">
                              {t("supplier.detail.noCredentials")}
                            </span>
                          ),
                      },
                    ]}
                  />

                  <DetailKeyValueGrid
                    variant="between"
                    items={[
                      {
                        key: "tokenJsonpath",
                        label: t("supplier.config.tokenJsonpath"),
                        mono: true,
                        value: authFlow?.token_jsonpath || EMPTY_PLACEHOLDER,
                      },
                      {
                        key: "expiryJsonpath",
                        label: t("supplier.config.expiryJsonpath"),
                        mono: true,
                        value: authFlow?.expiry_jsonpath || EMPTY_PLACEHOLDER,
                      },
                      {
                        key: "inject",
                        label: t("supplier.config.injectKey"),
                        mono: true,
                        value: `${authFlow?.inject_to || EMPTY_PLACEHOLDER} / ${authFlow?.inject_key || EMPTY_PLACEHOLDER} (${authFlow?.inject_value_format || EMPTY_PLACEHOLDER})`,
                      },
                    ]}
                  />
                </div>

                {authFlow?.request_body_tpl && (
                  <DetailSection
                    title={t("supplier.config.requestBodyTpl")}
                    divider
                  >
                    <pre className="rounded-md bg-muted/35 px-3 py-2 whitespace-pre-wrap break-all font-mono-tech text-xs leading-relaxed">
                      {authFlow.request_body_tpl}
                    </pre>
                  </DetailSection>
                )}
              </div>
            ) : isVaultOnly ? (
              <SettingRow
                label={t("upstreamConnector.authVaultSection")}
                layout="inline"
              >
                <div className="flex flex-wrap justify-end gap-1.5">
                  {credentialEntries.map(([k, v]) => (
                    <Badge
                      key={k}
                      variant="outline"
                      className="font-mono-tech"
                    >
                      {k}={v}
                    </Badge>
                  ))}
                </div>
              </SettingRow>
            ) : (
              <p className="text-xs text-muted-foreground">
                {t("supplier.detail.noCredentials")}
              </p>
            )}
          </EntityDetailCard>
        )}

        {editing && canWrite && (
          <StickySaveDock
            dirty={Boolean(editBaseline) && JSON.stringify(form) !== editBaseline}
            saving={submitting}
            onReset={() => {
              if (supplier) {
                const resetForm = supplierToForm(supplier);
                setForm(resetForm);
                setEditBaseline(JSON.stringify(resetForm));
                captureOriginBaseline(resetForm);
                setErrors({});
              }
            }}
            onSave={() => void handleSave()}
            saveTestId="supplier-detail-save-btn"
          />
        )}
        </div>

        {visitedTabs.has("channels") && lockedSupplier && (
          <div
            data-testid="supplier-channels-tab"
            className={
              activeTab === "channels"
                ? "flex flex-col flex-1 min-h-0 min-w-0"
                : "hidden"
            }
          >
            <ChannelListTab
              embedded
              active={activeTab === "channels"}
              refreshToken={overviewRefreshToken}
              lockedSupplier={lockedSupplier}
              onTotalChange={setChannelCount}
            />
          </div>
        )}
      </EntityDetailLayout>

      <ConfirmDialog
        open={deleteOpen}
        onClose={() => setDeleteOpen(false)}
        onConfirm={() => void handleConfirmDelete()}
        title={t("common.actions.delete")}
        description={t("supplier.messages.deleteConfirm", {
          name: supplier?.name ?? "",
        })}
        confirmLabel={t("common.confirm")}
        cancelLabel={t("common.cancel")}
        loading={deleting}
      />
    </>
  );
}
