import { useCallback, useEffect, useRef, useState } from "react";
import { useLocation } from "react-router";
import { StickySaveDock } from "@/components/ui";
import {
  BasicSettingsTab,
  type BasicSettingsTabHandle,
} from "./BasicSettingsTab";
import { PlatformLicenseTab } from "./PlatformLicenseTab";
import {
  SecurityPolicyTab,
  type SecurityPolicyTabHandle,
} from "./SecurityPolicyTab";

export function SystemSettingsPage() {
  const location = useLocation();
  const [basicDirty, setBasicDirty] = useState(false);
  const [securityDirty, setSecurityDirty] = useState(false);
  const [basicSaving, setBasicSaving] = useState(false);
  const [securitySaving, setSecuritySaving] = useState(false);
  const [licenseOpen, setLicenseOpen] = useState(
    () => location.hash === "#license",
  );

  const basicActionRef = useRef<BasicSettingsTabHandle | null>(null);
  const securityActionRef = useRef<SecurityPolicyTabHandle | null>(null);
  const securityRef = useRef<HTMLDivElement | null>(null);
  const licenseRef = useRef<HTMLDivElement | null>(null);

  const isDirty = basicDirty || securityDirty;
  const isSaving = basicSaving || securitySaving;

  useEffect(() => {
    const onBeforeUnload = (e: BeforeUnloadEvent) => {
      if (!isDirty) return;
      e.preventDefault();
      e.returnValue = "";
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => window.removeEventListener("beforeunload", onBeforeUnload);
  }, [isDirty]);

  useEffect(() => {
    if (location.hash === "#license") {
      setLicenseOpen(true);
      requestAnimationFrame(() => {
        licenseRef.current?.scrollIntoView({
          behavior: "smooth",
          block: "start",
        });
      });
    } else if (location.hash === "#security") {
      requestAnimationFrame(() => {
        securityRef.current?.scrollIntoView({
          behavior: "smooth",
          block: "start",
        });
      });
    }
  }, [location.hash]);

  const handleSaveAll = useCallback(async () => {
    if (basicDirty) {
      const ok = await basicActionRef.current?.save();
      if (!ok) return;
    }
    if (securityDirty) {
      await securityActionRef.current?.saveDirty();
    }
  }, [basicDirty, securityDirty]);

  const handleResetAll = useCallback(() => {
    if (basicDirty) {
      basicActionRef.current?.reset();
    }
    if (securityDirty) {
      securityActionRef.current?.resetDirty();
    }
  }, [basicDirty, securityDirty]);

  return (
    <div className="space-y-6 pb-8 min-w-0" data-testid="system-settings-page">
      <BasicSettingsTab
        actionRef={basicActionRef}
        onDirtyChange={setBasicDirty}
        onSavingChange={setBasicSaving}
      />

      <div ref={securityRef} id="security" className="scroll-mt-16">
        <SecurityPolicyTab
          actionRef={securityActionRef}
          onDirtyChange={setSecurityDirty}
          onSavingChange={setSecuritySaving}
        />
      </div>

      <div ref={licenseRef} id="license" className="scroll-mt-16">
        <PlatformLicenseTab
          expanded={licenseOpen}
          onExpandedChange={setLicenseOpen}
        />
      </div>

      <StickySaveDock
        dirty={isDirty}
        saving={isSaving}
        onReset={handleResetAll}
        onSave={() => void handleSaveAll()}
        saveTestId="system-settings-save-btn"
      />
    </div>
  );
}
