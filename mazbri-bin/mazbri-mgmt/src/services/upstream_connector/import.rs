use super::{
    ApiError, Arc, CreateDraftRequest, CurlImportRequest, Decimal, DraftDto, Duration, ExecuteMode,
    ExecuteOptions, HashMap, InvokeInput, OpenApiImportRequest, PgPool, PostmanImportRequest,
    RootMaterialKeyring, Row, RunRequest, RuntimeEngine, SECRET_OWNER_KIND_CHANNEL,
    SECRET_OWNER_KIND_DRAFT, SECRET_OWNER_KIND_SUPPLIER, SupplierConfig, Uuid,
    build_workbench_spec_with_captures, create_draft, default_workbench_env, endpoint_by_id,
    get_draft, mask_config_credentials, mask_endpoints_secrets, parse_workbench_env_with_id, repo,
    with_gate, workbench_endpoint_key,
};
use mazbri_core::{
    ADAPTER_HTTP_JSON, BodyEncoding, ChannelEgressSpec, UpstreamTlsSpec,
    parse_channel_config_egress,
};

// ---------- Import ----------

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn import_curl(
    pool: &PgPool,
    req: CurlImportRequest,
    actor: &str,
) -> Result<DraftDto, ApiError> {
    let parsed = parse_curl(&req.curl)?;
    let draft_code = req
        .draft_code
        .unwrap_or_else(|| format!("curl-{}", &Uuid::new_v4().to_string()[..8]));
    let name = req.name.unwrap_or_else(|| "Imported from cURL".into());
    let mut ep_obj = serde_json::Map::new();
    ep_obj.insert("id".into(), serde_json::json!("imported"));
    ep_obj.insert(
        "name".into(),
        serde_json::json!(format!("{} {}", parsed.method, parsed.path)),
    );
    ep_obj.insert("method".into(), serde_json::json!(parsed.method));
    ep_obj.insert("path".into(), serde_json::json!(parsed.path));
    ep_obj.insert("headers".into(), serde_json::json!(parsed.headers));
    ep_obj.insert("body".into(), serde_json::json!(parsed.body));
    ep_obj.insert("query".into(), serde_json::json!(parsed.query));
    if let Some(enc) = parsed.body_encoding {
        ep_obj.insert("body_encoding".into(), serde_json::Value::String(enc));
    }
    if let Some(ct) = parsed.body_content_type {
        ep_obj.insert("body_content_type".into(), serde_json::Value::String(ct));
    }
    if !parsed.multipart_parts.is_empty() {
        ep_obj.insert(
            "multipart_parts".into(),
            serde_json::Value::Array(parsed.multipart_parts),
        );
    }
    ep_obj.insert(
        "assertions".into(),
        serde_json::json!([{"type":"status_range","min":200,"max":399}]),
    );
    ep_obj.insert("gate".into(), serde_json::json!(true));
    let endpoint = serde_json::Value::Array(vec![serde_json::Value::Object(ep_obj)]);
    create_draft(
        pool,
        CreateDraftRequest {
            draft_code,
            name,
            description: Some("Imported from cURL".into()),
            upstream_type: "transparent".into(),
            upstream_url: parsed.base_url,
            config: Some(serde_json::json!({"upstream_type":"transparent"})),
            endpoints: Some(endpoint),
            workbench_env: None,
            source: Some("curl".into()),
            claim_run_ids: Vec::new(),
        },
        actor,
        false,
    )
    .await
}

pub(super) struct ParsedCurl {
    method: String,
    base_url: String,
    path: String,
    headers: HashMap<String, String>,
    query: HashMap<String, String>,
    body: Option<serde_json::Value>,
    body_encoding: Option<String>,
    body_content_type: Option<String>,
    multipart_parts: Vec<serde_json::Value>,
}

fn sanitized_field_key(raw_name: &str) -> String {
    let trimmed = raw_name.trim();
    if mazbri_core::validate_object_field_path(trimmed).is_ok() {
        return trimmed.to_string();
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "field".to_string()
    } else {
        cleaned
    }
}

fn extract_basename(path: &str) -> Option<String> {
    let cleaned = path.trim().trim_matches('"').trim_matches('\'');
    let base = cleaned.rsplit(['/', '\\']).next().map(str::trim)?;
    if base.is_empty() || base == "." || base == ".." {
        None
    } else {
        Some(base.to_string())
    }
}

fn parse_curl_form_spec(
    spec: &str,
    force_string: bool,
    parts: &mut Vec<serde_json::Value>,
    body_map: &mut serde_json::Map<String, serde_json::Value>,
) {
    let Some((raw_name, rhs)) = spec.split_once('=') else {
        return;
    };
    let name = raw_name.trim();
    if name.is_empty() {
        return;
    }
    let source_field = sanitized_field_key(name);
    if !force_string && (rhs.starts_with('@') || rhs.starts_with('<')) {
        let mut segments = rhs[1..].split(';');
        let file_token = segments.next().unwrap_or("");
        let mut default_filename = extract_basename(file_token);
        let mut content_type: Option<String> = None;
        for opt in segments {
            if let Some((k, v)) = opt.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if k.eq_ignore_ascii_case("type") && !v.is_empty() {
                    content_type = Some(v.to_string());
                } else if k.eq_ignore_ascii_case("filename") && !v.is_empty() {
                    default_filename = extract_basename(v);
                }
            }
        }
        let mut part_obj = serde_json::Map::new();
        part_obj.insert("name".into(), serde_json::Value::String(name.to_string()));
        part_obj.insert(
            "source_field".into(),
            serde_json::Value::String(source_field.clone()),
        );
        part_obj.insert(
            "kind".into(),
            serde_json::Value::String("file_base64".into()),
        );
        if let Some(df) = default_filename {
            part_obj.insert("default_filename".into(), serde_json::Value::String(df));
        }
        if let Some(ct) = content_type {
            part_obj.insert("content_type".into(), serde_json::Value::String(ct));
        }
        part_obj.insert("required".into(), serde_json::Value::Bool(true));
        parts.push(serde_json::Value::Object(part_obj));
        body_map
            .entry(source_field)
            .or_insert_with(|| serde_json::Value::String(String::new()));
    } else {
        let val = if force_string {
            rhs
        } else {
            rhs.split_once(";type=").map_or(rhs, |(v, _)| v)
        };
        parts.push(serde_json::json!({
            "name": name,
            "source_field": source_field,
            "kind": "text",
            "required": true,
        }));
        body_map.insert(source_field, serde_json::Value::String(val.to_string()));
    }
}

fn parse_curl_url_parts(url: &str) -> Result<(String, String, HashMap<String, String>), ApiError> {
    if url.is_empty() {
        return Err(ApiError::validation("无法从 cURL 解析 URL"));
    }
    let parsed =
        url::Url::parse(url).map_err(|e| ApiError::validation(format!("URL 无效: {e}")))?;
    let base_url = format!(
        "{}://{}{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or(""),
        parsed.port().map_or_default(|p| format!(":{p}"))
    );
    let path = if parsed.path().is_empty() {
        "/".into()
    } else {
        parsed.path().to_string()
    };
    let mut query = HashMap::new();
    for (k, v) in parsed.query_pairs() {
        query.insert(k.to_string(), v.to_string());
    }
    Ok((base_url, path, query))
}

pub(super) fn parse_curl(curl: &str) -> Result<ParsedCurl, ApiError> {
    let mut method = "GET".to_string();
    let mut url = String::new();
    let mut headers = HashMap::new();
    let mut body: Option<String> = None;
    let mut multipart_parts: Vec<serde_json::Value> = Vec::new();
    let mut multipart_body = serde_json::Map::new();

    let tokens = shell_split(curl);
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if t == "curl" {
            i += 1;
            continue;
        }
        if (t == "-X" || t == "--request")
            && let Some(m) = tokens.get(i + 1)
        {
            method = m.to_uppercase();
            i += 2;
            continue;
        }
        if (t == "-H" || t == "--header")
            && let Some(h) = tokens.get(i + 1)
        {
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_string(), v.trim().to_string());
            }
            i += 2;
            continue;
        }
        if (t == "-F" || t == "--form" || t == "--form-string")
            && let Some(spec) = tokens.get(i + 1)
        {
            parse_curl_form_spec(
                spec,
                t == "--form-string",
                &mut multipart_parts,
                &mut multipart_body,
            );
            if method == "GET" {
                method = "POST".into();
            }
            i += 2;
            continue;
        }
        if let Some(compact_spec) = t.strip_prefix("-F")
            && !compact_spec.is_empty()
        {
            parse_curl_form_spec(
                compact_spec,
                false,
                &mut multipart_parts,
                &mut multipart_body,
            );
            if method == "GET" {
                method = "POST".into();
            }
            i += 1;
            continue;
        }
        if (t == "-d" || t == "--data" || t == "--data-raw" || t == "--data-binary")
            && let Some(d) = tokens.get(i + 1)
        {
            body = Some(d.clone());
            if method == "GET" {
                method = "POST".into();
            }
            i += 2;
            continue;
        }
        if !t.starts_with('-') && (t.starts_with("http://") || t.starts_with("https://")) {
            url = t.trim_matches('\'').trim_matches('"').to_string();
        }
        i += 1;
    }

    let (base_url, path, query) = parse_curl_url_parts(&url)?;
    let (body_json, body_encoding, body_content_type) =
        finalize_curl_body(body, &mut headers, &multipart_parts, multipart_body);

    Ok(ParsedCurl {
        method,
        base_url,
        path,
        headers,
        query,
        body: body_json,
        body_encoding,
        body_content_type,
        multipart_parts,
    })
}

fn finalize_curl_body(
    body: Option<String>,
    headers: &mut HashMap<String, String>,
    multipart_parts: &[serde_json::Value],
    multipart_body: serde_json::Map<String, serde_json::Value>,
) -> (Option<serde_json::Value>, Option<String>, Option<String>) {
    if multipart_parts.is_empty() {
        (
            body.map(|b| {
                serde_json::from_str::<serde_json::Value>(&b)
                    .unwrap_or(serde_json::Value::String(b))
            }),
            None,
            None,
        )
    } else {
        headers.retain(|k, _| !k.eq_ignore_ascii_case("content-type"));
        (
            Some(serde_json::Value::Object(multipart_body)),
            Some("multipart".into()),
            Some("json".into()),
        )
    }
}

pub(super) fn shell_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ' ' | '\t' | '\n' if !in_single && !in_double => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            '\\' if !in_single => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn import_postman(
    pool: &PgPool,
    req: PostmanImportRequest,
    actor: &str,
) -> Result<DraftDto, ApiError> {
    let name = req
        .name
        .or_else(|| {
            req.collection
                .get("info")
                .and_then(|i| i.get("name"))
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string)
        })
        .unwrap_or_else(|| "Postman Import".into());
    let draft_code = req
        .draft_code
        .unwrap_or_else(|| format!("pm-{}", &Uuid::new_v4().to_string()[..8]));

    let mut endpoints = Vec::new();
    let mut base_url = String::new();
    collect_postman_items(
        req.collection.get("item").unwrap_or(&serde_json::json!([])),
        &mut endpoints,
        &mut base_url,
        0,
    );

    create_draft(
        pool,
        CreateDraftRequest {
            draft_code,
            name,
            description: Some("Imported from Postman Collection".into()),
            upstream_type: "transparent".into(),
            upstream_url: if base_url.is_empty() {
                "https://api.example.com".into()
            } else {
                base_url
            },
            config: Some(serde_json::json!({"upstream_type":"transparent"})),
            endpoints: Some(serde_json::Value::Array(endpoints)),
            workbench_env: None,
            source: Some("postman".into()),
            claim_run_ids: Vec::new(),
        },
        actor,
        false,
    )
    .await
}

pub(super) fn collect_postman_items(
    items: &serde_json::Value,
    out: &mut Vec<serde_json::Value>,
    base_url: &mut String,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let Some(arr) = items.as_array() else {
        return;
    };
    for item in arr {
        if item.get("item").is_some() {
            collect_postman_items(&item["item"], out, base_url, depth + 1);
            continue;
        }
        let Some(req) = item.get("request") else {
            continue;
        };
        let method = req
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_string();
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("request")
            .to_string();
        let (url_base, path, query) = parse_postman_url(req.get("url"));
        if base_url.is_empty() && !url_base.is_empty() {
            *base_url = url_base;
        }
        let mut headers = serde_json::Map::new();
        if let Some(hs) = req.get("header").and_then(|v| v.as_array()) {
            for h in hs {
                if let (Some(k), Some(v)) = (
                    h.get("key").and_then(|x| x.as_str()),
                    h.get("value").and_then(|x| x.as_str()),
                ) {
                    headers.insert(k.to_string(), serde_json::Value::String(v.to_string()));
                }
            }
        }
        let mut ep_obj = serde_json::Map::new();
        ep_obj.insert(
            "id".into(),
            serde_json::json!(format!("ep-{}", out.len() + 1)),
        );
        ep_obj.insert("name".into(), serde_json::Value::String(name));
        ep_obj.insert("method".into(), serde_json::Value::String(method));
        ep_obj.insert("path".into(), serde_json::Value::String(path));
        ep_obj.insert("query".into(), serde_json::Value::Object(query));
        apply_postman_request_body(&mut ep_obj, &mut headers, req.get("body"));
        ep_obj.insert("headers".into(), serde_json::Value::Object(headers));
        ep_obj.insert(
            "assertions".into(),
            serde_json::json!([{"type":"status_range","min":200,"max":399}]),
        );
        ep_obj.insert("gate".into(), serde_json::json!(true));
        out.push(serde_json::Value::Object(ep_obj));
    }
}

fn apply_postman_request_body(
    ep_obj: &mut serde_json::Map<String, serde_json::Value>,
    headers: &mut serde_json::Map<String, serde_json::Value>,
    body_obj: Option<&serde_json::Value>,
) {
    let body_mode = body_obj
        .and_then(|b| b.get("mode"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if body_mode == "formdata" {
        headers.retain(|k, _| !k.eq_ignore_ascii_case("content-type"));
        let (parts, form_body) = parse_postman_formdata(body_obj);
        ep_obj.insert("body_encoding".into(), serde_json::json!("multipart"));
        ep_obj.insert("body_content_type".into(), serde_json::json!("json"));
        ep_obj.insert("multipart_parts".into(), serde_json::Value::Array(parts));
        ep_obj.insert("body".into(), serde_json::Value::Object(form_body));
    } else if body_mode == "urlencoded" {
        let mut form_body = serde_json::Map::new();
        if let Some(arr) = body_obj
            .and_then(|b| b.get("urlencoded"))
            .and_then(serde_json::Value::as_array)
        {
            for entry in arr {
                if entry
                    .get("disabled")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                if let Some(k) = entry.get("key").and_then(serde_json::Value::as_str)
                    && !k.is_empty()
                {
                    let v = entry
                        .get("value")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    form_body.insert(k.to_string(), serde_json::Value::String(v.to_string()));
                }
            }
        }
        ep_obj.insert("body_encoding".into(), serde_json::json!("form"));
        ep_obj.insert("body_content_type".into(), serde_json::json!("json"));
        ep_obj.insert("body".into(), serde_json::Value::Object(form_body));
    } else {
        let body = body_obj
            .and_then(|b| b.get("raw"))
            .and_then(|v| v.as_str())
            .map(|s| {
                serde_json::from_str::<serde_json::Value>(s)
                    .unwrap_or(serde_json::Value::String(s.to_string()))
            });
        ep_obj.insert("body".into(), body.unwrap_or(serde_json::Value::Null));
    }
}

fn parse_postman_formdata(
    body_obj: Option<&serde_json::Value>,
) -> (
    Vec<serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
) {
    let mut parts = Vec::new();
    let mut body_map = serde_json::Map::new();
    let Some(arr) = body_obj
        .and_then(|b| b.get("formdata"))
        .and_then(serde_json::Value::as_array)
    else {
        return (parts, body_map);
    };
    for entry in arr {
        if entry
            .get("disabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(name) = entry
            .get("key")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let source_field = sanitized_field_key(name);
        let entry_type = entry
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("text");
        if entry_type == "file" {
            let mut part_obj = serde_json::Map::new();
            part_obj.insert("name".into(), serde_json::Value::String(name.to_string()));
            part_obj.insert(
                "source_field".into(),
                serde_json::Value::String(source_field.clone()),
            );
            part_obj.insert("kind".into(), serde_json::json!("file_base64"));
            if let Some(src) = entry.get("src").and_then(serde_json::Value::as_str)
                && let Some(base) = extract_basename(src)
            {
                part_obj.insert("default_filename".into(), serde_json::Value::String(base));
            }
            if let Some(ct) = entry
                .get("contentType")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                part_obj.insert("content_type".into(), serde_json::Value::String(ct.into()));
            }
            part_obj.insert("required".into(), serde_json::Value::Bool(true));
            parts.push(serde_json::Value::Object(part_obj));
            body_map
                .entry(source_field)
                .or_insert_with(|| serde_json::Value::String(String::new()));
        } else {
            let val = entry
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            parts.push(serde_json::json!({
                "name": name,
                "source_field": source_field,
                "kind": "text",
                "required": true,
            }));
            body_map.insert(source_field, serde_json::Value::String(val.to_string()));
        }
    }
    (parts, body_map)
}

pub(super) fn parse_postman_url(
    url: Option<&serde_json::Value>,
) -> (String, String, serde_json::Map<String, serde_json::Value>) {
    let mut base = String::new();
    let mut path = "/".to_string();
    let mut query = serde_json::Map::new();
    let Some(url) = url else {
        return (base, path, query);
    };
    if let Some(s) = url.as_str() {
        if let Ok(u) = url::Url::parse(s) {
            base = format!(
                "{}://{}{}",
                u.scheme(),
                u.host_str().unwrap_or(""),
                u.port().map_or_default(|p| format!(":{p}"))
            );
            path = if u.path().is_empty() {
                "/".into()
            } else {
                u.path().to_string()
            };
            for (k, v) in u.query_pairs() {
                query.insert(k.to_string(), serde_json::Value::String(v.to_string()));
            }
        }
        return (base, path, query);
    }
    if let Some(host) = url.get("host").and_then(|v| v.as_array()) {
        let host_s: String = host
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let protocol = url
            .get("protocol")
            .and_then(|v| v.as_str())
            .unwrap_or("https")
            .trim_end_matches(':');
        base = format!("{protocol}://{host_s}");
    }
    if let Some(parts) = url.get("path").and_then(|v| v.as_array()) {
        let p: String = parts
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join("/");
        path = format!("/{p}");
    } else if let Some(p) = url.get("path").and_then(|v| v.as_str()) {
        path = if p.starts_with('/') {
            p.to_string()
        } else {
            format!("/{p}")
        };
    }
    if let Some(qs) = url.get("query").and_then(|v| v.as_array()) {
        for q in qs {
            if let (Some(k), Some(v)) = (
                q.get("key").and_then(|x| x.as_str()),
                q.get("value").and_then(|x| x.as_str()),
            ) {
                query.insert(k.to_string(), serde_json::Value::String(v.to_string()));
            }
        }
    }
    (base, path, query)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn import_openapi(
    pool: &PgPool,
    req: OpenApiImportRequest,
    actor: &str,
) -> Result<DraftDto, ApiError> {
    let name = req
        .name
        .or_else(|| {
            req.document
                .get("info")
                .and_then(|i| i.get("title"))
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string)
        })
        .unwrap_or_else(|| "OpenAPI Import".into());
    let draft_code = req
        .draft_code
        .unwrap_or_else(|| format!("oas-{}", &Uuid::new_v4().to_string()[..8]));

    let mut base_url = String::new();
    if let Some(servers) = req.document.get("servers").and_then(|v| v.as_array())
        && let Some(u) = servers
            .first()
            .and_then(|s| s.get("url"))
            .and_then(|v| v.as_str())
    {
        base_url = u.trim_end_matches('/').to_string();
    }

    let mut endpoints = Vec::new();
    if let Some(paths) = req.document.get("paths").and_then(|v| v.as_object()) {
        for (path, item) in paths {
            let Some(obj) = item.as_object() else {
                continue;
            };
            for method in ["get", "post", "put", "patch", "delete", "head", "options"] {
                if let Some(op) = obj.get(method) {
                    let op_name = op
                        .get("operationId")
                        .or_else(|| op.get("summary"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(method);
                    endpoints.push(serde_json::json!({
                        "id": format!("{}-{}", method, endpoints.len() + 1),
                        "name": op_name,
                        "method": method.to_uppercase(),
                        "path": path,
                        "assertions": [{"type":"status_range","min":200,"max":399}],
                        "gate": true
                    }));
                }
            }
        }
    }

    create_draft(
        pool,
        CreateDraftRequest {
            draft_code,
            name,
            description: Some("Imported from OpenAPI".into()),
            upstream_type: "transparent".into(),
            upstream_url: if base_url.is_empty() {
                "https://api.example.com".into()
            } else {
                base_url
            },
            config: Some(serde_json::json!({"upstream_type":"transparent"})),
            endpoints: Some(serde_json::Value::Array(endpoints)),
            workbench_env: None,
            source: Some("openapi".into()),
            claim_run_ids: Vec::new(),
        },
        actor,
        false,
    )
    .await
}

/// 供反开工作台使用的渠道行快照。
#[derive(Debug, Clone)]
pub(crate) struct LiveChannelRow {
    pub id: Uuid,
    pub channel_code: String,
    pub name: String,
    pub path_prefix: String,
    pub cost_price: Decimal,
    pub qps_limit: i32,
    pub config: serde_json::Value,
}

/// 格式化 `NUMERIC(18,6)` 成本单价字符串：保留有效小数位并去除冗余尾零，最少保留 2 位小数。
pub(crate) fn format_cost_price_decimal(value: Decimal) -> String {
    let raw = value.normalize().to_string();
    if let Some((int_part, frac_part)) = raw.split_once('.') {
        if frac_part.len() >= 2 {
            format!("{int_part}.{frac_part}")
        } else {
            format!("{int_part}.{frac_part:0<2}")
        }
    } else {
        format!("{raw}.00")
    }
}

fn sorted_kv_entries_and_map(
    src: Option<&HashMap<String, String>>,
) -> (
    Vec<serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
) {
    let mut pairs: Vec<(&String, &String)> = src.map_or_else(Vec::new, |m| m.iter().collect());
    pairs.sort_by_key(|(a, _)| *a);
    let mut entries = Vec::with_capacity(pairs.len());
    let mut map = serde_json::Map::new();
    for (k, v) in pairs {
        entries.push(serde_json::json!({
            "key": k,
            "value": v,
            "enabled": true,
        }));
        map.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    (entries, map)
}

fn insert_optional_serialized<T: serde::Serialize>(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    val: Option<&T>,
) {
    if let Some(v) = val
        && let Ok(jv) = serde_json::to_value(v)
        && !jv.is_null()
    {
        obj.insert(key.to_string(), jv);
    }
}

/// 从单条线上 `channels` 记录（含 `config.egress`）完整还原工作台 `ConnectorEndpoint` JSON。
pub(crate) fn channel_row_to_workbench_endpoint(ch: &LiveChannelRow) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "id".into(),
        serde_json::Value::String(ch.channel_code.to_lowercase()),
    );
    obj.insert("name".into(), serde_json::Value::String(ch.name.clone()));
    obj.insert(
        "channel_code".into(),
        serde_json::Value::String(ch.channel_code.clone()),
    );
    obj.insert(
        "path_prefix".into(),
        serde_json::Value::String(ch.path_prefix.clone()),
    );
    obj.insert(
        "cost_price".into(),
        serde_json::Value::String(format_cost_price_decimal(ch.cost_price)),
    );
    obj.insert("qps_limit".into(), serde_json::json!(ch.qps_limit));

    if let Ok(spec) = parse_channel_config_egress(&ch.config) {
        apply_egress_spec_to_endpoint(&mut obj, &spec, &ch.path_prefix);
    } else {
        obj.insert("method".into(), serde_json::Value::String("POST".into()));
        obj.insert(
            "path".into(),
            serde_json::Value::String(if ch.path_prefix.trim().is_empty() {
                "/".into()
            } else {
                ch.path_prefix.clone()
            }),
        );
        obj.insert(
            "adapter".into(),
            serde_json::Value::String(ADAPTER_HTTP_JSON.into()),
        );
        obj.insert(
            "body_encoding".into(),
            serde_json::Value::String("json".into()),
        );
        obj.insert(
            "body_content_type".into(),
            serde_json::Value::String("json".into()),
        );
        obj.insert("body".into(), serde_json::json!({}));
    }

    obj.insert(
        "assertions".into(),
        serde_json::json!([{"type": "status_range", "min": 200, "max": 399}]),
    );
    obj.insert("gate".into(), serde_json::Value::Bool(true));
    serde_json::Value::Object(obj)
}

fn apply_egress_spec_to_endpoint(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    spec: &ChannelEgressSpec,
    fallback_path: &str,
) {
    let method = if spec.request.method.trim().is_empty() {
        "POST".to_string()
    } else {
        spec.request.method.trim().to_uppercase()
    };
    let path = if spec.request.path.trim().is_empty() {
        if fallback_path.trim().is_empty() {
            "/".to_string()
        } else {
            fallback_path.to_string()
        }
    } else {
        spec.request.path.clone()
    };
    let encoding_str = spec.request.body_encoding.as_str().to_string();
    obj.insert("method".into(), serde_json::Value::String(method));
    obj.insert("path".into(), serde_json::Value::String(path));
    obj.insert(
        "adapter".into(),
        serde_json::Value::String(if spec.adapter.trim().is_empty() {
            ADAPTER_HTTP_JSON.into()
        } else {
            spec.adapter.clone()
        }),
    );
    let l1_body_type = if spec.request.body_encoding == BodyEncoding::None {
        "none"
    } else {
        "json"
    };
    obj.insert(
        "body_encoding".into(),
        serde_json::Value::String(encoding_str),
    );
    obj.insert(
        "body_content_type".into(),
        serde_json::Value::String(l1_body_type.into()),
    );
    if let Some(ref ct) = spec.request.content_type
        && !ct.trim().is_empty()
    {
        obj.insert("content_type".into(), serde_json::Value::String(ct.clone()));
    }
    if !spec.request.multipart_parts.is_empty()
        && let Ok(parts_val) = serde_json::to_value(&spec.request.multipart_parts)
    {
        obj.insert("multipart_parts".into(), parts_val);
    }
    let (header_entries, headers_map) = sorted_kv_entries_and_map(spec.request.headers.as_ref());
    if !header_entries.is_empty() {
        obj.insert(
            "header_entries".into(),
            serde_json::Value::Array(header_entries),
        );
        obj.insert("headers".into(), serde_json::Value::Object(headers_map));
    }
    let (query_entries, query_map) = sorted_kv_entries_and_map(spec.request.query.as_ref());
    if !query_entries.is_empty() {
        obj.insert(
            "query_entries".into(),
            serde_json::Value::Array(query_entries),
        );
        obj.insert("query".into(), serde_json::Value::Object(query_map));
    }
    let sample_body = if spec.request.body_encoding == BodyEncoding::None {
        serde_json::Value::Null
    } else {
        serde_json::json!({})
    };
    obj.insert("body".into(), sample_body);

    if let Some(ref wrap) = spec.request.wrap
        && !wrap.trim().is_empty()
    {
        obj.insert("wrap".into(), serde_json::Value::String(wrap.clone()));
    }
    apply_egress_extensions_to_endpoint(obj, spec);
}

fn apply_egress_extensions_to_endpoint(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    spec: &ChannelEgressSpec,
) {
    if let Some(unwrap) = spec.response.as_ref().and_then(|r| r.unwrap.as_deref())
        && !unwrap.trim().is_empty()
    {
        obj.insert(
            "unwrap".into(),
            serde_json::Value::String(unwrap.to_string()),
        );
    }
    if let Some(req_id_hdr) = spec
        .response
        .as_ref()
        .and_then(|r| r.request_id_header.as_deref())
        && !req_id_hdr.trim().is_empty()
    {
        obj.insert(
            "request_id_header".into(),
            serde_json::Value::String(req_id_hdr.trim().to_string()),
        );
    }
    if let Some(ref op) = spec.operation
        && !op.trim().is_empty()
    {
        obj.insert("operation".into(), serde_json::Value::String(op.clone()));
    }
    if let Some(ref aid) = spec.artifact_id
        && !aid.trim().is_empty()
    {
        obj.insert("artifact_id".into(), serde_json::Value::String(aid.clone()));
    }
    if let Some(ms) = spec.timeout_ms {
        obj.insert("timeout_ms".into(), serde_json::json!(ms));
    }
    insert_optional_serialized(obj, "auth", spec.auth.as_ref());
    insert_optional_serialized(obj, "crypto", spec.crypto.as_ref());
    insert_optional_serialized(obj, "tls", spec.tls.as_ref());
    insert_optional_serialized(obj, "graphql", spec.graphql.as_ref());
    insert_optional_serialized(obj, "job_poll", spec.job_poll.as_ref());
    insert_optional_serialized(obj, "sign_form", spec.sign_form.as_ref());
    insert_optional_serialized(obj, "soap", spec.soap.as_ref());
    insert_optional_serialized(obj, "ws", spec.ws.as_ref());
}

fn overlay_snapshot_metadata(
    endpoints: &mut [serde_json::Value],
    snapshot: Option<&serde_json::Value>,
) {
    let Some(snap_arr) = snapshot.and_then(serde_json::Value::as_array) else {
        return;
    };
    for ep in endpoints {
        let Some(ep_obj) = ep.as_object_mut() else {
            continue;
        };
        let ch_code = ep_obj
            .get("channel_code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let ep_id = ep_obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let matched = snap_arr.iter().find(|s| {
            let sc = s
                .get("channel_code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let sid = s
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            (!ch_code.is_empty() && sc.eq_ignore_ascii_case(ch_code))
                || (!ep_id.is_empty() && sid.eq_ignore_ascii_case(ep_id))
        });
        let Some(snap_ep) = matched else {
            continue;
        };
        if let Some(snap_id) = snap_ep.get("id").and_then(serde_json::Value::as_str)
            && !snap_id.trim().is_empty()
        {
            ep_obj.insert("id".into(), serde_json::Value::String(snap_id.to_string()));
        }
        if ep_obj
            .get("body")
            .is_some_and(|b| b == &serde_json::json!({}))
            && let Some(snap_body) = snap_ep.get("body")
            && !snap_body.is_null()
        {
            ep_obj.insert("body".into(), snap_body.clone());
        }
        if let Some(assertions) = snap_ep.get("assertions")
            && assertions.is_array()
        {
            ep_obj.insert("assertions".into(), assertions.clone());
        }
        if let Some(captures) = snap_ep.get("captures")
            && captures.is_array()
        {
            ep_obj.insert("captures".into(), captures.clone());
        }
        if let Some(tag) = snap_ep.get("tag").and_then(serde_json::Value::as_str)
            && !tag.trim().is_empty()
        {
            ep_obj.insert(
                "tag".into(),
                serde_json::Value::String(tag.trim().to_string()),
            );
        }
        if let Some(gate) = snap_ep.get("gate").and_then(serde_json::Value::as_bool) {
            ep_obj.insert("gate".into(), serde_json::Value::Bool(gate));
        }
        if let Some(desc) = snap_ep
            .get("description")
            .and_then(serde_json::Value::as_str)
            && !desc.trim().is_empty()
        {
            ep_obj.insert(
                "description".into(),
                serde_json::Value::String(desc.to_string()),
            );
        }
    }
}

async fn load_supplier_channels(
    pool: &PgPool,
    supplier_id: Uuid,
) -> Result<Vec<LiveChannelRow>, ApiError> {
    let rows = sqlx::query(
        r"
        SELECT id, channel_code, name, path_prefix, cost_price, qps_limit, config
        FROM channels
        WHERE supplier_id = $1
        ORDER BY channel_code
        ",
    )
    .bind(supplier_id)
    .fetch_all(pool)
    .await
    .map_err(|e| ApiError::internal(format!("list channels: {e}")))?;

    Ok(rows
        .into_iter()
        .map(|r| LiveChannelRow {
            id: r.get("id"),
            channel_code: r.get("channel_code"),
            name: r.get("name"),
            path_prefix: r.get("path_prefix"),
            cost_price: r.get("cost_price"),
            qps_limit: r.get("qps_limit"),
            config: r.get("config"),
        })
        .collect())
}

fn strip_snapshot_tls_client_keys(endpoints: &mut [serde_json::Value]) {
    for ep in endpoints {
        if let Some(tls_obj) = ep
            .as_object_mut()
            .and_then(|o| o.get_mut("tls"))
            .and_then(serde_json::Value::as_object_mut)
        {
            tls_obj.remove("client_key");
        }
    }
}

async fn build_supplier_endpoints_value_from_channels(
    pool: &PgPool,
    supplier_id: Uuid,
    supplier_upstream_url: &str,
    channels: &[LiveChannelRow],
) -> Result<serde_json::Value, ApiError> {
    let latest_ver = repo::get_latest_version_for_supplier(pool, supplier_id)
        .await
        .map_err(|e| ApiError::internal(format!("latest version: {e}")))?;

    let mut endpoints: Vec<serde_json::Value> = channels
        .iter()
        .map(|ch| {
            let mut ep = channel_row_to_workbench_endpoint(ch);
            if let Ok(spec) = parse_channel_config_egress(&ch.config)
                && !spec.base_url.trim().is_empty()
                && spec.base_url.trim() != supplier_upstream_url.trim()
                && let Some(obj) = ep.as_object_mut()
            {
                obj.insert("base_url".into(), serde_json::Value::String(spec.base_url));
            }
            ep
        })
        .collect();
    overlay_snapshot_metadata(
        &mut endpoints,
        latest_ver.as_ref().map(|v| &v.endpoints_snapshot),
    );
    backfill_multipart_default_bodies(&mut endpoints);
    if endpoints.is_empty() {
        if let Some(snap_arr) = latest_ver
            .as_ref()
            .and_then(|v| v.endpoints_snapshot.as_array())
            .filter(|a| !a.is_empty())
        {
            endpoints.clone_from(snap_arr);
            strip_snapshot_tls_client_keys(&mut endpoints);
        } else {
            endpoints.push(serde_json::json!({
                "id": "ep-1",
                "name": "默认接口",
                "method": "POST",
                "path": "/",
                "body_encoding": "json",
                "body_content_type": "json",
                "body": {},
                "assertions": [{"type": "status_range", "min": 200, "max": 399}],
                "gate": true
            }));
        }
    }
    Ok(serde_json::Value::Array(endpoints))
}

async fn build_supplier_endpoints_value(
    pool: &PgPool,
    supplier_id: Uuid,
    supplier_upstream_url: &str,
) -> Result<serde_json::Value, ApiError> {
    let channels = load_supplier_channels(pool, supplier_id).await?;
    build_supplier_endpoints_value_from_channels(
        pool,
        supplier_id,
        supplier_upstream_url,
        &channels,
    )
    .await
}

fn backfill_multipart_default_bodies(endpoints: &mut [serde_json::Value]) {
    for ep in endpoints {
        let Some(ep_obj) = ep.as_object_mut() else {
            continue;
        };
        if ep_obj
            .get("body_encoding")
            .and_then(serde_json::Value::as_str)
            != Some("multipart")
        {
            continue;
        }
        if ep_obj.get("body") != Some(&serde_json::json!({})) {
            continue;
        }
        let Some(parts) = ep_obj
            .get("multipart_parts")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        let mut fields: Vec<(String, serde_json::Value)> = Vec::new();
        for part in parts {
            if let Some(src) = part
                .get("source_field")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                fields.push((src.to_string(), serde_json::Value::String(String::new())));
            }
            if let Some(fn_field) = part
                .get("filename_field")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                fields.push((
                    fn_field.to_string(),
                    serde_json::Value::String(String::new()),
                ));
            }
        }
        if !fields.is_empty() {
            let skel = mazbri_core::build_object_skeleton(
                fields.iter().map(|(k, v)| (k.as_str(), v.clone())),
            );
            ep_obj.insert("body".into(), skel);
        }
    }
}

/// 只读反开供应商视图：若已有活跃草稿则返回该草稿，否则在内存构造脱敏只读快照（零落库写入，供观察者 `R_VIEWER` 使用）。
///
/// # Errors
///
/// 供应商不存在或底层数据库查询失败时返回错误。
pub async fn preview_draft_from_supplier(
    pool: &PgPool,
    supplier_id: Uuid,
) -> Result<DraftDto, ApiError> {
    let row = sqlx::query(
        r"
        SELECT supplier_code, name, upstream_url, config, created_at, updated_at
        FROM suppliers WHERE id = $1
        ",
    )
    .bind(supplier_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| ApiError::internal(format!("get supplier: {e}")))?
    .ok_or_else(|| ApiError::not_found("supplier".into(), supplier_id.to_string()))?;

    if let Some(existing) = repo::find_active_draft_for_supplier(pool, supplier_id)
        .await
        .map_err(|e| ApiError::internal(format!("find active draft: {e}")))?
    {
        return with_gate(pool, existing).await;
    }

    let code: String = row.get("supplier_code");
    let name: String = row.get("name");
    let upstream_url: String = row.get("upstream_url");
    let raw_config: serde_json::Value = row.get("config");
    let created_at: chrono::DateTime<chrono::Utc> = row.get("created_at");
    let updated_at: chrono::DateTime<chrono::Utc> = row.get("updated_at");
    let upstream_type = raw_config
        .get("upstream_type")
        .and_then(|v| v.as_str())
        .unwrap_or("transparent")
        .to_string();
    let config = mask_config_credentials(raw_config);
    let endpoints = mask_endpoints_secrets(
        build_supplier_endpoints_value(pool, supplier_id, &upstream_url).await?,
    );

    Ok(DraftDto {
        id: Uuid::nil(),
        draft_code: format!("readonly-{code}"),
        name,
        description: Some(format!("只读查看供应商 {code}")),
        upstream_type,
        upstream_url,
        config,
        endpoints,
        workbench_env: default_workbench_env(),
        status: "readonly".into(),
        source: "supplier".into(),
        linked_supplier_id: Some(supplier_id),
        created_by: None,
        created_at,
        updated_at,
        gate: Vec::new(),
    })
}

fn resolve_write_keyring<'a>(
    slot: &mut Option<Result<Arc<RootMaterialKeyring>, ApiError>>,
    cached: &'a mut Option<Arc<RootMaterialKeyring>>,
) -> Result<&'a RootMaterialKeyring, ApiError> {
    if cached.is_none() {
        let kr = slot
            .take()
            .transpose()?
            .ok_or_else(|| ApiError::internal("root material keyring unavailable"))?;
        *cached = Some(kr);
    }
    cached
        .as_deref()
        .ok_or_else(|| ApiError::internal("root material keyring unavailable"))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn draft_from_supplier(
    pool: &PgPool,
    supplier_id: Uuid,
    force_resync: bool,
    actor: &str,
    is_super_admin: bool,
    keyring: Result<Arc<RootMaterialKeyring>, ApiError>,
) -> Result<DraftDto, ApiError> {
    let row = load_supplier_for_draft(pool, supplier_id).await?;
    let (code, name, upstream_url, raw_config) = row;
    let upstream_type = raw_config
        .get("upstream_type")
        .and_then(|v| v.as_str())
        .unwrap_or("transparent")
        .to_string();
    let mut channels = load_supplier_channels(pool, supplier_id).await?;
    let raw_endpoints =
        build_supplier_endpoints_value_from_channels(pool, supplier_id, &upstream_url, &channels)
            .await?;

    // 真实超管权限守卫：非超管禁止反开含 mTLS 私钥或 insecure_skip_verify 的高特权供应商为可写草稿！
    if !is_super_admin && super::has_privileged_tls_material(&raw_config, &raw_endpoints) {
        return Err(ApiError::Forbidden);
    }

    let existing_draft = repo::find_active_draft_for_supplier(pool, supplier_id)
        .await
        .map_err(|e| ApiError::internal(format!("find active draft: {e}")))?;
    if !force_resync && let Some(existing) = existing_draft {
        if !is_super_admin
            && super::has_privileged_tls_material(&existing.config, &existing.endpoints)
        {
            return Err(ApiError::Forbidden);
        }
        return with_gate(pool, existing).await;
    }

    let target_draft_id = existing_draft.as_ref().map_or_else(Uuid::now_v7, |d| d.id);
    let config_for_draft = reseal_live_secrets_for_draft(
        &raw_config,
        supplier_id,
        target_draft_id,
        &mut channels,
        keyring,
    )?;
    let endpoints_for_draft =
        build_supplier_endpoints_value_from_channels(pool, supplier_id, &upstream_url, &channels)
            .await?;

    let description = format!("反开自供应商 {code}");
    let row = if let Some(existing) = existing_draft {
        repo::update_draft(
            pool,
            repo::DraftUpdate {
                id: existing.id,
                name: Some(&name),
                description: Some(&description),
                upstream_type: Some(&upstream_type),
                upstream_url: Some(&upstream_url),
                config: Some(&config_for_draft),
                endpoints: Some(&endpoints_for_draft),
                workbench_env: None,
                status: Some("draft"),
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("resync draft: {e}")))?
        .ok_or_else(|| ApiError::not_found("draft".into(), existing.id.to_string()))?
    } else {
        let draft_code = format!("from-{code}-{}", &Uuid::new_v4().to_string()[..6]);
        let workbench_env = default_workbench_env();
        repo::insert_draft(
            pool,
            repo::NewDraft {
                id: target_draft_id,
                draft_code: &draft_code,
                name: &name,
                description: Some(&description),
                upstream_type: &upstream_type,
                upstream_url: &upstream_url,
                config: &config_for_draft,
                endpoints: &endpoints_for_draft,
                workbench_env: &workbench_env,
                source: "supplier",
                linked_supplier_id: Some(supplier_id),
                created_by: Some(actor),
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("create draft from supplier: {e}")))?
    };

    with_gate(pool, row).await
}

async fn load_supplier_for_draft(
    pool: &PgPool,
    supplier_id: Uuid,
) -> Result<(String, String, String, serde_json::Value), ApiError> {
    let row = sqlx::query(
        r"
        SELECT supplier_code, name, upstream_url, config
        FROM suppliers WHERE id = $1
        ",
    )
    .bind(supplier_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| ApiError::internal(format!("get supplier: {e}")))?
    .ok_or_else(|| ApiError::not_found("supplier".into(), supplier_id.to_string()))?;
    Ok((
        row.get("supplier_code"),
        row.get("name"),
        row.get("upstream_url"),
        row.get("config"),
    ))
}

fn reseal_live_secrets_for_draft(
    raw_config: &serde_json::Value,
    supplier_id: Uuid,
    target_draft_id: Uuid,
    channels: &mut [LiveChannelRow],
    keyring: Result<Arc<RootMaterialKeyring>, ApiError>,
) -> Result<serde_json::Value, ApiError> {
    let draft_owner_id = target_draft_id.to_string();
    let supplier_owner_id = supplier_id.to_string();
    let mut keyring_slot = Some(keyring);
    let mut resolved_keyring: Option<Arc<RootMaterialKeyring>> = None;

    let mut sup_cfg = SupplierConfig::parse_for_draft_write(raw_config)
        .map_err(|e| ApiError::validation(format!("CONFIG_INVALID: {e}")))?
        .normalize_disabled_sections();
    if sup_cfg.has_non_empty_secrets() {
        let kr = resolve_write_keyring(&mut keyring_slot, &mut resolved_keyring)?;
        sup_cfg = sup_cfg
            .decrypt_credentials_for_runtime(kr, SECRET_OWNER_KIND_SUPPLIER, &supplier_owner_id)
            .map_err(|e| ApiError::internal(format!("decrypt supplier credentials: {e}")))?
            .encrypt_credentials_for_storage(kr, SECRET_OWNER_KIND_DRAFT, &draft_owner_id)
            .map_err(|e| ApiError::internal(format!("encrypt draft credentials: {e}")))?;
    }
    let config_for_draft = sup_cfg
        .to_json_value()
        .map_err(|e| ApiError::validation(e.to_string()))?;

    for ch in channels {
        if let Ok(mut spec) = parse_channel_config_egress(&ch.config) {
            spec.tls = spec.tls.take().and_then(UpstreamTlsSpec::normalized);
            if spec
                .tls
                .as_ref()
                .and_then(|t| t.client_key.as_deref())
                .is_some_and(|k| !k.trim().is_empty())
            {
                let kr = resolve_write_keyring(&mut keyring_slot, &mut resolved_keyring)?;
                spec = spec
                    .decrypt_secrets_for_runtime(kr, SECRET_OWNER_KIND_CHANNEL, &ch.id.to_string())
                    .map_err(|e| ApiError::internal(format!("decrypt channel tls key: {e}")))?
                    .encrypt_secrets_for_storage(kr, SECRET_OWNER_KIND_DRAFT, &draft_owner_id)
                    .map_err(|e| {
                        ApiError::internal(format!("encrypt draft endpoint tls key: {e}"))
                    })?;
                ch.config = super::channel_config_with_egress(&ch.config, &spec)?;
            }
        }
    }
    Ok(config_for_draft)
}

fn extract_enabled_kv_items(
    ep: &serde_json::Value,
    entries_key: &str,
    map_key: &str,
) -> Vec<(String, String, Option<String>)> {
    if let Some(arr) = ep.get(entries_key).and_then(serde_json::Value::as_array) {
        let mut out = Vec::new();
        for row in arr {
            if row.get("enabled").and_then(serde_json::Value::as_bool) == Some(false) {
                continue;
            }
            let Some(k) = row
                .get("key")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let v = row
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            let desc = row
                .get("desc")
                .or_else(|| row.get("description"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            out.push((k.to_string(), v, desc));
        }
        return out;
    }
    if let Some(map) = ep.get(map_key).and_then(serde_json::Value::as_object) {
        let mut pairs: Vec<(&String, &serde_json::Value)> = map.iter().collect();
        pairs.sort_by_key(|(a, _)| *a);
        return pairs
            .into_iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .map(|(k, v)| {
                let s = v
                    .as_str()
                    .map_or_else(|| v.to_string(), ToString::to_string);
                (k.clone(), s, None)
            })
            .collect();
    }
    Vec::new()
}

fn kv_items_to_postman(items: Vec<(String, String, Option<String>)>) -> Vec<serde_json::Value> {
    items
        .into_iter()
        .map(|(k, v, desc)| {
            let mut m = serde_json::Map::new();
            m.insert("key".into(), serde_json::Value::String(k));
            m.insert("value".into(), serde_json::Value::String(v));
            if let Some(d) = desc {
                m.insert("description".into(), serde_json::Value::String(d));
            }
            serde_json::Value::Object(m)
        })
        .collect()
}

fn build_postman_formdata(ep: &serde_json::Value) -> serde_json::Value {
    let mut form_items = Vec::new();
    let body_val = ep.get("body").unwrap_or(&serde_json::Value::Null);
    if let Some(parts) = ep
        .get("multipart_parts")
        .and_then(serde_json::Value::as_array)
    {
        for part in parts {
            let Some(name) = part
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let kind = part
                .get("kind")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("text");
            if kind == "file_base64" {
                let dyn_name = part
                    .get("filename_field")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|f| mazbri_core::normalize_object_field_path(f).ok())
                    .and_then(|p| mazbri_core::json_path::extract_by_path(body_val, &p))
                    .and_then(|v| v.as_str().map(str::to_string))
                    .filter(|s| !s.trim().is_empty());
                let src = dyn_name
                    .or_else(|| {
                        part.get("default_filename")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "file.bin".into());
                form_items.push(serde_json::json!({
                    "key": name,
                    "src": src,
                    "type": "file"
                }));
            } else {
                let extracted = part
                    .get("source_field")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|f| mazbri_core::normalize_object_field_path(f).ok())
                    .and_then(|p| mazbri_core::json_path::extract_by_path(body_val, &p));
                let value_str = match extracted {
                    Some(serde_json::Value::String(s)) => s,
                    Some(serde_json::Value::Number(n)) => n.to_string(),
                    Some(serde_json::Value::Bool(b)) => b.to_string(),
                    _ => String::new(),
                };
                form_items.push(serde_json::json!({
                    "key": name,
                    "value": value_str,
                    "type": "text"
                }));
            }
        }
    }
    serde_json::json!({
        "mode": "formdata",
        "formdata": form_items
    })
}

fn build_postman_body(method: &str, ep: &serde_json::Value) -> Option<serde_json::Value> {
    let encoding = ep
        .get("body_encoding")
        .or_else(|| ep.get("body_content_type"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("json");
    if encoding == "none" || matches!(method, "GET" | "HEAD") {
        return None;
    }
    if encoding == "multipart" {
        return Some(build_postman_formdata(ep));
    }
    if encoding == "form" {
        let mut form_items = Vec::new();
        if let Some(body_obj) = ep.get("body").and_then(serde_json::Value::as_object) {
            for (k, v) in body_obj {
                let s = v
                    .as_str()
                    .map_or_else(|| v.to_string(), ToString::to_string);
                form_items.push(serde_json::json!({
                    "key": k,
                    "value": s,
                    "type": "text"
                }));
            }
        }
        return Some(serde_json::json!({
            "mode": "urlencoded",
            "urlencoded": form_items
        }));
    }
    let body_val = ep.get("body").filter(|v| !v.is_null())?;
    let raw_body = match body_val {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    Some(serde_json::json!({
        "mode": "raw",
        "raw": raw_body,
        "options": { "raw": { "language": "json" } }
    }))
}

pub(crate) fn export_postman_item(upstream_url: &str, ep: &serde_json::Value) -> serde_json::Value {
    let method = ep
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("GET")
        .to_uppercase();
    let path = ep
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("/");
    let name = ep
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(path);
    let headers = kv_items_to_postman(extract_enabled_kv_items(ep, "header_entries", "headers"));

    let query_items = extract_enabled_kv_items(ep, "query_entries", "query");
    let base_url = format!("{}{}", upstream_url.trim_end_matches('/'), path);
    let raw_url = if query_items.is_empty() {
        base_url
    } else {
        let qs: String = query_items
            .iter()
            .map(|(k, v, _)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        format!("{base_url}?{qs}")
    };
    let pm_query = kv_items_to_postman(query_items);

    let mut url_obj = serde_json::Map::new();
    url_obj.insert("raw".into(), serde_json::Value::String(raw_url));
    if !pm_query.is_empty() {
        url_obj.insert("query".into(), serde_json::Value::Array(pm_query));
    }

    let mut request = serde_json::Map::new();
    request.insert("method".into(), serde_json::Value::String(method.clone()));
    request.insert("header".into(), serde_json::Value::Array(headers));
    request.insert("url".into(), serde_json::Value::Object(url_obj));
    if let Some(desc) = ep
        .get("description")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        request.insert(
            "description".into(),
            serde_json::Value::String(desc.to_string()),
        );
    }
    if let Some(body) = build_postman_body(&method, ep) {
        request.insert("body".into(), body);
    }

    serde_json::json!({
        "name": name,
        "request": serde_json::Value::Object(request),
    })
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn export_postman(pool: &PgPool, id: Uuid) -> Result<serde_json::Value, ApiError> {
    let d = get_draft(pool, id).await?;
    let mut items = Vec::new();
    if let Some(arr) = d.endpoints.as_array() {
        for ep in arr {
            items.push(export_postman_item(&d.upstream_url, ep));
        }
    }
    Ok(serde_json::json!({
        "info": {
            "name": d.name,
            "schema": "https://schema.getpostman.com/json/collection/v2.1.0/collection.json"
        },
        "item": items
    }))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn transform_preview(
    pool: &PgPool,
    engine: &RuntimeEngine,
    id: Option<Uuid>,
    req: RunRequest,
    is_super_admin: bool,
) -> Result<serde_json::Value, ApiError> {
    let resolved = super::resolve_run_row(pool, id, &req, is_super_admin).await?;
    let row = &resolved.row;

    let cfg = SupplierConfig::parse_and_validate(&row.config)
        .map_err(|e| ApiError::validation(format!("CONFIG_INVALID: {e}")))?;

    let env = parse_workbench_env_with_id(&row.workbench_env, req.env_id.as_deref());
    let ep = endpoint_by_id(&row.endpoints, req.endpoint_id.as_deref());
    let empty_ep = serde_json::json!({});
    let empty_caps = HashMap::new();
    let caps_ref = req.captures.as_ref().unwrap_or(&empty_caps);
    let built = build_workbench_spec_with_captures(
        ep.unwrap_or(&empty_ep),
        &env,
        Some(caps_ref),
        Some(&cfg),
        &row.upstream_url,
    )?;

    let final_base_url = if built.spec.base_url.trim().is_empty() {
        super::apply_env_str(&row.upstream_url, &env)
    } else {
        built.spec.base_url.clone()
    };
    let mut final_token_urls = Vec::new();
    if let Some(tok) = cfg
        .auth_flow
        .as_ref()
        .filter(|a| a.enabled)
        .map(|a| super::apply_env_str(&a.token_url, &env))
        .filter(|s| !s.trim().is_empty())
    {
        final_token_urls.push(tok);
    }
    if let Some(ep_tok) = built
        .spec
        .auth
        .as_ref()
        .and_then(|a| a.token_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !final_token_urls.iter().any(|u| u == ep_tok)
    {
        final_token_urls.push(ep_tok.to_string());
    }
    super::guard_expanded_run_origin_pinning(&super::ExpandedRunOriginInput {
        row,
        existing: resolved.existing.as_ref(),
        reused_stored_secrets: resolved.reused_stored_secrets,
        env_id: req.env_id.as_deref(),
        endpoint_id: req.endpoint_id.as_deref(),
        final_base_url: &final_base_url,
        final_token_urls: &final_token_urls,
    })?;

    let payload = built.payload.clone();
    let endpoint_key = ep.and_then(|e| workbench_endpoint_key(e, req.endpoint_id.as_deref()));
    let (cfg, spec) = super::common::decrypt_draft_runtime_secrets(cfg, built.spec, row.id)?;

    let mut credentials = HashMap::new();
    if let Some(ref auth) = cfg.auth_flow {
        credentials.clone_from(&auth.credentials);
    }

    let input = InvokeInput {
        supplier_id: row.linked_supplier_id.map_or_default(|u| u.to_string()),
        supplier_code: format!("preview:{}", row.draft_code),
        channel_id: endpoint_key.unwrap_or_else(|| row.id.to_string()),
        request_id: Uuid::new_v4().to_string(),
        payload,
        raw_payload_json: None,
        spec: Arc::new(spec),
        spec_validated: true,
        config: Some(Arc::new(cfg)),
        timeout: Duration::from_secs(5),
        mode: ExecuteMode::TransformPreview,
        options: ExecuteOptions {
            max_body_capture_bytes: 64 * 1024,
            mask_secrets: true,
            collect_trace: true,
        },
        pipeline_keys: Some(Arc::new(
            mazbri_upstream_runtime::pipeline_keys_from_credentials(&credentials),
        )),
        credentials,
        artifact_bytes: None,
        descriptor_pool: None,
        cache_key: None,
    };
    let result = engine.invoke(input).await;
    Ok(serde_json::json!({
        "ok": result.ok,
        "stages": result.stages,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn sample_sm4_live_channel() -> LiveChannelRow {
        LiveChannelRow {
            id: Uuid::now_v7(),
            channel_code: "UPUPT-ENV-SC-SM4-DEFAULT".to_string(),
            name: "国密SM4信封通道".to_string(),
            path_prefix: "/".to_string(),
            cost_price: Decimal::from_str("0.002500").unwrap(),
            qps_limit: 50,
            config: serde_json::json!({
                "egress": {
                    "adapter": "http_envelope",
                    "operation": "queryOrder",
                    "base_url": "https://partner.example.com",
                    "request": {
                        "method": "POST",
                        "path": "/sm4",
                        "body_encoding": "json",
                        "headers": { "X-Partner": "mazbri" },
                        "query": { "ver": "2" },
                        "wrap": "method_biz_content"
                    },
                    "response": { "unwrap": "$.data" },
                    "crypto": {
                        "version": 1,
                        "order": "encrypt_then_sign",
                        "canon": "sorted_kv",
                        "encodings": {
                            "payload": { "hex": { "case": "lower" } },
                            "signature": "base64",
                            "iv": "base64"
                        },
                        "slots": [
                            { "role": "sign", "location": "json", "name": "sign" },
                            { "role": "cipher", "location": "json", "name": "biz_content" }
                        ],
                        "iv": "random",
                        "scope": "whole_body",
                        "allow_insecure": false,
                        "crypt": { "alg": "sm4-cbc-pkcs7" },
                        "sign": { "alg": "hmac-sm3" }
                    }
                }
            }),
        }
    }

    #[test]
    fn reverse_import_restores_sm4_envelope_and_roundtrips_spec() {
        let live_channel = sample_sm4_live_channel();

        let mut endpoints = vec![channel_row_to_workbench_endpoint(&live_channel)];
        let snapshot = serde_json::json!([
            {
                "channel_code": "UPUPT-ENV-SC-SM4-DEFAULT",
                "body": { "orderNo": "ORD-001" }
            }
        ]);
        overlay_snapshot_metadata(&mut endpoints, Some(&snapshot));
        let ep = &endpoints[0];
        assert_eq!(ep["method"], "POST");
        assert_eq!(ep["path"], "/sm4");
        assert_eq!(ep["path_prefix"], "/");
        assert_eq!(ep["cost_price"], "0.0025");
        assert_eq!(ep["qps_limit"], 50);
        assert_eq!(ep["adapter"], "http_envelope");
        assert_eq!(ep["operation"], "queryOrder");
        assert_eq!(ep["wrap"], "method_biz_content");
        assert_eq!(ep["unwrap"], "$.data");
        assert_eq!(ep["crypto"]["crypt"]["alg"], "sm4-cbc-pkcs7");
        assert_eq!(ep["crypto"]["sign"]["alg"], "hmac-sm3");
        assert_eq!(ep["crypto"]["slots"][1]["name"], "biz_content");
        assert_eq!(ep["body"]["orderNo"], "ORD-001");

        let raw_supplier_cfg = serde_json::json!({
            "upstream_type": "transparent",
            "auth_flow": {
                "enabled": false,
                "profile": "none",
                "credentials": {
                    "crypto_data_key": "enc:v3:1:aes-256-gcm:demo1",
                    "crypto_mac_key": "enc:v3:1:aes-256-gcm:demo2"
                }
            }
        });
        let parsed_cfg =
            SupplierConfig::parse_and_validate(&raw_supplier_cfg).expect("valid config");
        let rebuilt = super::super::build_workbench_spec(
            ep,
            &HashMap::new(),
            Some(&parsed_cfg),
            "https://partner.example.com",
        )
        .expect("rebuilt spec must succeed without auth deadlock");
        assert_eq!(rebuilt.spec.request.method, "POST");
        assert_eq!(rebuilt.spec.request.path, "/sm4");
        assert_eq!(rebuilt.spec.adapter, "http_envelope");
        assert!(rebuilt.spec.crypto.is_some());
        assert!(rebuilt.spec.auth.is_none());
    }

    #[test]
    fn export_postman_item_serializes_headers_query_and_body() {
        let ep = serde_json::json!({
            "name": "查询订单",
            "description": "SM4 查询接口",
            "method": "POST",
            "path": "/sm4",
            "body_encoding": "json",
            "header_entries": [
                { "key": "X-App", "value": "demo", "description": "应用标识", "enabled": true },
                { "key": "X-Disabled", "value": "no", "enabled": false }
            ],
            "query_entries": [
                { "key": "v", "value": "1", "enabled": true }
            ],
            "body": { "orderId": "1001" }
        });
        let item = export_postman_item("https://partner.example.com/", &ep);
        assert_eq!(item["name"], "查询订单");
        assert_eq!(item["request"]["method"], "POST");
        assert_eq!(item["request"]["description"], "SM4 查询接口");
        assert_eq!(
            item["request"]["url"]["raw"],
            "https://partner.example.com/sm4?v=1"
        );
        assert_eq!(item["request"]["header"].as_array().unwrap().len(), 1);
        assert_eq!(item["request"]["header"][0]["key"], "X-App");
        assert_eq!(item["request"]["body"]["mode"], "raw");
    }

    #[test]
    fn parse_curl_supports_multipart_form_flags_and_strips_content_type() {
        let cmd = "curl -X POST 'https://api.example.com/imgdef/compare' \
            -H 'Content-Type: multipart/form-data' \
            -H 'X-API-Key: k' \
            -F 'filename=a.png' \
            --form-string 'tag=@literal' \
            -F 'image=@/tmp/a.png;type=image/png'";
        let parsed = parse_curl(cmd).expect("parse curl multipart");
        assert_eq!(parsed.method, "POST");
        assert_eq!(parsed.path, "/imgdef/compare");
        assert_eq!(parsed.body_encoding.as_deref(), Some("multipart"));
        assert_eq!(parsed.body_content_type.as_deref(), Some("json"));
        assert!(!parsed.headers.contains_key("Content-Type"));
        assert_eq!(
            parsed.headers.get("X-API-Key").map(String::as_str),
            Some("k")
        );
        assert_eq!(parsed.multipart_parts.len(), 3);
        assert_eq!(parsed.multipart_parts[0]["kind"], "text");
        assert_eq!(parsed.multipart_parts[1]["kind"], "text");
        assert_eq!(parsed.multipart_parts[2]["kind"], "file_base64");
        assert_eq!(parsed.multipart_parts[2]["default_filename"], "a.png");
        assert_eq!(parsed.multipart_parts[2]["content_type"], "image/png");
        let body = parsed.body.expect("body");
        assert_eq!(body["filename"], "a.png");
        assert_eq!(body["tag"], "@literal");
        assert_eq!(body["image"], "");
    }

    #[test]
    fn postman_formdata_import_and_export_roundtrip() {
        let items = vec![serde_json::json!({
            "name": "图像比对",
            "request": {
                "method": "POST",
                "url": "https://api.example.com/imgdef/compare",
                "header": [
                    { "key": "Content-Type", "value": "multipart/form-data" },
                    { "key": "X-API-Key", "value": "secret" }
                ],
                "body": {
                    "mode": "formdata",
                    "formdata": [
                        { "key": "filename", "value": "sample.jpg", "type": "text" },
                        { "key": "image", "src": "/path/to/portrait.jpg", "type": "file" }
                    ]
                }
            }
        })];
        let mut out = Vec::new();
        let mut base = String::new();
        collect_postman_items(&serde_json::Value::Array(items), &mut out, &mut base, 0);
        assert_eq!(out.len(), 1);
        let ep = &out[0];
        assert_eq!(ep["body_encoding"], "multipart");
        assert_eq!(ep["body_content_type"], "json");
        assert!(ep["headers"].get("Content-Type").is_none());
        assert_eq!(ep["multipart_parts"].as_array().unwrap().len(), 2);
        assert_eq!(ep["body"]["filename"], "sample.jpg");

        let exported = export_postman_item("https://api.example.com", ep);
        assert_eq!(exported["request"]["body"]["mode"], "formdata");
        let fd = exported["request"]["body"]["formdata"].as_array().unwrap();
        assert_eq!(fd.len(), 2);
        assert_eq!(fd[0]["key"], "filename");
        assert_eq!(fd[0]["value"], "sample.jpg");
        assert_eq!(fd[1]["key"], "image");
        assert_eq!(fd[1]["src"], "portrait.jpg");
        assert_eq!(fd[1]["type"], "file");
    }

    #[test]
    fn reverse_opened_multipart_preserves_snapshot_or_builds_skeleton() {
        let row = LiveChannelRow {
            id: Uuid::now_v7(),
            channel_code: "XT-IMAGE-COMPARE".into(),
            name: "星图图像相似度比对".into(),
            path_prefix: "/v1/xt/image/compare".into(),
            cost_price: Decimal::from_str("0.09").unwrap(),
            qps_limit: 100,
            config: serde_json::json!({
                "egress": {
                    "adapter": "http_json",
                    "base_url": "http://192.168.50.254:16002",
                    "request": {
                        "method": "POST",
                        "path": "/imgdef/compare",
                        "body_encoding": "multipart",
                        "multipart_parts": [
                            { "name": "filename", "source_field": "filename", "kind": "text", "required": true },
                            { "name": "image", "source_field": "files[0].b64", "kind": "file_base64", "filename_field": "filename", "required": true }
                        ]
                    }
                }
            }),
        };

        // Case 1: no snapshot -> backfill skeleton
        let mut no_snap = vec![channel_row_to_workbench_endpoint(&row)];
        overlay_snapshot_metadata(&mut no_snap, None);
        backfill_multipart_default_bodies(&mut no_snap);
        assert_eq!(no_snap[0]["body_encoding"], "multipart");
        assert_eq!(
            no_snap[0]["body"],
            serde_json::json!({ "filename": "", "files": [{ "b64": "" }] })
        );

        // Case 2: with snapshot -> preserve snapshot body
        let mut with_snap = vec![channel_row_to_workbench_endpoint(&row)];
        let snap = serde_json::json!([{
            "channel_code": "XT-IMAGE-COMPARE",
            "body": { "filename": "saved.jpg", "files": [{ "b64": "AAAA" }] }
        }]);
        overlay_snapshot_metadata(&mut with_snap, Some(&snap));
        backfill_multipart_default_bodies(&mut with_snap);
        assert_eq!(
            with_snap[0]["body"],
            serde_json::json!({ "filename": "saved.jpg", "files": [{ "b64": "AAAA" }] })
        );
    }
}
