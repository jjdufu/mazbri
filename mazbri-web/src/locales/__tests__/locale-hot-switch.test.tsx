import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageEnum } from "@/enums/appEnum";
import { setLocale, useT } from "@/locales";
import enMessages from "../langs/en.json";
import zhMessages from "../langs/zh.json";

let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;

afterEach(async () => {
  setLocale(LanguageEnum.ZH);
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
});

test("U4: hot-switching zh <-> en updates labels immediately while preserving dirty form input state", async () => {
  setLocale(LanguageEnum.ZH);

  function DirtyFormHarness() {
    const { t } = useT();
    const [note, setNote] = useState("unsaved-draft-42");
    return (
      <form>
        <label data-testid="save-label">{t("common.save")}</label>
        <input
          data-testid="dirty-input"
          value={note}
          onChange={(e) => setNote(e.target.value)}
        />
      </form>
    );
  }

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  await act(async () => {
    root!.render(<DirtyFormHarness />);
  });

  const inputBefore = mountEl.querySelector<HTMLInputElement>(
    '[data-testid="dirty-input"]',
  );
  assert.ok(inputBefore);
  assert.equal(inputBefore.value, "unsaved-draft-42");
  assert.equal(
    mountEl.querySelector('[data-testid="save-label"]')?.textContent,
    zhMessages.common.save,
  );

  // Hot-switch to EN (dynamic import of en.json + dictVersion bump)
  await act(async () => {
    setLocale(LanguageEnum.EN);
    await new Promise((r) => setTimeout(r, 50));
  });

  const inputAfterEn = mountEl.querySelector<HTMLInputElement>(
    '[data-testid="dirty-input"]',
  );
  assert.equal(inputAfterEn, inputBefore, "Input DOM node must not remount on locale switch");
  assert.equal(inputAfterEn?.value, "unsaved-draft-42");
  assert.equal(
    mountEl.querySelector('[data-testid="save-label"]')?.textContent,
    enMessages.common.save,
  );

  // Hot-switch back to ZH
  await act(async () => {
    setLocale(LanguageEnum.ZH);
  });

  assert.equal(
    mountEl.querySelector('[data-testid="save-label"]')?.textContent,
    zhMessages.common.save,
  );
  assert.equal(inputAfterEn?.value, "unsaved-draft-42");
});
