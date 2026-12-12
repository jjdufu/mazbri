import assert from "node:assert/strict";
import test from "node:test";
import {
  AUTH_PICKER_IDS,
  applyPickerDefaults,
  authFieldGroup,
  authPickerFromState,
  authProfileFromPicker,
  ensureCredentialKeys,
  namedKeysForPicker,
  pruneUnusedEmptyCredentials,
  sanitizeAuthSpec,
  type AuthPickerId,
} from "../authMatrix";
import { isAuthSignFormProfile } from "../cryptoProfileHelpers";
import {
  MASKED_SECRET_VALUE,
  applyEnvValue,
  autoChannelsFromEndpoints,
  buildCurl,
  detectResponseBodyKind,
  ensureEndpointAdapterFields,
  exportWorkbenchEnvJson,
  findStaticCapturePlaceholders,
  getByObjectFieldPath,
  groupEndpointsByTag,
  importWorkbenchEnvJson,
  isPersistedDraftId,
  listMissingAdapterFields,
  mergeEnvWithCaptures,
  normalizeWorkbenchEnvDoc,
  parseCurl,
  parseObjectFieldPath,
  parsePostmanCollection,
  resolveActiveEnvMap,
  serializeCaptureList,
  serializeMultipartParts,
  serializeWorkbenchEnvDoc,
  setByObjectFieldPath,
  tlsFormToSpec,
  tlsSpecToForm,
  validateTlsFormClient,
  workbenchEnvSurfaceParts,
} from "../workbenchHelpers";
import type { ConnectorEndpoint } from "@/api/upstream-connectors";

test("authMatrix field groups, picker mapping and sanitization", () => {
  const groups: Record<string, string> = {
    none: "empty",
    inherit: "empty",
    skip: "empty",
    basic: "basic",
    api_key: "api_key",
    oauth_cc_form: "ticket",
    gettoken: "ticket",
    sign_form: "sign_form",
    grpc_metadata: "grpc_metadata",
    bearer: "bearer",
    jwt: "jwt",
    digest: "digest",
    aws_sigv4: "aws_sigv4",
    hawk: "hawk",
  };

  for (const id of AUTH_PICKER_IDS) {
    assert.equal(authFieldGroup(id), groups[id], id);
  }

  assert.equal(authProfileFromPicker("inherit"), "none");
  assert.equal(authProfileFromPicker("skip"), "skip");
  assert.equal(authProfileFromPicker("basic"), "basic");
  assert.equal(authPickerFromState("none", true, "bearer"), "inherit");
  assert.equal(authPickerFromState("none", true, "none"), "none");
  assert.equal(authPickerFromState("skip", true, "bearer"), "skip");
  assert.equal(authPickerFromState("none", false), "none");
  assert.equal(authPickerFromState("basic", true, "bearer"), "basic");

  const flow = {
    enabled: false,
    profile: "",
    token_url: "",
    token_path: "",
    method: "",
    headers: [],
    request_body_tpl: "",
    credentials: [] as { key: string; value: string }[],
    token_jsonpath: "",
    expiry_jsonpath: "",
    inject_to: "",
    inject_key: "",
    inject_value_format: "",
    jwt: { algorithm: "HS256", ttl_secs: 300, claims_tpl: "{}", kid: "" },
    digest: { algorithm: "MD5", realm: "" },
    aws: { region: "", service: "" },
    hawk: { algorithm: "sha256", ext: "" },
  };
  flow.credentials = [
    { key: "username", value: "u1" },
    { key: "token_url_keep", value: "x" },
  ];
  flow.token_url = "https://idp.example/token";
  applyPickerDefaults("basic", flow);
  applyPickerDefaults("oauth_cc_form", flow);
  assert.equal(
    flow.credentials.find((c) => c.key === "username")?.value,
    "u1",
  );
  assert.equal(flow.token_url, "https://idp.example/token");
  ensureCredentialKeys(flow, ["username", "password"]);
  assert.ok(flow.credentials.some((c) => c.key === "password"));
  assert.equal(
    flow.credentials.find((c) => c.key === "username")?.value,
    "u1",
  );

  const sanitizedBasic = sanitizeAuthSpec({
    profile: "basic",
    token_url: "https://idp.example/token",
    inject: { to: "header", key: "Authorization", format: "Bearer {}" },
  });
  assert.equal(sanitizedBasic?.profile, "basic");
  assert.equal(sanitizedBasic?.token_url, undefined);
  assert.equal(sanitizedBasic?.inject, undefined);

  assert.equal(
    sanitizeAuthSpec({ profile: "none", token_url: "https://x" }),
    null,
  );
  assert.deepEqual(
    sanitizeAuthSpec({ profile: "skip", token_url: "https://x" }),
    { profile: "skip" },
  );
});

test("applyPickerDefaults resets metadata inject_to when leaving grpc_metadata", () => {
  const mkFlow = () => ({
    enabled: false,
    profile: "",
    token_url: "",
    token_path: "",
    method: "",
    headers: [] as { key: string; value: string }[],
    request_body_tpl: "",
    credentials: [] as { key: string; value: string }[],
    token_jsonpath: "",
    expiry_jsonpath: "",
    inject_to: "",
    inject_key: "",
    inject_value_format: "",
    jwt: { algorithm: "HS256", ttl_secs: 300, claims_tpl: "{}", kid: "" },
    digest: { algorithm: "MD5", realm: "" },
    aws: { region: "", service: "" },
    hawk: { algorithm: "sha256", ext: "" },
  });

  // oauth_cc_form -> grpc_metadata -> oauth_cc_form
  const f1 = mkFlow();
  applyPickerDefaults("oauth_cc_form", f1);
  assert.equal(f1.inject_to, "header");
  applyPickerDefaults("grpc_metadata", f1);
  assert.equal(f1.inject_to, "metadata");
  applyPickerDefaults("oauth_cc_form", f1);
  assert.equal(f1.inject_to, "header");
  assert.equal(f1.inject_value_format, "Bearer {}");

  // grpc_metadata -> basic -> jwt (covers profiles without default inject_to branch)
  const f2 = mkFlow();
  applyPickerDefaults("grpc_metadata", f2);
  assert.equal(f2.inject_to, "metadata");
  assert.equal(f2.inject_value_format, "{}");
  applyPickerDefaults("basic", f2);
  assert.equal(f2.inject_to, "header");
  applyPickerDefaults("jwt", f2);
  assert.equal(f2.inject_to, "header");

  // first_frame chosen explicitly on injectable type stays intact when switching to bearer
  const f3 = mkFlow();
  applyPickerDefaults("api_key", f3);
  f3.inject_to = "first_frame";
  applyPickerDefaults("bearer", f3);
  assert.equal(f3.inject_to, "first_frame");
});

test("pruneUnusedEmptyCredentials prevents empty row accumulation across all 12 auth types", () => {
  const flow = {
    enabled: false,
    profile: "",
    token_url: "",
    token_path: "",
    method: "",
    headers: [] as { key: string; value: string }[],
    request_body_tpl: "",
    credentials: [
      { key: "custom_key", value: "" },
      { key: "username", value: "alice" },
    ],
    token_jsonpath: "",
    expiry_jsonpath: "",
    inject_to: "",
    inject_key: "",
    inject_value_format: "",
    jwt: { algorithm: "HS256", ttl_secs: 300, claims_tpl: "{}", kid: "" },
    digest: { algorithm: "MD5", realm: "" },
    aws: { region: "", service: "" },
    hawk: { algorithm: "sha256", ext: "" },
  };

  const initialCount = flow.credentials.length;
  const sequence: AuthPickerId[] = [
    "api_key",
    "oauth_cc_form",
    "gettoken",
    "basic",
    "sign_form",
    "grpc_metadata",
    "bearer",
    "jwt",
    "digest",
    "aws_sigv4",
    "hawk",
    "none",
  ];

  let prev: AuthPickerId = "none";
  for (const next of sequence) {
    pruneUnusedEmptyCredentials(
      flow,
      namedKeysForPicker(prev),
      namedKeysForPicker(next),
    );
    applyPickerDefaults(next, flow);
    prev = next;
  }

  assert.equal(flow.credentials.length, initialCount);
  assert.deepEqual(
    flow.credentials.map((c) => c.key),
    ["custom_key", "username"],
  );
  assert.equal(flow.credentials.find((c) => c.key === "username")?.value, "alice");

  // Sibling endpoint pinned keys are preserved even when empty
  applyPickerDefaults("basic", flow);
  assert.ok(flow.credentials.some((c) => c.key === "password"));
  pruneUnusedEmptyCredentials(
    flow,
    namedKeysForPicker("basic"),
    [...namedKeysForPicker("jwt"), "password"],
  );
  applyPickerDefaults("jwt", flow);
  assert.ok(flow.credentials.some((c) => c.key === "password"));
});

test("authMatrix sanitize oauth and remaining helpers", () => {
  assert.equal(
    sanitizeAuthSpec({ profile: "skip", token_url: "https://x" })?.profile,
    "skip",
  );

  const oauth = sanitizeAuthSpec({
    profile: "oauth_cc_form",
    token_url: "https://idp.example/token",
    request_body_tpl: '{"a":1}',
  });
  assert.equal(oauth?.token_url, "https://idp.example/token");
  assert.ok(oauth?.request_body_tpl);
  assert.equal(isAuthSignFormProfile("sign_form"), true);
  assert.equal(isAuthSignFormProfile("bearer"), false);
});

test("detectResponseBodyKind, autoChannelsFromEndpoints and adapter required fields", () => {
  assert.equal(detectResponseBodyKind('{"ok":true}'), "json");
  assert.equal(
    detectResponseBodyKind("error sending request for url (...)"),
    "raw",
  );
  assert.equal(detectResponseBodyKind("42"), "raw");
  assert.equal(
    detectResponseBodyKind("42", "http_json", "application/json"),
    "json",
  );
  assert.equal(detectResponseBodyKind("<Envelope/>"), "xml");

  const autoCh = autoChannelsFromEndpoints([
    {
      id: "ep-1",
      name: "SM4",
      method: "POST",
      path: "/sm4",
      channel_code: "CH-SM4",
      path_prefix: "/gw/sm4",
      cost_price: "0.025",
      qps_limit: 50,
    },
  ]);
  assert.equal(autoCh[0]?.cost_price, "0.025");
  assert.equal(autoCh[0]?.qps_limit, 50);

  const soap: ConnectorEndpoint = {
    adapter: "soap_xml",
    method: "POST",
    path: "/soap",
  };
  const soapMiss = listMissingAdapterFields(soap).map((m) => m.path);
  assert.ok(soapMiss.includes("operation"), String(soapMiss));
  assert.ok(soapMiss.includes("soap"), String(soapMiss));
  ensureEndpointAdapterFields(soap);
  soap.operation = "RenderPhoto";
  assert.deepEqual(listMissingAdapterFields(soap), []);

  const env: ConnectorEndpoint = {
    adapter: "http_envelope",
    method: "POST",
    path: "/",
    operation: "pay",
    wrap: "method_biz_content",
  };
  assert.ok(
    listMissingAdapterFields(env).some((m) => m.path === "response.unwrap"),
  );
  env.unwrap = "$.data";
  assert.deepEqual(listMissingAdapterFields(env), []);

  const ws: ConnectorEndpoint = {
    adapter: "ws_unary",
    method: "POST",
    path: "/ws",
    operation: "ping",
  };
  ensureEndpointAdapterFields(ws);
  assert.deepEqual(listMissingAdapterFields(ws), []);
  ws.ws = { path: "", auth_in: [] };
  ws.wrap = "";
  const wsMiss = listMissingAdapterFields(ws).map((m) => m.path);
  assert.ok(wsMiss.includes("ws.path"), String(wsMiss));
  assert.ok(wsMiss.includes("request.wrap"), String(wsMiss));

  const rpc: ConnectorEndpoint = {
    adapter: "jsonrpc",
    method: "POST",
    path: "/rpc",
  };
  assert.ok(listMissingAdapterFields(rpc).some((m) => m.path === "operation"));
  rpc.operation = "sum";
  assert.deepEqual(listMissingAdapterFields(rpc), []);

  const jp: ConnectorEndpoint = {
    adapter: "job_poll",
    method: "POST",
    path: "/jobs",
    operation: "submit",
    job_poll: { query_path: "", job_id_jsonpath: "" },
  };
  const jpMiss = listMissingAdapterFields(jp).map((m) => m.path);
  assert.ok(jpMiss.includes("job_poll.query_path"), String(jpMiss));
  assert.ok(jpMiss.includes("job_poll.job_id_jsonpath"), String(jpMiss));
  assert.ok(!jpMiss.includes("job_poll.status_jsonpath"), String(jpMiss));

  assert.equal(isPersistedDraftId(null), false);
  assert.equal(isPersistedDraftId("local-new"), false);
  assert.equal(
    isPersistedDraftId("00000000-0000-0000-0000-000000000000"),
    false,
  );
  assert.equal(
    isPersistedDraftId("5ef59d80-f105-4b37-9ff8-f4f6947f28eb"),
    true,
  );
});

test("multi-env normalization, captures, TLS PEM validation and tag grouping", () => {
  const legacy = normalizeWorkbenchEnvDoc([
    { key: "HOST", value: "https://global.example.com", enabled: true },
    { key: "DISABLED", value: "x", enabled: false },
  ]);
  assert.equal(legacy.activeEnvId, null);
  assert.deepEqual(resolveActiveEnvMap(legacy), {
    HOST: "https://global.example.com",
  });

  const v2 = normalizeWorkbenchEnvDoc({
    version: 2,
    active_env_id: "staging",
    global: [
      { key: "HOST", value: "https://global.example.com", enabled: true },
      { key: "SHARED", value: "g1", enabled: true },
    ],
    environments: [
      {
        id: "staging",
        name: "Staging",
        variables: [
          { key: "HOST", value: "https://staging.example.com", enabled: true },
        ],
      },
      {
        id: "prod",
        name: "Prod",
        variables: [
          { key: "HOST", value: "https://prod.example.com", enabled: true },
        ],
      },
    ],
  });
  assert.equal(v2.activeEnvId, "staging");
  assert.deepEqual(resolveActiveEnvMap(v2), {
    HOST: "https://staging.example.com",
    SHARED: "g1",
  });

  const serialized = serializeWorkbenchEnvDoc(v2);
  assert.equal(serialized.version, 2);
  assert.equal(serialized.active_env_id, "staging");
  assert.equal(serialized.environments.length, 2);

  const exported = exportWorkbenchEnvJson(v2, "UPUPT");
  const reimported = importWorkbenchEnvJson(JSON.stringify(exported));
  assert.equal(reimported.activeEnvId, "staging");
  assert.deepEqual(resolveActiveEnvMap(reimported), {
    HOST: "https://staging.example.com",
    SHARED: "g1",
  });

  const postmanImported = importWorkbenchEnvJson(
    JSON.stringify({
      name: "Sandbox",
      values: [
        { key: "API_TOKEN", value: "tok-123", enabled: true },
        { key: "OFF", value: "skip", enabled: false },
      ],
    }),
    v2,
  );
  assert.equal(postmanImported.environments.length, 3);
  assert.equal(resolveActiveEnvMap(postmanImported).API_TOKEN, "tok-123");
  assert.equal(resolveActiveEnvMap(postmanImported).OFF, undefined);

  const merged = mergeEnvWithCaptures(
    { HOST: "https://api.example.com" },
    { token: "abc-999" },
  );
  assert.equal(merged["captures.token"], "abc-999");

  const payloadOnlyEp: ConnectorEndpoint = {
    method: "POST",
    path: "/orders",
    headers: { "X-Static": "{{STATIC_KEY}}" },
    body: { access_token: "{{captures.token}}" },
  };
  assert.deepEqual(
    findStaticCapturePlaceholders({
      upstreamUrl: "https://api.example.com",
      endpoint: payloadOnlyEp,
    }),
    [],
  );

  const staticLeakEp: ConnectorEndpoint = {
    method: "POST",
    path: "/orders/{{captures.order_id}}",
    headers: { Authorization: "Bearer {{captures.token}}" },
    body: { ok: true },
  };
  assert.deepEqual(
    findStaticCapturePlaceholders({
      upstreamUrl: "https://api.example.com",
      endpoint: staticLeakEp,
    }),
    ["captures.order_id", "captures.token"],
  );

  assert.deepEqual(
    serializeCaptureList([
      { name: " token ", path: " $.data.token ", uid: "u1" },
      { name: "", path: "$.x" },
    ]),
    [{ name: "token", path: "$.data.token" }],
  );

  const fromMasked = tlsSpecToForm({
    insecure_skip_verify: false,
    client_cert: "-----BEGIN CERTIFICATE-----\nCERT\n-----END CERTIFICATE-----",
    client_key: MASKED_SECRET_VALUE,
  });
  assert.equal(fromMasked.enabled, true);
  assert.equal(fromMasked.has_saved_key, true);
  assert.equal(fromMasked.client_key, "");
  assert.deepEqual(validateTlsFormClient(fromMasked), []);

  const roundTrip = tlsFormToSpec(fromMasked);
  assert.equal(roundTrip?.client_key, MASKED_SECRET_VALUE);

  const broken = tlsSpecToForm({
    client_cert: "NOT-PEM",
  });
  const errs = validateTlsFormClient(broken);
  assert.ok(errs.includes("client_cert_pem"));
  assert.ok(errs.includes("mtls_pair_incomplete"));

  const groups = groupEndpointsByTag(
    [
      { id: "1", name: "Create", method: "POST", path: "/orders", tag: "orders" },
      { id: "2", name: "Ping", method: "GET", path: "/health" },
      {
        id: "3",
        name: "Cancel",
        method: "POST",
        path: "/orders/cancel",
        tag: "orders",
      },
    ],
    "order",
  );
  assert.equal(groups.length, 1);
  assert.equal(groups[0]?.tag, "orders");
  assert.equal(groups[0]?.items.length, 2);
});

test("multipart object field path parsing, immutable read/write, import/export, gating and env surface", () => {
  for (const bad of ["", "$", "$.", "$.a..b", "$.[0]", "a[0][1]", "items[257]", "a\nb"]) {
    assert.equal(parseObjectFieldPath(bad), null, `must reject ${JSON.stringify(bad)}`);
  }

  const orig = { filename: "old.jpg", customBody: { tag: "v1" } };
  const updated1 = setByObjectFieldPath(orig, "customBody.photo", "BASE64_A");
  const updated2 = setByObjectFieldPath(updated1, "$.files[0].b64", "BASE64_B");
  assert.equal(getByObjectFieldPath(orig, "customBody.photo"), undefined);
  assert.equal(getByObjectFieldPath(updated2, "customBody.photo"), "BASE64_A");
  assert.equal(getByObjectFieldPath(updated2, "$.files[0].b64"), "BASE64_B");
  assert.deepEqual(updated2, {
    filename: "old.jpg",
    customBody: { tag: "v1", photo: "BASE64_A" },
    files: [{ b64: "BASE64_B" }],
  });

  // cURL -F / --form-string parsing & Content-Type stripping
  const curlParsed = parseCurl(
    `curl -X POST 'https://api.example.com/imgdef/compare' -H 'Content-Type: multipart/form-data' -H 'X-API-Key: k' -F 'filename=a.png' --form-string 'tag=@literal' -F 'image=@/tmp/a.png;type=image/png'`,
  );
  const curlEp = curlParsed.endpoints[0]!;
  assert.equal(curlEp.body_encoding, "multipart");
  assert.equal(curlEp.body_content_type, "json");
  assert.equal(curlEp.headers?.["Content-Type"], undefined);
  assert.equal(curlEp.headers?.["X-API-Key"], "k");
  assert.equal(curlEp.multipart_parts?.length, 3);
  assert.equal(curlEp.multipart_parts?.[2]?.kind, "file_base64");
  assert.equal(curlEp.multipart_parts?.[2]?.default_filename, "a.png");
  assert.equal(curlEp.multipart_parts?.[2]?.content_type, "image/png");

  // Postman formdata import
  const pmParsed = parsePostmanCollection({
    info: { name: "Multipart Demo" },
    item: [
      {
        name: "Compare",
        request: {
          method: "POST",
          url: "https://api.example.com/imgdef/compare",
          header: [{ key: "Content-Type", value: "multipart/form-data" }],
          body: {
            mode: "formdata",
            formdata: [
              { key: "filename", value: "face.jpg", type: "text" },
              { key: "image", src: "/local/face.jpg", type: "file" },
            ],
          },
        },
      },
    ],
  });
  assert.equal(pmParsed.endpoints[0]?.body_encoding, "multipart");
  assert.equal(pmParsed.endpoints[0]?.headers?.["Content-Type"], undefined);
  assert.equal(pmParsed.endpoints[0]?.multipart_parts?.length, 2);

  // buildCurl compact -F without leaking 1 MiB base64
  const hugeB64 = "A".repeat(1_400_000);
  const curlOut = buildCurl({
    baseUrl: "https://api.example.com",
    method: "POST",
    path: "/imgdef/compare",
    headers: { "Content-Type": "multipart/form-data", "X-API-Key": "k" },
    body: { filename: "face.jpg", tag: "@raw", image: hugeB64 },
    bodyEncoding: "multipart",
    multipartParts: [
      { name: "filename", source_field: "filename", kind: "text", required: true },
      { name: "tag", source_field: "tag", kind: "text", required: true },
      {
        name: "image",
        source_field: "image",
        kind: "file_base64",
        filename_field: "filename",
        content_type: "image/jpeg",
        required: true,
      },
    ],
  });
  assert.ok(!curlOut.includes("Content-Type"));
  assert.ok(!curlOut.includes("AAAAAAAA"));
  assert.ok(curlOut.includes("-F 'filename=face.jpg'"));
  assert.ok(curlOut.includes("--form-string 'tag=@raw'"));
  assert.ok(curlOut.includes("-F 'image=@face.jpg;type=image/jpeg'"));

  // listMissingAdapterFields gating
  const badGetMp: ConnectorEndpoint = {
    adapter: "http_json",
    method: "GET",
    body_encoding: "multipart",
    multipart_parts: [],
  };
  const missingPaths = listMissingAdapterFields(badGetMp).map((m) => m.path);
  assert.deepEqual(missingPaths, ["request.method", "request.multipart_parts"]);

  // serializeMultipartParts strips uid
  const stripped = serializeMultipartParts([
    {
      uid: "u-1",
      name: "image",
      source_field: "image",
      kind: "file_base64",
      default_filename: " a.jpg ",
      content_type: "",
      required: true,
    },
  ]);
  assert.equal("uid" in stripped[0]!, false);
  assert.equal(stripped[0]?.default_filename, "a.jpg");
  assert.equal("content_type" in stripped[0]!, false);

  // Env surface + static capture detection + large base64 preservation
  const mpEp: ConnectorEndpoint = {
    adapter: "http_json",
    method: "POST",
    path: "/imgdef/compare",
    body_encoding: "multipart",
    multipart_parts: [
      {
        name: "image",
        source_field: "image",
        kind: "file_base64",
        default_filename: "{{captures.fname}}.jpg",
        content_type: "{{IMG_MIME}}",
        required: true,
      },
    ],
    body: {
      filename: "{{FNAME}}",
      image: hugeB64,
    },
  };
  const surface = workbenchEnvSurfaceParts({ endpoint: mpEp });
  assert.ok(surface.includes("{{captures.fname}}.jpg"));
  assert.ok(surface.includes("{{IMG_MIME}}"));
  assert.ok(surface.includes("{{FNAME}}"));
  assert.ok(!surface.includes(hugeB64));
  assert.deepEqual(findStaticCapturePlaceholders({ endpoint: mpEp }), ["captures.fname"]);

  const applied = applyEnvValue(mpEp.body, { FNAME: "real.jpg" }) as Record<
    string,
    unknown
  >;
  assert.equal(applied.filename, "real.jpg");
  assert.equal(applied.image, hugeB64);
});
