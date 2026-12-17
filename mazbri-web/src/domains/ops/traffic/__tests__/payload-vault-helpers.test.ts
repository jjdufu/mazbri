import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { afterEach, mock, test } from "node:test";
import { fileURLToPath } from "node:url";
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import type {
  CallMonitorItem,
  PayloadVaultPreviewResponse,
} from "@/types/api/call-monitor";
import httpApi from "@/utils/http";
import { HttpError } from "@/utils/http/error";
import {
  PayloadVaultSection,
  PayloadVaultStepUpModal,
} from "../PayloadVaultSection";
import {
  PAYLOAD_VAULT_SEQUENCE,
  buildPayloadVaultLookupRequest,
  buildSafeExportZipFilename,
  classifyVaultExportError,
  classifyVaultStepUpError,
  matchVaultKeySequence,
  shouldIgnoreVaultKeyEvent,
  validateExportPasswords,
  type KeystrokeEntry,
} from "../payload-vault-helpers";

let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;

afterEach(async () => {
  mock.restoreAll();
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
});

test("shouldIgnoreVaultKeyEvent ignores form inputs, contentEditable, repeats, and modifier keys", () => {
  assert.equal(shouldIgnoreVaultKeyEvent({ code: "Digit8" }), false);
  assert.equal(shouldIgnoreVaultKeyEvent({ code: "Digit8", repeat: true }), true);
  assert.equal(shouldIgnoreVaultKeyEvent({ code: "Digit8", ctrlKey: true }), true);
  assert.equal(shouldIgnoreVaultKeyEvent({ code: "Digit8", altKey: true }), true);
  assert.equal(shouldIgnoreVaultKeyEvent({ code: "Digit8", metaKey: true }), true);
  assert.equal(
    shouldIgnoreVaultKeyEvent({ code: "Digit8", target: { tagName: "input" } }),
    true,
  );
  assert.equal(
    shouldIgnoreVaultKeyEvent({ code: "Digit8", target: { tagName: "TEXTAREA" } }),
    true,
  );
  assert.equal(
    shouldIgnoreVaultKeyEvent({ code: "Digit8", target: { tagName: "SELECT" } }),
    true,
  );
  assert.equal(
    shouldIgnoreVaultKeyEvent({
      code: "Digit8",
      target: { tagName: "DIV", isContentEditable: true },
    }),
    true,
  );
  assert.equal(
    shouldIgnoreVaultKeyEvent({
      code: "Digit8",
      target: { tagName: "DIV", isContentEditable: false },
    }),
    false,
  );
});

test("matchVaultKeySequence matches 8-9-7-5-7 within 2000ms and rejects expired or broken sequences", () => {
  let buf: KeystrokeEntry[] = [];
  for (let i = 0; i < PAYLOAD_VAULT_SEQUENCE.length - 1; i += 1) {
    const step = matchVaultKeySequence(
      buf,
      PAYLOAD_VAULT_SEQUENCE[i]!,
      1000 + i * 250,
    );
    assert.equal(step.matched, false);
    buf = step.nextBuffer;
  }
  const hit = matchVaultKeySequence(buf, "Digit7", 2000);
  assert.equal(hit.matched, true);
  assert.deepEqual(hit.nextBuffer, []);

  // Interrupted sequence does not match
  let interrupted: KeystrokeEntry[] = [];
  for (const code of ["Digit8", "Digit9", "Digit7", "KeyA", "Digit5", "Digit7"]) {
    const step = matchVaultKeySequence(interrupted, code, 5000);
    assert.equal(step.matched, false);
    interrupted = step.nextBuffer;
  }

  // Expired window (> 2000ms) does not match
  const stale = matchVaultKeySequence(
    [
      { code: "Digit8", at: 1000 },
      { code: "Digit9", at: 1100 },
      { code: "Digit7", at: 1200 },
      { code: "Digit5", at: 1300 },
    ],
    "Digit7",
    3500,
  );
  assert.equal(stale.matched, false);
});

test("buildPayloadVaultLookupRequest extracts raw request_id and timestamp_ns from detail", () => {
  const baseItem: CallMonitorItem = {
    timestamp: "2026-12-17T00:00:00Z",
    serial_no: "00112233-4455-6677-8899-aabbccddeeff",
    trace_id: "trace-1",
    tenant_id: "tenant-uuid",
    tenant_name: "Tenant A",
    supplier: "Sup",
    channel_name: "Ch",
    duration_us: 1000,
    upstream_service_time_us: 800,
    internal_us: 200,
    post_response_us: 50,
    status_code: 200,
    success: true,
    detail: {
      tenant_id: "tenant-uuid",
      product_id: "prod-1",
      timestamp_ns: "1797552000123456789",
      request_id: "00112233445566778899aabbccddeeff",
      event_id: "evt-9",
      attempt_order: 2,
      payload_stored: true,
    },
  };

  assert.deepEqual(buildPayloadVaultLookupRequest(baseItem), {
    tenant_id: "tenant-uuid",
    product_id: "prod-1",
    timestamp_ns: "1797552000123456789",
    request_id: "00112233445566778899aabbccddeeff",
    event_id: "evt-9",
    attempt_order: 2,
  });

  // Not stored -> null
  assert.equal(
    buildPayloadVaultLookupRequest({
      ...baseItem,
      detail: { ...baseItem.detail, payload_stored: false },
    }),
    null,
  );
});

test("vault error classification and export password validation", () => {
  assert.equal(
    classifyVaultStepUpError(new HttpError("forbidden", 403)),
    "forbidden",
  );
  assert.equal(
    classifyVaultStepUpError(
      new HttpError("reused", 409, { data: { code: "CODE_REUSED" } }),
    ),
    "reused",
  );
  assert.equal(
    classifyVaultStepUpError(new HttpError("bad", 400)),
    "invalid",
  );
  assert.equal(
    classifyVaultExportError(
      new HttpError("expired", 403, {
        data: { code: "TICKET_INVALID_OR_EXPIRED" },
      }),
    ),
    "ticket_expired",
  );
  assert.equal(
    classifyVaultExportError(new HttpError("rate", 429)),
    "rate_limited",
  );

  assert.deepEqual(validateExportPasswords("short", "short"), {
    passwordError: "tooShort",
  });
  assert.deepEqual(validateExportPasswords("longenough1", "different2"), {
    confirmError: "mismatch",
  });
  assert.deepEqual(validateExportPasswords("validPass8!", "validPass8!"), {});
  assert.equal(
    buildSafeExportZipFilename("req/1:2", 3),
    "call_req_1_2_3.zip",
  );
});

test("CallMonitorPanel excludes timestamp_ns from DETAIL_EXPORT_EXCLUDED_KEYS while preserving sha256/payload_stored/served_by", () => {
  const dir = path.dirname(fileURLToPath(import.meta.url));
  const panelSource = readFileSync(
    path.resolve(dir, "../CallMonitorPanel.tsx"),
    "utf8",
  );
  const blockMatch = panelSource.match(
    /const DETAIL_EXPORT_EXCLUDED_KEYS = new Set\(\[([\s\S]*?)\]\)/,
  );
  assert.ok(blockMatch);
  const excludedBlock = blockMatch[1]!;
  assert.ok(excludedBlock.includes('"timestamp_ns"'));
  assert.equal(excludedBlock.includes('"request_body_sha256"'), false);
  assert.equal(excludedBlock.includes('"response_body_sha256"'), false);
  assert.equal(excludedBlock.includes('"payload_stored"'), false);
  assert.equal(excludedBlock.includes('"served_by"'), false);
});

test("PayloadVaultSection renders plaintext when active and wipes immediately on expiry", async () => {
  const lookup = {
    tenant_id: "tenant-1",
    product_id: "prod-1",
    timestamp_ns: "1797552000123456789",
    request_id: "req-raw-1",
    event_id: "evt-1",
    attempt_order: 0,
  };

  mock.method(httpApi, "post", async () => {
    const resp: PayloadVaultPreviewResponse = {
      request_body: '{"id_no":"110101199001011234"}',
      response_body: '{"score":99}',
      truncated: true,
      original_bytes: 131072,
      omitted_base64_paths: ["$.image_base64"],
    };
    return resp;
  });

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  // Masked by default
  await act(async () => {
    root!.render(
      React.createElement(PayloadVaultSection, {
        lookupRequest: lookup,
        vaultActive: false,
        vaultEpoch: 0,
        onVaultExpired: () => {},
      }),
    );
  });
  assert.equal(
    mountEl.querySelector('[data-testid="payload-vault-section"]'),
    null,
  );

  // Active -> fetches and renders plaintext + truncation pills
  await act(async () => {
    root!.render(
      React.createElement(PayloadVaultSection, {
        lookupRequest: lookup,
        vaultActive: true,
        vaultEpoch: 1,
        onVaultExpired: () => {},
      }),
    );
    await new Promise((r) => setTimeout(r, 15));
  });

  assert.ok(mountEl.querySelector('[data-testid="payload-vault-section"]'));
  assert.ok(
    mountEl
      .querySelector('[data-testid="payload-vault-request-body"]')
      ?.textContent?.includes("110101199001011234"),
  );
  assert.ok(
    mountEl
      .querySelector('[data-testid="payload-vault-response-body"]')
      ?.textContent?.includes('"score": 99'),
  );
  assert.ok(mountEl.textContent?.includes("$.image_base64"));

  // Window expires -> immediate auto-wipe from DOM
  await act(async () => {
    root!.render(
      React.createElement(PayloadVaultSection, {
        lookupRequest: lookup,
        vaultActive: false,
        vaultEpoch: 1,
        onVaultExpired: () => {},
      }),
    );
  });
  assert.equal(
    mountEl.querySelector('[data-testid="payload-vault-section"]'),
    null,
  );
});

test("PayloadVaultStepUpModal handles 403 silent close and 409 CODE_REUSED inline error", async () => {
  let closeCount = 0;
  let unlockedSecs = 0;

  let mode: "403" | "409" = "409";
  mock.method(httpApi, "post", async () => {
    if (mode === "403") {
      throw new HttpError("Forbidden", 403, { data: { code: "FORBIDDEN" } });
    }
    throw new HttpError("Conflict", 409, { data: { code: "CODE_REUSED" } });
  });

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  await act(async () => {
    root!.render(
      React.createElement(PayloadVaultStepUpModal, {
        open: true,
        onClose: () => {
          closeCount += 1;
        },
        onUnlocked: (secs) => {
          unlockedSecs = secs;
        },
      }),
    );
  });

  const input = document.body.querySelector<HTMLInputElement>(
    "#payload-vault-totp-code",
  );
  const form = document.body
    .querySelector('[data-testid="payload-vault-step-up-modal"]')
    ?.querySelector("form");
  assert.ok(input);
  assert.ok(form);

  // Set input value via native setter for React controlled input
  const valueSetter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value",
  )?.set;
  await act(async () => {
    valueSetter?.call(input, "123456");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });

  // 409 CODE_REUSED -> inline error, modal remains open
  await act(async () => {
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await new Promise((r) => setTimeout(r, 10));
  });
  assert.equal(closeCount, 0);
  assert.equal(unlockedSecs, 0);
  assert.ok(
    document.body
      .querySelector('[data-testid="payload-vault-step-up-modal"]')
      ?.textContent?.includes("备用恢复码"),
  );

  // 403 FORBIDDEN -> silent close
  mode = "403";
  await act(async () => {
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await new Promise((r) => setTimeout(r, 10));
  });
  assert.equal(closeCount, 1);
  assert.equal(unlockedSecs, 0);
});
