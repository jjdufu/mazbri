import { test } from "node:test";
import assert from "node:assert/strict";

import { parseRequestIdLookup, requestIdFromFilters } from "../request-id";

test("parseRequestIdLookup normalizes bare UUIDs and prose-embedded UUIDs without stripping client prefixes", () => {
  assert.equal(
    parseRequestIdLookup("01A24C9B-5E8C-70B2-9BE7-B9BF8EC0AA3D"),
    "01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d",
  );
  assert.equal(
    parseRequestIdLookup("01a24c9b5e8c70b29be7b9bf8ec0aa3d"),
    "01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d",
  );
  assert.equal(
    parseRequestIdLookup("id=01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d failed"),
    "01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d",
  );
  assert.equal(
    parseRequestIdLookup("probe-01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d"),
    null,
  );
});

test("requestIdFromFilters preserves prefixed client X-Request-Id on exact eq filter", () => {
  assert.equal(
    requestIdFromFilters([
      {
        field: "request_id",
        op: "eq",
        value: "probe-01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d",
      },
    ]),
    "probe-01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d",
  );
  assert.equal(
    requestIdFromFilters([
      {
        field: "request_id",
        op: "eq",
        value: "01A24C9B5E8C70B29BE7B9BF8EC0AA3D",
      },
    ]),
    "01a24c9b-5e8c-70b2-9be7-b9bf8ec0aa3d",
  );
});
