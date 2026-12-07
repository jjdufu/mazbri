import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import {
  centsToYuanString,
  formatMoney,
  parseDisplayWallClockMs,
  yuanToCentsExact,
} from "@/utils/format";
import { useAbortableRequest } from "@/utils/http/useAbortableRequest";

let mountEl: HTMLDivElement | null = null;
let root: Root | null = null;

afterEach(async () => {
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  mountEl?.remove();
  mountEl = null;
});

test("bill adjustments sequence guard aborts superseded request and ignores stale response", async () => {
  const resolvers: Record<string, (rows: string[]) => void> = {};
  const signals: Record<string, AbortSignal> = {};
  let triggerLoad!: (billId: string) => Promise<void>;

  function AdjustmentHarness() {
    const req = useAbortableRequest();
    const [items, setItems] = useState<string[]>([]);

    triggerLoad = async (billId: string) => {
      const { signal, isCurrent } = req.begin();
      signals[billId] = signal;
      const rows = await new Promise<string[]>((resolve) => {
        resolvers[billId] = resolve;
      });
      if (!isCurrent()) return;
      setItems(rows);
    };

    return <div data-testid="adj-items">{items.join(",")}</div>;
  }

  mountEl = document.createElement("div");
  document.body.appendChild(mountEl);
  root = createRoot(mountEl);

  await act(async () => {
    root!.render(<AdjustmentHarness />);
  });

  // Kick off slow bill-A fetch, then supersede with bill-B fetch.
  const pA = triggerLoad("bill-A");
  const pB = triggerLoad("bill-B");

  assert.equal(signals["bill-A"]?.aborted, true, "superseded bill-A signal must abort");
  assert.equal(signals["bill-B"]?.aborted, false, "latest bill-B signal stays active");

  await act(async () => {
    resolvers["bill-B"]!(["adj-B-1", "adj-B-2"]);
    await pB;
  });
  assert.equal(
    mountEl.querySelector('[data-testid="adj-items"]')?.textContent,
    "adj-B-1,adj-B-2",
  );

  // Now resolve stale bill-A out of order; sequence guard must discard it.
  await act(async () => {
    resolvers["bill-A"]!(["stale-A-1"]);
    await pA;
  });
  assert.equal(
    mountEl.querySelector('[data-testid="adj-items"]')?.textContent,
    "adj-B-1,adj-B-2",
  );
});

test("U2: exact yuan/cents conversion and UTC+8 wall-clock parsing without IEEE-754 drift", () => {
  assert.equal(yuanToCentsExact("19.99"), 1999);
  assert.equal(yuanToCentsExact(19.99), 1999);
  assert.equal(yuanToCentsExact("0.01"), 1);
  assert.equal(yuanToCentsExact("0.1"), 10);
  assert.equal(yuanToCentsExact("123456.78"), 12345678);
  assert.equal(yuanToCentsExact("1.999"), null);
  assert.equal(yuanToCentsExact("-5"), null);
  assert.equal(yuanToCentsExact(""), null);

  assert.equal(centsToYuanString(1999), "19.99");
  assert.equal(centsToYuanString(1), "0.01");
  assert.equal(centsToYuanString(-5), "-0.05");
  assert.equal(formatMoney("19.990000"), "19.99");
  assert.equal(formatMoney("0.002500"), "0.0025");
  assert.equal(formatMoney("10000.5"), "10,000.50");

  assert.equal(
    parseDisplayWallClockMs("2026-05-01 00:00:00"),
    Date.parse("2026-04-30T16:00:00.000Z"),
  );
});
