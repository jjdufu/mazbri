use crate::model::CBProPolicyConfig;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

const SHARED_SCOPE_KEY: &str = "__shared__";
const BASE64_MIN_AUTO_DIGEST_LEN: usize = 256;

/// Resolves the `CBPro` cache/vault isolation scope key.
///
/// Returns `tenant_id` whenever `policy.tenant_isolated`, `has_route_override`, or
/// `is_encrypted_tenant` is true; otherwise returns `"__shared__"`.
#[must_use]
pub fn resolve_cbpro_scope_key<'a>(
    tenant_id: &'a str,
    policy: &CBProPolicyConfig,
    has_route_override: bool,
    is_encrypted_tenant: bool,
) -> &'a str {
    if policy.tenant_isolated || has_route_override || is_encrypted_tenant {
        tenant_id
    } else {
        SHARED_SCOPE_KEY
    }
}

/// Computes a deterministic 64-char lowercase hex business fingerprint (`SHA-256`)
/// with length-prefixed encoding to eliminate concatenation collisions.
#[must_use]
pub fn compute_biz_fingerprint<'a, I>(
    scope_key: &str,
    policy: &CBProPolicyConfig,
    method: &str,
    path: &str,
    query: &str,
    headers: I,
    json_body: Option<&serde_json::Value>,
) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut hasher = Sha256::new();
    let method_upper = method.trim().to_ascii_uppercase();
    let norm_path = path.trim();
    hash_len_prefixed(&mut hasher, method_upper.as_bytes());
    hash_len_prefixed(&mut hasher, norm_path.as_bytes());

    if scope_key == SHARED_SCOPE_KEY {
        hash_len_prefixed(&mut hasher, b"shared_policy");
        hash_shared_policy_summary(&mut hasher, policy);
    } else {
        hash_len_prefixed(&mut hasher, b"tenant_policy");
    }

    let raw_query = query.trim_start_matches('?');
    if policy.fingerprint_fields.is_empty() {
        hash_len_prefixed(&mut hasher, b"full_normalized");
        let mut ignored_q: Vec<&str> = policy
            .ignore_query_keys
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        ignored_q.sort_unstable();

        let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(raw_query.as_bytes())
            .filter(|(k, _)| ignored_q.binary_search(&k.as_ref()).is_err())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.sort();
        hash_u64(&mut hasher, u64::try_from(pairs.len()).unwrap_or(u64::MAX));
        for (k, v) in pairs {
            hash_len_prefixed(&mut hasher, k.as_bytes());
            hash_len_prefixed(&mut hasher, v.as_bytes());
        }

        if let Some(body) = json_body {
            let mut cleaned = body.clone();
            for ignore_path in &policy.ignore_json_paths {
                remove_json_path(&mut cleaned, ignore_path);
            }
            let canonical = canonicalize_json_for_fingerprint(&cleaned);
            let encoded = serde_json::to_vec(&canonical).unwrap_or_default();
            hash_len_prefixed(&mut hasher, b"body_present");
            hash_len_prefixed(&mut hasher, &encoded);
        } else {
            hash_len_prefixed(&mut hasher, b"body_absent");
        }
    } else {
        hash_len_prefixed(&mut hasher, b"explicit_fields");
        let parsed_query: Vec<(String, String)> = url::form_urlencoded::parse(raw_query.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let header_list: Vec<(&'a str, &'a str)> = headers.into_iter().collect();

        for raw_field in &policy.fingerprint_fields {
            let field = raw_field.trim();
            hash_len_prefixed(&mut hasher, field.as_bytes());
            if let Some(q_key) = field.strip_prefix("query:") {
                let q_key = q_key.trim();
                let mut vals: Vec<&str> = parsed_query
                    .iter()
                    .filter(|(k, _)| k == q_key)
                    .map(|(_, v)| v.as_str())
                    .collect();
                vals.sort_unstable();
                hash_u64(&mut hasher, u64::try_from(vals.len()).unwrap_or(u64::MAX));
                for val in vals {
                    hash_len_prefixed(&mut hasher, val.as_bytes());
                }
            } else if let Some(h_key) = field.strip_prefix("header:") {
                let h_key = h_key.trim();
                let mut vals: Vec<&str> = header_list
                    .iter()
                    .filter(|(k, _)| k.trim().eq_ignore_ascii_case(h_key))
                    .map(|(_, v)| v.trim())
                    .collect();
                vals.sort_unstable();
                hash_u64(&mut hasher, u64::try_from(vals.len()).unwrap_or(u64::MAX));
                for val in vals {
                    hash_len_prefixed(&mut hasher, val.as_bytes());
                }
            } else if field.starts_with("$.") {
                if let Some(body) = json_body
                    && let Some(extracted) = mazbri_core::json_path::extract_by_path(body, field)
                {
                    let canonical = canonicalize_json_for_fingerprint(&extracted);
                    let encoded = serde_json::to_vec(&canonical).unwrap_or_default();
                    hash_len_prefixed(&mut hasher, b"present");
                    hash_len_prefixed(&mut hasher, &encoded);
                } else {
                    hash_len_prefixed(&mut hasher, b"absent");
                }
            }
        }
    }

    hex::encode(hasher.finalize())
}

fn hash_u64(hasher: &mut Sha256, val: u64) {
    hasher.update(val.to_be_bytes());
}

fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hash_u64(hasher, u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    hasher.update(bytes);
}

fn hash_shared_policy_summary(hasher: &mut Sha256, policy: &CBProPolicyConfig) {
    let mut fp_fields: Vec<&str> = policy
        .fingerprint_fields
        .iter()
        .map(|s| s.trim())
        .collect();
    fp_fields.sort_unstable();
    hash_sorted_str_slice(hasher, &fp_fields);

    let mut ign_q: Vec<&str> = policy.ignore_query_keys.iter().map(|s| s.trim()).collect();
    ign_q.sort_unstable();
    hash_sorted_str_slice(hasher, &ign_q);

    let mut ign_p: Vec<&str> = policy.ignore_json_paths.iter().map(|s| s.trim()).collect();
    ign_p.sort_unstable();
    hash_sorted_str_slice(hasher, &ign_p);

    if let Some(rule) = &policy.cacheable_biz_rule {
        hash_len_prefixed(hasher, b"biz_rule_some");
        hash_len_prefixed(hasher, rule.path.trim().as_bytes());
        let eq_bytes = serde_json::to_vec(&rule.equals).unwrap_or_default();
        hash_len_prefixed(hasher, &eq_bytes);
    } else {
        hash_len_prefixed(hasher, b"biz_rule_none");
    }

    if let Some(pdf_path) = &policy.pdf_cache_url_jsonpath {
        hash_len_prefixed(hasher, b"pdf_path_some");
        hash_len_prefixed(hasher, pdf_path.trim().as_bytes());
    } else {
        hash_len_prefixed(hasher, b"pdf_path_none");
    }
}

fn hash_sorted_str_slice(hasher: &mut Sha256, items: &[&str]) {
    hash_u64(hasher, u64::try_from(items.len()).unwrap_or(u64::MAX));
    for item in items {
        hash_len_prefixed(hasher, item.as_bytes());
    }
}

fn canonicalize_json_for_fingerprint(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), canonicalize_json_for_fingerprint(v));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(canonicalize_json_for_fingerprint).collect())
        }
        serde_json::Value::String(raw) => {
            if let Some(digest) = normalize_base64_subdigest(raw) {
                serde_json::Value::String(digest)
            } else {
                serde_json::Value::String(raw.clone())
            }
        }
        other => other.clone(),
    }
}

fn normalize_base64_subdigest(raw: &str) -> Option<String> {
    if let Some(rest) = raw.strip_prefix("data:")
        && let Some((mime, b64_part)) = rest.split_once(";base64,")
        && !mime.trim().is_empty()
    {
        let compact: String = b64_part
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let digest = hex::encode(Sha256::digest(compact.as_bytes()));
        return Some(format!("__b64_sha256__:{digest}"));
    }
    if raw.len() >= BASE64_MIN_AUTO_DIGEST_LEN {
        let compact: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if compact.len() >= BASE64_MIN_AUTO_DIGEST_LEN && STANDARD.decode(&compact).is_ok() {
            let digest = hex::encode(Sha256::digest(compact.as_bytes()));
            return Some(format!("__b64_sha256__:{digest}"));
        }
    }
    None
}

fn remove_json_path(root: &mut serde_json::Value, raw_path: &str) {
    let trimmed = raw_path.trim();
    let normalized = if trimmed.starts_with("$.") {
        trimmed.to_string()
    } else if !trimmed.is_empty() && !trimmed.starts_with('$') && !trimmed.starts_with('[') {
        format!("$.{trimmed}")
    } else {
        return;
    };
    let Ok(segments) = mazbri_core::json_path::parse_object_field_path(&normalized) else {
        return;
    };
    let Some((last, parents)) = segments.split_last() else {
        return;
    };
    let mut current = root;
    for seg in parents {
        current = match seg {
            mazbri_core::json_path::PathSegment::Key(key) => {
                let Some(obj) = current.as_object_mut() else {
                    return;
                };
                let Some(next) = obj.get_mut(*key) else {
                    return;
                };
                next
            }
            mazbri_core::json_path::PathSegment::Index(idx) => {
                let Some(arr) = current.as_array_mut() else {
                    return;
                };
                let Some(next) = arr.get_mut(*idx) else {
                    return;
                };
                next
            }
        };
    }
    match last {
        mazbri_core::json_path::PathSegment::Key(key) => {
            if let Some(obj) = current.as_object_mut() {
                obj.remove(*key);
            }
        }
        mazbri_core::json_path::PathSegment::Index(idx) => {
            if let Some(arr) = current.as_array_mut()
                && *idx < arr.len()
            {
                arr.remove(*idx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_core::channel_egress::BodyMatchRule;

    #[test]
    fn resolve_scope_key_enforces_isolation_overrides_and_encryption() {
        let mut policy = CBProPolicyConfig::default();
        assert_eq!(
            resolve_cbpro_scope_key("t-1", &policy, false, false),
            "t-1"
        );

        policy.tenant_isolated = false;
        assert_eq!(
            resolve_cbpro_scope_key("t-1", &policy, false, false),
            "__shared__"
        );
        assert_eq!(
            resolve_cbpro_scope_key("t-1", &policy, true, false),
            "t-1"
        );
        assert_eq!(
            resolve_cbpro_scope_key("t-1", &policy, false, true),
            "t-1"
        );
    }

    #[test]
    fn explicit_fingerprint_fields_normalize_query_header_json_and_base64_data_uri() {
        let policy = CBProPolicyConfig {
            tenant_isolated: false,
            fingerprint_fields: vec![
                "query:id_no".to_string(),
                "header:X-Merchant-Id".to_string(),
                "$.photo".to_string(),
                "$.extra.code".to_string(),
            ],
            ..CBProPolicyConfig::default()
        };

        let raw_payload = [0x5Au8; 240]; // 320 chars of base64 (>= 256)
        let b64 = STANDARD.encode(raw_payload);
        let b64_with_ws = format!("data:image/jpeg;base64,\n  {b64}\r\n");

        let body_a = serde_json::json!({
            "photo": b64_with_ws,
            "extra": { "code": "8000000001", "nonce": "n-1" },
            "trace_ts": 111
        });
        let body_b = serde_json::json!({
            "trace_ts": 999,
            "extra": { "nonce": "n-2", "code": "8000000001" },
            "photo": b64
        });

        let fp_a = compute_biz_fingerprint(
            "__shared__",
            &policy,
            "post",
            "/v1/verify",
            "seq=1&id_no=ABC",
            [("x-merchant-id", "M-1"), ("X-Ignored", "999")],
            Some(&body_a),
        );
        let fp_b = compute_biz_fingerprint(
            "__shared__",
            &policy,
            "POST",
            "/v1/verify",
            "id_no=ABC&seq=2",
            [("X-MERCHANT-ID", "M-1")],
            Some(&body_b),
        );
        assert_eq!(fp_a.len(), 64);
        assert_eq!(fp_a, fp_b);

        // Changing a short identifier must NOT be mistaken for base64 and must change fingerprint.
        let mut body_c = body_b.clone();
        body_c["extra"]["code"] = serde_json::json!("8000000002");
        let fp_c = compute_biz_fingerprint(
            "__shared__",
            &policy,
            "POST",
            "/v1/verify",
            "id_no=ABC",
            [("x-merchant-id", "M-1")],
            Some(&body_c),
        );
        assert_ne!(fp_a, fp_c);
    }

    #[test]
    fn shared_scope_hashes_policy_rules_and_fallback_ignores_configured_paths() {
        let mut p1 = CBProPolicyConfig {
            tenant_isolated: false,
            ignore_query_keys: vec!["seq".to_string()],
            ignore_json_paths: vec!["$.meta.req_id".to_string()],
            ..CBProPolicyConfig::default()
        };
        let mut p2 = p1.clone();
        p2.cacheable_biz_rule = Some(BodyMatchRule {
            path: "$.code".to_string(),
            equals: vec![serde_json::json!(0)],
        });

        let b1 = serde_json::json!({"a": 1, "b": 2, "meta": {"req_id": "r1"}});
        let b2 = serde_json::json!({"b": 2, "meta": {"req_id": "r2"}, "a": 1});

        let fp1 = compute_biz_fingerprint(
            "__shared__",
            &p1,
            "POST",
            "/v1/check",
            "b=2&seq=100&a=1",
            [],
            Some(&b1),
        );
        let fp1_reordered = compute_biz_fingerprint(
            "__shared__",
            &p1,
            "POST",
            "/v1/check",
            "a=1&b=2&seq=200",
            [],
            Some(&b2),
        );
        assert_eq!(fp1, fp1_reordered);

        p1.pdf_cache_url_jsonpath = Some("$.data.pdf".to_string());
        let fp_pdf_changed = compute_biz_fingerprint(
            "__shared__",
            &p1,
            "POST",
            "/v1/check",
            "a=1&b=2",
            [],
            Some(&b2),
        );
        let fp_rule_changed = compute_biz_fingerprint(
            "__shared__",
            &p2,
            "POST",
            "/v1/check",
            "a=1&b=2",
            [],
            Some(&b2),
        );
        assert_ne!(fp1, fp_pdf_changed);
        assert_ne!(fp1, fp_rule_changed);
    }
}
