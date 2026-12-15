import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { formatMiddleEllipsis } from "../CopyableText";

describe("formatMiddleEllipsis", () => {
  it("keeps strings up to head+tail+4 characters intact", () => {
    assert.equal(formatMiddleEllipsis("xinghe-ins-tech"), "xinghe-ins-tech");
    assert.equal(formatMiddleEllipsis("12345678901234567890"), "12345678901234567890");
  });

  it("shortens long UUIDs, trace IDs, and fingerprints preserving head and tail", () => {
    assert.equal(
      formatMiddleEllipsis("01a27926-7bdd-7563-80ea-65325d467dc7"),
      "01a27926...5d467dc7",
    );
    assert.equal(
      formatMiddleEllipsis("49fe3884b80340aa7a0a9e2f599926a8"),
      "49fe3884...599926a8",
    );
    assert.equal(
      formatMiddleEllipsis("  01a27926-7bdd-7563-80ea-65325d467dc7  ", 6, 6),
      "01a279...467dc7",
    );
  });
});
