import assert from "node:assert/strict";
import { test } from "node:test";
import { escapeHtml } from "../html";

test("escapeHtml escapes all five HTML special characters", () => {
  assert.equal(
    escapeHtml(`<img src="x" onerror='alert(1)'> & "test"`),
    "&lt;img src=&quot;x&quot; onerror=&#39;alert(1)&#39;&gt; &amp; &quot;test&quot;",
  );
  assert.equal(escapeHtml("plain-text_123"), "plain-text_123");
});
