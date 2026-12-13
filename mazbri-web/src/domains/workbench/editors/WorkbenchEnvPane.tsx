import React, { useMemo, useRef, useState } from "react";
import { Check, Download, Plus, Trash2, Upload } from "lucide-react";
import { Badge, Button, Input, cn } from "@/components/ui";
import { useT } from "@/locales";
import {
  kvEnabledCount,
  type KvRow,
} from "../engine/workbenchHelpers";
import {
  selectActiveNamedEnv,
  selectCanWriteWorkbench,
  useWorkbenchStore,
} from "../store";
import { WorkbenchFieldSection } from "./WorkbenchForm";
import { WorkbenchKvRows } from "./WorkbenchKvRows";

export function WorkbenchEnvPane() {
  const { t } = useT();
  const state = useWorkbenchStore();
  const envState = state.envState;
  const activeNamedEnv = useMemo(() => selectActiveNamedEnv(state), [state]);
  const canWrite = useMemo(() => selectCanWriteWorkbench(state), [state]);

  const [newEnvName, setNewEnvName] = useState("");
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const handleCreateEnv = () => {
    const trimmed = newEnvName.trim();
    if (!trimmed) return;
    state.addNamedEnv(trimmed);
    setNewEnvName("");
  };

  const handleFileImport = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    e.target.value = "";
    if (!file) return;
    const text = await file.text();
    state.importEnvFromText(text);
  };

  const updateGlobalRows = (nextRows: KvRow[]) => {
    state.setEnvState((prev) => ({
      ...prev,
      globalRows: nextRows,
    }));
  };

  const updateNamedEnvRows = (envId: string, nextRows: KvRow[]) => {
    state.setEnvState((prev) => ({
      ...prev,
      environments: prev.environments.map((env) =>
        env.id === envId ? { ...env, rows: nextRows } : env,
      ),
    }));
  };

  const activeRows = activeNamedEnv ? activeNamedEnv.rows : envState.globalRows;
  const handleActiveRowsChange = (nextRows: KvRow[]) => {
    if (activeNamedEnv) {
      updateNamedEnvRows(activeNamedEnv.id, nextRows);
    } else {
      updateGlobalRows(nextRows);
    }
  };

  return (
    <div className="flex w-full flex-col gap-5">
      <input
        ref={fileInputRef}
        type="file"
        accept=".json,application/json"
        hidden
        onChange={(e) => void handleFileImport(e)}
      />

      <WorkbenchFieldSection
        title={t("upstreamConnector.envTabSectionTitle")}
        actions={
          <div className="flex items-center gap-1.5">
            {canWrite && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => fileInputRef.current?.click()}
              >
                <Upload className="h-3.5 w-3.5" />
                {t("upstreamConnector.import")}
              </Button>
            )}
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => state.exportEnvToFile()}
            >
              <Download className="h-3.5 w-3.5" />
              {t("upstreamConnector.export")}
            </Button>
          </div>
        }
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              onClick={() => state.setActiveEnv(null)}
              className={cn(
                "inline-flex h-8 items-center gap-1.5 rounded-md border px-2.5 text-xs font-medium transition-colors cursor-pointer",
                !envState.activeEnvId
                  ? "border-primary/50 bg-primary-soft text-primary"
                  : "border-control-border bg-control-bg text-foreground hover:bg-hover-bg",
              )}
            >
              {!envState.activeEnvId && <Check className="h-3 w-3" />}
              <span>{t("upstreamConnector.globalEnv")}</span>
              <Badge variant="neutral" className="px-1.5 py-0 text-[10px]">
                {kvEnabledCount(envState.globalRows)}
              </Badge>
            </button>

            {envState.environments.map((env) => {
              const isActive = env.id === envState.activeEnvId;
              return (
                <button
                  key={env.id}
                  type="button"
                  onClick={() => state.setActiveEnv(env.id)}
                  className={cn(
                    "inline-flex h-8 items-center gap-1.5 rounded-md border px-2.5 text-xs font-medium transition-colors cursor-pointer",
                    isActive
                      ? "border-primary/50 bg-primary-soft text-primary"
                      : "border-control-border bg-control-bg text-foreground hover:bg-hover-bg",
                  )}
                >
                  {isActive && <Check className="h-3 w-3" />}
                  <span>{env.name}</span>
                  <Badge variant="neutral" className="px-1.5 py-0 text-[10px]">
                    {kvEnabledCount(env.rows)}
                  </Badge>
                </button>
              );
            })}
          </div>

          {canWrite && (
            <div className="flex items-center gap-1.5">
              <Input
                value={newEnvName}
                onChange={(e) => setNewEnvName(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    handleCreateEnv();
                  }
                }}
                placeholder={t("upstreamConnector.envNamePlaceholder")}
                aria-label={t("upstreamConnector.newEnv")}
                className="h-8 w-44"
              />
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={!newEnvName.trim()}
                onClick={handleCreateEnv}
              >
                <Plus className="h-3.5 w-3.5" />
                {t("upstreamConnector.newEnv")}
              </Button>
              {activeNamedEnv && (
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  className="text-danger-fg hover:bg-danger-fg/10"
                  onClick={() => state.deleteNamedEnv(activeNamedEnv.id)}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  {t("upstreamConnector.deleteEnv")}
                </Button>
              )}
            </div>
          )}
        </div>
      </WorkbenchFieldSection>

      <div className="border-t border-border-subtle/60 pt-4">
        <WorkbenchKvRows
          rows={activeRows}
          onChange={handleActiveRowsChange}
          title={
            activeNamedEnv
              ? `${activeNamedEnv.name} · ${t("upstreamConnector.envVars")}`
              : `${t("upstreamConnector.globalEnv")} · ${t("upstreamConnector.envVars")}`
          }
          addTitle={t("upstreamConnector.addEnv")}
          clearTitle={t("upstreamConnector.clearKv")}
          disabled={!canWrite}
          maskPreview={!canWrite}
        />
      </div>
    </div>
  );
}
