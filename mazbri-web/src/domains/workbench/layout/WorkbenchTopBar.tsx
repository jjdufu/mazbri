import { useEffect, useRef, useState } from "react";
import { useNavigate } from "react-router";
import {
  ArrowLeft,
  ArrowLeftRight,
  ChevronDown,
  Download,
  Languages,
  Moon,
  Pencil,
  Plus,
  RefreshCw,
  Save,
  Sun,
  Upload,
  UploadCloud,
} from "lucide-react";
import {
  AutoThemeIcon,
  Button,
  IconButton,
  Popover,
  Tooltip,
  cn,
} from "@/components/ui";
import { LanguageEnum } from "@/enums/appEnum";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { formatThemeTooltip, useThemeStore } from "@/stores/theme";
import { canWriteUpstreamConnector } from "@/utils/ops/roles";
import {
  selectDirty,
  selectGateView,
  useWorkbenchStore,
} from "../store";

export interface WorkbenchTopBarProps {
  onBack: () => void;
}

export function WorkbenchTopBar({ onBack }: WorkbenchTopBarProps) {
  const { t, locale, toggleLocale } = useT();
  const navigate = useNavigate();
  const role = useAuthStore((s) => s.info.role);
  const canWrite = canWriteUpstreamConnector(role);
  const theme = useThemeStore((s) => s.theme);
  const wbThemeTooltip = formatThemeTooltip(theme, locale === LanguageEnum.ZH);
  const toggleTheme = useThemeStore((s) => s.toggleTheme);

  const draft = useWorkbenchStore((s) => s.draft);
  const recentDrafts = useWorkbenchStore((s) => s.recentDrafts);
  const transparentSuppliers = useWorkbenchStore((s) => s.transparentSuppliers);
  const publishForm = useWorkbenchStore((s) => s.publishForm);
  const saving = useWorkbenchStore((s) => s.saving);
  const saveError = useWorkbenchStore((s) => s.saveError);
  const publishing = useWorkbenchStore((s) => s.publishing);
  const dirty = useWorkbenchStore(selectDirty);
  const gate = useWorkbenchStore(selectGateView);

  const updateDraft = useWorkbenchStore((s) => s.updateDraft);
  const refreshSwitcherOptions = useWorkbenchStore(
    (s) => s.refreshSwitcherOptions,
  );
  const createBlankSession = useWorkbenchStore((s) => s.createBlankSession);
  const switchToDraft = useWorkbenchStore((s) => s.switchToDraft);
  const switchToSupplier = useWorkbenchStore((s) => s.switchToSupplier);
  const resyncFromLiveSupplier = useWorkbenchStore(
    (s) => s.resyncFromLiveSupplier,
  );
  const saveDraftExplicit = useWorkbenchStore((s) => s.saveDraftExplicit);
  const doExport = useWorkbenchStore((s) => s.doExport);
  const openPublish = useWorkbenchStore((s) => s.openPublish);
  const openSidebarTo = useWorkbenchStore((s) => s.openSidebarTo);
  const setShowImport = useWorkbenchStore((s) => s.setShowImport);

  const [switcherOpen, setSwitcherOpen] = useState(false);
  const [ioMenuOpen, setIoMenuOpen] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const renameInputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (renaming) {
      renameInputRef.current?.focus();
      renameInputRef.current?.select();
    }
  }, [renaming]);

  const isSupplierLinked = Boolean(draft?.linked_supplier_id);
  const isGateReady = gate.total > 0 && gate.ok >= gate.total;
  const sessionTitle =
    draft?.name?.trim() || t("upstreamConnector.untitledName");
  const sessionCode = isSupplierLinked
    ? publishForm.supplier_code || t("upstreamConnector.statusPublished")
    : draft?.draft_code || t("upstreamConnector.statusDraft");

  return (
    <header className="flex h-11 shrink-0 items-center justify-between gap-2 bg-transparent px-3">
      {/* Left: Back / Unified Session Switcher (includes Existing Drafts & Published Suppliers) */}
      <div className="flex min-w-0 flex-1 items-center gap-1.5 overflow-hidden">
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={onBack}
          title={t("common.actions.back")}
          aria-label={t("common.actions.back")}
          data-testid="wb-topbar-back"
        >
          <ArrowLeft className="h-3.5 w-3.5" />
          <span>{t("common.actions.back")}</span>
        </Button>

        {draft && (
          <>
            <span
              className="select-none text-xs text-muted-foreground/45"
              aria-hidden="true"
            >
              /
            </span>

            {renaming && canWrite ? (
              <input
                ref={renameInputRef}
                type="text"
                value={draft.name}
                onChange={(e) => updateDraft({ name: e.target.value })}
                onBlur={() => setRenaming(false)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" || e.key === "Escape") {
                    setRenaming(false);
                  }
                }}
                aria-label={t("upstreamConnector.fields.name")}
                placeholder={t("upstreamConnector.untitledName")}
                data-testid="wb-draft-name-input"
                className="h-7 w-56 rounded-md border border-xblue/60 bg-card px-2 text-xs font-semibold text-foreground outline-none ring-2 ring-xblue/20"
              />
            ) : (
              <Popover
                open={switcherOpen}
                onOpenChange={(next) => {
                  setSwitcherOpen(next);
                  if (next) void refreshSwitcherOptions();
                }}
                align="left"
                trigger={
                  <button
                    type="button"
                    onClick={() => {
                      const next = !switcherOpen;
                      setSwitcherOpen(next);
                      if (next) void refreshSwitcherOptions();
                    }}
                    title={t("upstreamConnector.switchSession")}
                    aria-label={t("upstreamConnector.switchSession")}
                    data-testid="wb-session-switcher"
                    className="inline-flex h-8 max-w-[340px] min-w-0 items-center gap-2 rounded-md px-2 text-xs text-foreground hover:bg-sidebar-hover transition-colors cursor-pointer"
                  >
                    <span
                      className={cn(
                        "h-1.5 w-1.5 shrink-0 rounded-full",
                        isSupplierLinked
                          ? "bg-success-fg"
                          : "bg-muted-foreground/65",
                      )}
                    />
                    <span className="truncate font-semibold">
                      {sessionTitle}
                    </span>
                    <span className="shrink-0 font-mono-tech text-[11px] text-muted-foreground">
                      {sessionCode}
                    </span>
                    <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                  </button>
                }
                contentClassName="w-76 p-1.5 space-y-1.5"
              >
                {canWrite && (
                  <div className="space-y-0.5">
                    <button
                      type="button"
                      onClick={() => {
                        setSwitcherOpen(false);
                        void createBlankSession(navigate);
                      }}
                      className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs font-medium text-primary hover:bg-primary-soft cursor-pointer"
                    >
                      <Plus className="h-3.5 w-3.5" />
                      <span>{t("upstreamConnector.newSession")}</span>
                    </button>

                    <button
                      type="button"
                      onClick={() => {
                        setSwitcherOpen(false);
                        setRenaming(true);
                      }}
                      className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-foreground hover:bg-hover-bg cursor-pointer"
                    >
                      <Pencil className="h-3.5 w-3.5 text-muted-foreground" />
                      <span>{t("upstreamConnector.renameSession")}</span>
                    </button>

                    {draft.linked_supplier_id && (
                      <button
                        type="button"
                        onClick={() => {
                          setSwitcherOpen(false);
                          void resyncFromLiveSupplier(navigate);
                        }}
                        className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-foreground hover:bg-hover-bg cursor-pointer"
                      >
                        <RefreshCw className="h-3.5 w-3.5 text-muted-foreground" />
                        <span>{t("upstreamConnector.resyncFromLive")}</span>
                      </button>
                    )}
                  </div>
                )}

                {recentDrafts.length > 0 && (
                  <div className="space-y-0.5 border-t border-border-subtle pt-1.5">
                    <div className="px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                      {t("upstreamConnector.recentDrafts")}
                    </div>
                    <div className="max-h-40 overflow-y-auto space-y-0.5">
                      {recentDrafts.slice(0, 12).map((d) => {
                        const isCurrent = d.id === draft.id;
                        return (
                          <button
                            key={d.id}
                            type="button"
                            onClick={() => {
                              setSwitcherOpen(false);
                              void switchToDraft(d.id, navigate);
                            }}
                            className={cn(
                              "flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-xs text-left cursor-pointer",
                              isCurrent
                                ? "bg-primary-soft text-primary font-medium"
                                : "text-foreground hover:bg-hover-bg",
                            )}
                          >
                            <span className="truncate">
                              {d.name || d.draft_code}
                            </span>
                            <span className="shrink-0 font-mono-tech text-[10.5px] text-muted-foreground">
                              {d.draft_code}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}

                {transparentSuppliers.length > 0 && (
                  <div className="space-y-0.5 border-t border-border-subtle pt-1.5">
                    <div className="px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                      {t("upstreamConnector.publishedSuppliers")}
                    </div>
                    <div className="max-h-44 overflow-y-auto space-y-0.5">
                      {transparentSuppliers.slice(0, 15).map((s) => {
                        const isCurrent = s.id === draft.linked_supplier_id;
                        return (
                          <button
                            key={s.id}
                            type="button"
                            onClick={() => {
                              setSwitcherOpen(false);
                              void switchToSupplier(s.id, navigate);
                            }}
                            className={cn(
                              "flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-xs text-left cursor-pointer",
                              isCurrent
                                ? "bg-primary-soft text-primary font-medium"
                                : "text-foreground hover:bg-hover-bg",
                            )}
                          >
                            <span className="truncate">
                              {s.name || s.supplier_code}
                            </span>
                            <span className="shrink-0 font-mono-tech text-[10.5px] text-muted-foreground">
                              {s.supplier_code}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}
              </Popover>
            )}
          </>
        )}
      </div>

      {/* Right: Language & Theme ALWAYS FIRST, zero shortcut markers */}
      <div className="flex shrink-0 items-center gap-1.5">
        <IconButton
          size="sm"
          onClick={toggleLocale}
          title={locale === LanguageEnum.ZH ? "English" : "中文"}
          aria-label={locale === LanguageEnum.ZH ? "语言" : "Language"}
          data-testid="wb-topbar-locale"
        >
          <Languages className="h-3.5 w-3.5" />
        </IconButton>

        <IconButton
          size="sm"
          onClick={toggleTheme}
          title={wbThemeTooltip}
          aria-label={wbThemeTooltip}
          data-testid="wb-topbar-theme"
        >
          {theme === "auto" ? (
            <AutoThemeIcon className="h-3.5 w-3.5 shrink-0" />
          ) : theme === "dark" ? (
            <Moon className="h-3.5 w-3.5 shrink-0" />
          ) : (
            <Sun className="h-3.5 w-3.5 shrink-0" />
          )}
        </IconButton>

        {draft && canWrite && (
          <>
            <span
              className="mx-0.5 h-4 w-px bg-border-subtle/80"
              aria-hidden="true"
            />

            <Popover
              open={ioMenuOpen}
              onOpenChange={setIoMenuOpen}
              align="right"
              matchTriggerWidth
              trigger={
                <Button
                  type="button"
                  variant="ghost"
                  size="md"
                  aria-label={t("upstreamConnector.importExport")}
                  onClick={() => setIoMenuOpen((v) => !v)}
                  data-testid="wb-topbar-io"
                  className="bg-btn-tonal hover:bg-btn-tonal-hover active:bg-btn-tonal-active text-foreground"
                >
                  <ArrowLeftRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                  <span className="hidden xl:inline">
                    {t("upstreamConnector.importExport")}
                  </span>
                  <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                </Button>
              }
              contentClassName="min-w-[116px] p-1 space-y-0.5"
            >
              <button
                type="button"
                onClick={() => {
                  setIoMenuOpen(false);
                  setShowImport(true);
                }}
                className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-foreground whitespace-nowrap hover:bg-hover-bg cursor-pointer"
              >
                <Upload className="h-3.5 w-3.5 text-muted-foreground" />
                <span>{t("upstreamConnector.import")}</span>
              </button>
              <button
                type="button"
                onClick={() => {
                  setIoMenuOpen(false);
                  void doExport(navigate);
                }}
                className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs text-foreground whitespace-nowrap hover:bg-hover-bg cursor-pointer"
              >
                <Download className="h-3.5 w-3.5 text-muted-foreground" />
                <span>{t("upstreamConnector.export")}</span>
              </button>
            </Popover>

            <Button
              type="button"
              variant="ghost"
              size="md"
              loading={saving}
              aria-label={t("upstreamConnector.saveDraft")}
              title={
                saveError
                  ? t("upstreamConnector.saveDraftFailed")
                  : dirty
                    ? t("upstreamConnector.unsaved")
                    : t("upstreamConnector.saveDraft")
              }
              onClick={() => void saveDraftExplicit(navigate)}
              data-testid="wb-topbar-save"
              className="bg-btn-tonal hover:bg-btn-tonal-hover active:bg-btn-tonal-active text-foreground"
            >
              {!saving && (
                <span className="relative inline-flex items-center">
                  <Save className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                  {(dirty || saveError) && (
                    <span
                      className={cn(
                        "absolute -right-0.5 -top-0.5 h-1.5 w-1.5 rounded-full",
                        saveError ? "bg-danger-fg" : "bg-warning-fg",
                      )}
                      aria-hidden="true"
                    />
                  )}
                </span>
              )}
              <span className="hidden xl:inline">
                {t("upstreamConnector.saveDraft")}
              </span>
            </Button>

            <button
              type="button"
              onClick={() => openSidebarTo("gate")}
              title={t("upstreamConnector.gateChecklist")}
              data-testid="wb-topbar-gate"
              className={cn(
                "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-md px-2.5 text-xs font-medium tabular-nums transition-colors cursor-pointer",
                isGateReady
                  ? "bg-success-fg/12 text-success-fg hover:bg-success-fg/18"
                  : "bg-btn-tonal text-foreground/85 hover:bg-btn-tonal-hover hover:text-foreground",
              )}
            >
              <span
                className={cn(
                  "h-1.5 w-1.5 rounded-full",
                  isGateReady ? "bg-success-fg" : "bg-warning-fg",
                )}
              />
              <span>
                {t("upstreamConnector.gateShort")} {gate.ok}/{gate.total}
              </span>
            </button>

            <Tooltip
              disabled={isGateReady}
              side="bottom"
              content={t("upstreamConnector.gateNotReadyTip", {
                ok: gate.ok,
                total: gate.total,
              })}
            >
              <Button
                type="button"
                variant="ghost"
                size="md"
                loading={publishing}
                onClick={() => void openPublish(navigate)}
                data-testid="wb-topbar-publish"
                className="bg-[var(--wb-publish-bg)] text-[var(--wb-publish-fg)] hover:bg-[var(--wb-publish-hover)] hover:text-[var(--wb-publish-fg)] active:bg-[var(--wb-publish-hover)]"
              >
                {!publishing && <UploadCloud className="h-3.5 w-3.5" />}
                <span>{t("upstreamConnector.publish")}</span>
              </Button>
            </Tooltip>
          </>
        )}
      </div>
    </header>
  );
}
