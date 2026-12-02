import React, { useEffect, useMemo, useState } from "react";
import {
  FormField,
  SegmentedControl,
  Select,
  type SelectOptionItem,
} from "@/components/ui";
import { useT } from "@/locales";
import {
  CRYPTO_SUITES,
  dataAlgorithmOptions,
  findAlgorithm,
  findSuite,
  macAlgorithmOptions,
  type CryptoAlgorithmMeta,
  type CryptoSuiteMeta,
} from "./cryptoCatalog";
import {
  applySelectionModeChange,
  detectLegacyAlgorithms,
  resolveInitialSelectionMode,
  type CryptoSelectionMode,
  type CryptoSuiteSelectValue,
} from "./cryptoSuiteState";

export type { CryptoSuiteSelectValue };

export interface CryptoSuiteSelectProps {
  value: CryptoSuiteSelectValue;
  onChange: (next: CryptoSuiteSelectValue) => void;
  disabled?: boolean;
  /** 仅超级管理员可选择旧版兼容算法（allow_insecure） */
  canToggleInsecure?: boolean;
}

export function CryptoSuiteSelect({
  value,
  onChange,
  disabled = false,
  canToggleInsecure = false,
}: CryptoSuiteSelectProps) {
  const { t } = useT();
  const [selectionMode, setSelectionMode] = useState<CryptoSelectionMode>(() =>
    resolveInitialSelectionMode(value),
  );

  useEffect(() => {
    if (value.suite) {
      setSelectionMode("suite");
    } else if (value.dataAlg || value.macAlg) {
      setSelectionMode("custom");
    }
  }, [value.suite, value.dataAlg, value.macAlg]);

  const includeLegacy = canToggleInsecure || value.allowInsecure;
  const dataOptions = useMemo(
    () => dataAlgorithmOptions(includeLegacy),
    [includeLegacy],
  );
  const macOptions = useMemo(
    () => macAlgorithmOptions(includeLegacy),
    [includeLegacy],
  );
  const selectedSuite = useMemo(() => findSuite(value.suite), [value.suite]);

  const selectedSuiteHint = useMemo(() => {
    if (!selectedSuite) return "";
    const mac =
      selectedSuite.macAlg ?? t("tenant.transportEncryption.hints.noMac");
    return t("tenant.transportEncryption.hints.suiteFollows", {
      data: selectedSuite.dataAlg,
      mac,
    });
  }, [selectedSuite, t]);

  const macRequired = useMemo(() => {
    const alg =
      findAlgorithm(value.dataAlg) ??
      (selectedSuite ? findAlgorithm(selectedSuite.dataAlg) : undefined);
    return Boolean(alg?.requireMac);
  }, [value.dataAlg, selectedSuite]);

  const patch = (partial: Partial<CryptoSuiteSelectValue>) => {
    onChange({ ...value, ...partial });
  };

  const handleModeChange = (nextMode: CryptoSelectionMode) => {
    setSelectionMode(nextMode);
    const next = applySelectionModeChange(value, nextMode);
    if (canToggleInsecure) {
      next.allowInsecure =
        nextMode === "custom" &&
        detectLegacyAlgorithms({ dataAlg: next.dataAlg, macAlg: next.macAlg })
          .length > 0;
    }
    onChange(next);
  };

  const handleSuiteChange = (nextSuiteId: string) => {
    const suiteId = nextSuiteId || null;
    if (!suiteId) {
      patch({ suite: null });
      return;
    }
    patch({
      suite: suiteId,
      dataAlg: null,
      macAlg: null,
      allowInsecure: canToggleInsecure ? false : value.allowInsecure,
    });
  };

  const handleDataAlgChange = (nextDataAlg: string) => {
    const dataAlg = nextDataAlg || null;
    const meta = findAlgorithm(dataAlg);
    const macAlg = meta?.requireMac ? value.macAlg : null;
    patch({
      suite: null,
      dataAlg,
      macAlg,
      allowInsecure: canToggleInsecure
        ? detectLegacyAlgorithms({ dataAlg, macAlg }).length > 0
        : value.allowInsecure,
    });
  };

  const handleMacAlgChange = (nextMacAlg: string) => {
    const macAlg = nextMacAlg || null;
    patch({
      suite: null,
      macAlg,
      allowInsecure: canToggleInsecure
        ? detectLegacyAlgorithms({ dataAlg: value.dataAlg, macAlg }).length > 0
        : value.allowInsecure,
    });
  };

  const suiteSelectOptions = useMemo<SelectOptionItem[]>(
    () =>
      CRYPTO_SUITES.map((suite: CryptoSuiteMeta) => ({
        value: suite.id,
        text: t(suite.labelKey),
        label: <span className="truncate">{t(suite.labelKey)}</span>,
      })),
    [t],
  );

  const dataSelectOptions = useMemo<SelectOptionItem[]>(
    () =>
      dataOptions.map((alg: CryptoAlgorithmMeta) => ({
        value: alg.id,
        text: alg.label,
        label: <span className="font-mono-tech">{alg.label}</span>,
      })),
    [dataOptions],
  );

  const macSelectOptions = useMemo<SelectOptionItem[]>(
    () => [
      {
        value: "",
        text: t("tenant.transportEncryption.hints.noMac"),
        label: (
          <span className="text-muted-foreground">
            {t("tenant.transportEncryption.hints.noMac")}
          </span>
        ),
      },
      ...macOptions.map((alg: CryptoAlgorithmMeta) => ({
        value: alg.id,
        text: alg.label,
        label: <span className="font-mono-tech">{alg.label}</span>,
      })),
    ],
    [macOptions, t],
  );

  return (
    <div className={`space-y-3.5 ${disabled ? "opacity-65" : ""}`}>
      <div className="flex flex-wrap items-center gap-4">
        <SegmentedControl<CryptoSelectionMode>
          value={selectionMode}
          onChange={handleModeChange}
          items={[
            {
              key: "suite",
              label: t("tenant.transportEncryption.modes.suite"),
              disabled,
            },
            {
              key: "custom",
              label: t("tenant.transportEncryption.modes.custom"),
              disabled,
            },
          ]}
        />
      </div>

      {selectionMode === "suite" ? (
        <FormField
          label={t("tenant.transportEncryption.modes.suite")}
          hint={selectedSuiteHint || undefined}
        >
          <Select
            value={value.suite ?? ""}
            onChange={(e) => handleSuiteChange(e.target.value)}
            disabled={disabled}
            placeholder={t("tenant.transportEncryption.placeholders.selectSuite")}
            options={suiteSelectOptions}
            className="w-64 max-w-full"
          />
        </FormField>
      ) : (
        <div className="flex flex-wrap items-start gap-4">
          <FormField label={t("tenant.transportEncryption.fields.dataAlg")}>
            <Select
              value={value.dataAlg ?? ""}
              onChange={(e) => handleDataAlgChange(e.target.value)}
              disabled={disabled}
              placeholder={t(
                "tenant.transportEncryption.placeholders.selectDataAlg",
              )}
              options={dataSelectOptions}
              className="w-52 max-w-full"
            />
          </FormField>
          <FormField
            label={t("tenant.transportEncryption.fields.macAlg")}
            required={macRequired}
            hint={
              macRequired
                ? t("tenant.transportEncryption.hints.macRequired")
                : undefined
            }
          >
            <Select
              value={value.macAlg ?? ""}
              onChange={(e) => handleMacAlgChange(e.target.value)}
              disabled={disabled}
              placeholder={t(
                "tenant.transportEncryption.placeholders.selectMacAlg",
              )}
              options={macSelectOptions}
              className="w-52 max-w-full"
            />
          </FormField>
        </div>
      )}
    </div>
  );
}
