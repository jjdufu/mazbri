import { useEffect, useRef, useState } from "react";
import { useLocation } from "react-router";
import { BasicSettingsTab } from "./BasicSettingsTab";
import { PlatformLicenseTab } from "./PlatformLicenseTab";
import { SecurityPolicyTab } from "./SecurityPolicyTab";

export function SystemSettingsPage() {
  const location = useLocation();
  const [basicDirty, setBasicDirty] = useState(false);
  const [securityDirty, setSecurityDirty] = useState(false);
  const [licenseOpen, setLicenseOpen] = useState(
    () => location.hash === "#license",
  );

  const securityRef = useRef<HTMLDivElement | null>(null);
  const licenseRef = useRef<HTMLDivElement | null>(null);

  const isDirty = basicDirty || securityDirty;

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
        licenseRef.current?.scrollIntoView({ behavior: "smooth", block: "start" });
      });
    } else if (location.hash === "#security") {
      requestAnimationFrame(() => {
        securityRef.current?.scrollIntoView({ behavior: "smooth", block: "start" });
      });
    }
  }, [location.hash]);

  return (
    <div className="space-y-6 pb-8 min-w-0" data-testid="system-settings-page">
      <BasicSettingsTab onDirtyChange={setBasicDirty} />

      <div ref={securityRef} id="security" className="scroll-mt-16">
        <SecurityPolicyTab onDirtyChange={setSecurityDirty} />
      </div>

      <div ref={licenseRef} id="license" className="scroll-mt-16">
        <PlatformLicenseTab
          expanded={licenseOpen}
          onExpandedChange={setLicenseOpen}
        />
      </div>
    </div>
  );
}
