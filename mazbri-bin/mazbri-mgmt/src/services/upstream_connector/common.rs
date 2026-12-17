use mazbri_core::{
    AuthInjectSpec, AuthProfile, ChannelEgressSpec, SupplierConfig, UpstreamTlsSpec,
    mask_tls_in_json, merge_tls_secret_in_json, profile_is_undeclared, supplier_secrets_key,
    upsert_egress_in_channel_config,
};

use super::{ApiError, Arc, Duration, RuntimeEngine, SsrfChecker};

/// 脱敏端点数组中的 `tls.client_key`（用于 `DraftDto` 及版本快照响应）。
#[must_use]
pub(crate) fn mask_endpoints_secrets(mut endpoints: serde_json::Value) -> serde_json::Value {
    if let Some(arr) = endpoints.as_array_mut() {
        for ep in arr {
            if let Some(tls) = ep.as_object_mut().and_then(|o| o.get_mut("tls")) {
                mask_tls_in_json(tls);
            }
        }
    }
    endpoints
}

/// 解密草稿运行期所需的供应商凭据与端点 TLS 私钥（按 `("draft", draft_id)` AAD 绑定）。
pub(super) fn decrypt_draft_runtime_secrets(
    mut cfg: SupplierConfig,
    mut spec: ChannelEgressSpec,
    draft_id: uuid::Uuid,
) -> Result<(SupplierConfig, ChannelEgressSpec), ApiError> {
    let draft_owner_id = draft_id.to_string();
    let needs_cfg = cfg.has_non_empty_secrets();
    let needs_spec = spec
        .tls
        .as_ref()
        .and_then(|t| t.client_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty());
    if !needs_cfg && !needs_spec {
        return Ok((cfg, spec));
    }
    let kr = supplier_secrets_key()
        .map_err(|e| ApiError::internal(format!("load supplier secrets key: {e}")))?;
    if needs_cfg {
        cfg = cfg
            .decrypt_credentials_for_runtime(
                kr.as_ref(),
                mazbri_core::SECRET_OWNER_KIND_DRAFT,
                &draft_owner_id,
            )
            .map_err(|e| ApiError::internal(format!("decrypt credentials: {e}")))?;
    }
    if needs_spec {
        spec = spec
            .decrypt_secrets_for_runtime(
                kr.as_ref(),
                mazbri_core::SECRET_OWNER_KIND_DRAFT,
                &draft_owner_id,
            )
            .map_err(|e| ApiError::internal(format!("decrypt egress secrets: {e}")))?;
    }
    Ok((cfg, spec))
}

fn find_existing_endpoint_tls<'a>(
    existing: Option<&'a serde_json::Value>,
    ep_id: Option<&str>,
    idx: usize,
) -> Option<&'a serde_json::Value> {
    let arr = existing?.as_array()?;
    if let Some(id) = ep_id.filter(|s| !s.is_empty())
        && let Some(found) = arr
            .iter()
            .find(|e| e.get("id").and_then(serde_json::Value::as_str) == Some(id))
    {
        return found.get("tls");
    }
    arr.get(idx).and_then(|e| e.get("tls"))
}

/// 校验、合并掩码并按 `("draft", draft_id)` AAD 加密草稿端点列表中的 `tls.client_key`，同时守卫特权 TLS 超管权限。
pub(crate) fn sanitize_and_encrypt_endpoints_tls(
    raw: &serde_json::Value,
    existing: Option<&serde_json::Value>,
    is_super_admin: bool,
    draft_owner_id: &str,
) -> Result<serde_json::Value, ApiError> {
    guard_endpoints_tls_mutation(Some(raw), existing, is_super_admin)?;
    let mut out = raw.clone();
    let Some(arr) = out.as_array_mut() else {
        return Ok(out);
    };
    for (idx, ep) in arr.iter_mut().enumerate() {
        let Some(ep_obj) = ep.as_object_mut() else {
            continue;
        };
        let ep_id = ep_obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let Some(tls_val) = ep_obj.get_mut("tls") else {
            continue;
        };
        if tls_val.is_null() {
            ep_obj.remove("tls");
            continue;
        }
        let old_tls = find_existing_endpoint_tls(existing, ep_id.as_deref(), idx);
        merge_tls_secret_in_json(tls_val, old_tls);
        let tls: UpstreamTlsSpec = serde_json::from_value(tls_val.clone()).map_err(|e| {
            ApiError::validation(format!("CONFIG_INVALID: endpoints[{idx}].tls: {e}"))
        })?;
        if (tls.insecure_skip_verify
            || tls
                .client_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()))
            && !is_super_admin
        {
            return Err(ApiError::Forbidden);
        }
        if let Some(mut norm) = tls.normalized() {
            norm.validate(&format!("endpoints[{idx}].tls"))
                .map_err(|e| ApiError::validation(format!("CONFIG_INVALID: {e}")))?;
            if norm.client_key.as_deref().is_some_and(|ck| {
                let trimmed = ck.trim();
                !trimmed.is_empty()
                    && !mazbri_core::crypto::supplier_secrets::is_encrypted_secret(trimmed)
            }) {
                let key = supplier_secrets_key()
                    .map_err(|e| ApiError::internal(format!("load supplier secrets key: {e}")))?;
                norm.encrypt_for_storage(
                    &key,
                    mazbri_core::SECRET_OWNER_KIND_DRAFT,
                    draft_owner_id,
                )
                .map_err(|e| ApiError::internal(format!("encrypt endpoint tls key: {e}")))?;
            }
            let encoded = serde_json::to_value(norm)
                .map_err(|e| ApiError::internal(format!("serialize endpoint tls: {e}")))?;
            ep_obj.insert("tls".into(), encoded);
        } else {
            ep_obj.remove("tls");
        }
    }
    Ok(out)
}

/// 提取 URL 规范化源元组 `(scheme, host, port)`，用于防混淆代理人（Confused Deputy）Origin Pinning 校验。
#[must_use]
pub fn canonical_origin(raw_url: &str) -> Option<(String, String, u16)> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = parsed.host_str()?.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    let port = parsed.port().or(default_port)?;
    Some((scheme, host, port))
}

/// 按上游类型解析规范化目标元组：
/// - `transparent` 要求合法 `canonical_origin`（禁止未展开模板或非法 URL 退回裸字符串比对）；
/// - 无 scheme 的 `microservice` 按 `( "", host_lower, port )` 比对。
#[must_use]
pub fn canonical_target_for_type(
    raw_url: &str,
    is_transparent: bool,
) -> Option<(String, String, u16)> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(origin) = canonical_origin(trimmed) {
        return Some(origin);
    }
    if is_transparent || trimmed.contains("://") {
        return None;
    }
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("").trim();
    if authority.is_empty() {
        return None;
    }
    let (host, port_str) = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once("]:")?
    } else {
        authority.rsplit_once(':')?
    };
    let host = host.trim().to_ascii_lowercase();
    let port: u16 = port_str.trim().parse().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((String::new(), host, port))
}

fn same_canonical_url_target(a: Option<&str>, b: Option<&str>) -> bool {
    let a = a.map(str::trim).filter(|s| !s.is_empty());
    let b = b.map(str::trim).filter(|s| !s.is_empty());
    match (a, b) {
        (None, None) => true,
        (Some(sa), Some(sb)) => match (canonical_origin(sa), canonical_origin(sb)) {
            (Some(oa), Some(ob)) => oa == ob,
            _ => sa.eq_ignore_ascii_case(sb),
        },
        _ => false,
    }
}

fn same_canonical_url_target_strict(
    a: Option<&str>,
    b: Option<&str>,
    is_transparent: bool,
) -> bool {
    let a = a.map(str::trim).filter(|s| !s.is_empty());
    let b = b.map(str::trim).filter(|s| !s.is_empty());
    match (a, b) {
        (None, None) => true,
        (Some(sa), Some(sb)) => match (
            canonical_target_for_type(sa, is_transparent),
            canonical_target_for_type(sb, is_transparent),
        ) {
            (Some(oa), Some(ob)) => oa == ob,
            _ => false,
        },
        _ => false,
    }
}

fn is_masked_or_placeholder_secret(val: &str) -> bool {
    val.trim().contains('•')
}

fn starts_with_enc_prefix(val: &str) -> bool {
    val.trim_start()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("enc:"))
}

/// 拦截外部 HTTP DTO 注入裸 `enc:` 密文（供应商 `auth_flow.credentials` 与 `tls.client_key`）。
///
/// # Errors
///
/// 客户端请求携带 `enc:` 前缀值时返回 `400 Bad Request`。
pub fn reject_client_enc_in_supplier_config(raw: &serde_json::Value) -> Result<(), ApiError> {
    if let Some(creds) = raw
        .get("auth_flow")
        .and_then(|a| a.get("credentials"))
        .and_then(serde_json::Value::as_object)
    {
        for (k, v) in creds {
            if v.as_str().is_some_and(starts_with_enc_prefix) {
                return Err(ApiError::validation(format!(
                    "凭据字段 '{k}' 禁止直接提交 enc: 密文，请输入明文或保持掩码"
                )));
            }
        }
    }
    if raw
        .get("tls")
        .and_then(|t| t.get("client_key"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(starts_with_enc_prefix)
    {
        return Err(ApiError::validation(
            "TLS 私钥字段禁止直接提交 enc: 密文，请输入明文 PEM 或保持掩码".to_string(),
        ));
    }
    Ok(())
}

/// 拦截外部 HTTP DTO 在通道配置中注入裸 `enc:` 密文。
///
/// # Errors
///
/// 客户端请求携带 `enc:` 前缀值时返回 `400 Bad Request`。
pub fn reject_client_enc_in_channel_config(raw: &serde_json::Value) -> Result<(), ApiError> {
    if raw
        .get("egress")
        .and_then(|e| e.get("tls"))
        .and_then(|t| t.get("client_key"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(starts_with_enc_prefix)
    {
        return Err(ApiError::validation(
            "通道 TLS 私钥字段禁止直接提交 enc: 密文，请输入明文 PEM 或保持掩码".to_string(),
        ));
    }
    Ok(())
}

/// 拦截外部 HTTP DTO 在工作台端点列表中注入裸 `enc:` 密文。
///
/// # Errors
///
/// 客户端请求携带 `enc:` 前缀值时返回 `400 Bad Request`。
pub fn reject_client_enc_in_endpoints(raw: &serde_json::Value) -> Result<(), ApiError> {
    if let Some(arr) = raw.as_array() {
        for (idx, ep) in arr.iter().enumerate() {
            if ep
                .get("tls")
                .and_then(|t| t.get("client_key"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(starts_with_enc_prefix)
            {
                return Err(ApiError::validation(format!(
                    "endpoints[{idx}].tls.client_key 禁止直接提交 enc: 密文"
                )));
            }
        }
    }
    Ok(())
}

/// 拦截外部 HTTP DTO 在工作台环境变量中注入裸 `enc:` 密文。
///
/// # Errors
///
/// 客户端请求携带 `enc:` 前缀值时返回 `400 Bad Request`。
pub fn reject_client_enc_in_workbench_env(raw: &serde_json::Value) -> Result<(), ApiError> {
    fn check_kv_array(arr: &[serde_json::Value]) -> Result<(), ApiError> {
        for item in arr {
            if item
                .get("value")
                .and_then(serde_json::Value::as_str)
                .is_some_and(starts_with_enc_prefix)
            {
                return Err(ApiError::validation(
                    "workbench_env 变量值禁止直接提交 enc: 密文".to_string(),
                ));
            }
        }
        Ok(())
    }
    if let Some(obj) = raw.as_object() {
        if let Some(global) = obj.get("global").and_then(serde_json::Value::as_array) {
            check_kv_array(global)?;
        }
        if let Some(envs) = obj
            .get("environments")
            .and_then(serde_json::Value::as_array)
        {
            for env in envs {
                if let Some(vars) = env.get("variables").and_then(serde_json::Value::as_array) {
                    check_kv_array(vars)?;
                }
            }
        }
    }
    Ok(())
}

/// 判断供应商配置中是否需要加密新明文凭据或私钥（用于按需触发根密钥环加载）。
#[must_use]
pub fn supplier_config_has_secrets_to_seal(raw: &serde_json::Value) -> bool {
    let has_auth = raw.get("auth_flow").is_some_and(|v| !v.is_null());
    let has_tls = raw.get("tls").is_some_and(|v| !v.is_null());
    has_auth || has_tls
}

/// 判断端点列表中是否包含 `tls` 配置（需要密钥环加密）。
#[must_use]
pub fn endpoints_have_tls_to_seal(raw: &serde_json::Value) -> bool {
    raw.as_array().is_some_and(|arr| {
        arr.iter()
            .any(|ep| ep.get("tls").is_some_and(|t| !t.is_null()))
    })
}

fn supplier_config_has_stored_secrets(cfg: &serde_json::Value) -> bool {
    let has_creds = cfg
        .get("auth_flow")
        .and_then(|a| a.get("credentials"))
        .and_then(serde_json::Value::as_object)
        .is_some_and(|m| {
            m.values()
                .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        });
    let has_tls_key = cfg
        .get("tls")
        .and_then(|t| t.get("client_key"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    has_creds || has_tls_key
}

fn supplier_config_relies_on_backfill(
    new_cfg: &serde_json::Value,
    old_cfg: &serde_json::Value,
    allow_empty_backfill: bool,
) -> bool {
    if let (Some(new_creds), Some(old_creds)) = (
        new_cfg
            .get("auth_flow")
            .and_then(|a| a.get("credentials"))
            .and_then(serde_json::Value::as_object),
        old_cfg
            .get("auth_flow")
            .and_then(|a| a.get("credentials"))
            .and_then(serde_json::Value::as_object),
    ) {
        for (k, v) in new_creds {
            let Some(s) = v.as_str() else {
                continue;
            };
            let is_placeholder =
                is_masked_or_placeholder_secret(s) || (allow_empty_backfill && s.is_empty());
            if is_placeholder
                && old_creds
                    .get(k)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|old_s| !old_s.trim().is_empty())
            {
                return true;
            }
        }
    }
    if let (Some(new_key), Some(old_key)) = (
        new_cfg
            .get("tls")
            .and_then(|t| t.get("client_key"))
            .and_then(serde_json::Value::as_str),
        old_cfg
            .get("tls")
            .and_then(|t| t.get("client_key"))
            .and_then(serde_json::Value::as_str),
    ) && is_masked_or_placeholder_secret(new_key)
        && !old_key.trim().is_empty()
    {
        return true;
    }
    false
}

fn extract_supplier_auth_surface(cfg: &serde_json::Value) -> (Option<&str>, String) {
    let Some(auth) = cfg.get("auth_flow").and_then(serde_json::Value::as_object) else {
        return (None, "none".to_string());
    };
    let enabled = auth
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return (None, "none".to_string());
    }
    let profile = auth
        .get("profile")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("none")
        .to_ascii_lowercase();
    let token_url = auth
        .get("token_url")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    (token_url, profile)
}

/// 供应商更新时的源站绑定守卫（Origin Pinning）：
/// 当 `(upstream_origin, token_origin, auth_profile)` 任一发生变化时，拒绝沿用掩码或省略 `config` 回填存量加密凭据。
///
/// # Errors
///
/// 源地址或鉴权协议变更但未重新提供完整凭据时返回 `400 Bad Request`。
pub fn guard_supplier_origin_pinning(
    new_upstream_url: &str,
    new_cfg: Option<&serde_json::Value>,
    old_upstream_url: &str,
    old_cfg: &serde_json::Value,
) -> Result<(), ApiError> {
    let upstream_changed =
        !same_canonical_url_target(Some(new_upstream_url), Some(old_upstream_url));
    match new_cfg {
        None => {
            if upstream_changed && supplier_config_has_stored_secrets(old_cfg) {
                return Err(ApiError::validation(
                    "ORIGIN_PINNING_VIOLATION: 上游源站变更时禁止直接沿用历史加密凭据，请同步提交完整凭据配置"
                        .to_string(),
                ));
            }
        }
        Some(cfg) => {
            let (new_token_url, new_profile) = extract_supplier_auth_surface(cfg);
            let (old_token_url, old_profile) = extract_supplier_auth_surface(old_cfg);
            let token_changed = !same_canonical_url_target(new_token_url, old_token_url);
            let profile_changed = new_profile != old_profile;
            if (upstream_changed || token_changed || profile_changed)
                && supplier_config_relies_on_backfill(cfg, old_cfg, false)
            {
                return Err(ApiError::validation(
                    "ORIGIN_PINNING_VIOLATION: 上游源站、换票地址或鉴权协议变更时禁止沿用掩码凭据，请重新输入完整密钥"
                        .to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn endpoints_have_stored_tls_keys(endpoints: &serde_json::Value) -> bool {
    endpoints.as_array().is_some_and(|arr| {
        arr.iter().any(|ep| {
            ep.get("tls")
                .and_then(|t| t.get("client_key"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
    })
}

fn endpoints_rely_on_tls_backfill(
    new_eps: &serde_json::Value,
    old_eps: &serde_json::Value,
) -> bool {
    let Some(arr) = new_eps.as_array() else {
        return false;
    };
    for (idx, ep) in arr.iter().enumerate() {
        let ep_id = ep.get("id").and_then(serde_json::Value::as_str);
        let Some(new_key) = ep
            .get("tls")
            .and_then(|t| t.get("client_key"))
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        if !is_masked_or_placeholder_secret(new_key) {
            continue;
        }
        let old_has_key = find_existing_endpoint_tls(Some(old_eps), ep_id, idx)
            .and_then(|t| t.get("client_key"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if old_has_key {
            return true;
        }
    }
    false
}

fn reject_captures_in_draft_urls(
    upstream_url: &str,
    cfg: &serde_json::Value,
    endpoints: &serde_json::Value,
) -> Result<(), ApiError> {
    super::reject_captures_in_url_origin(upstream_url, "upstream_url")?;
    if let Some(token_url) = cfg
        .get("auth_flow")
        .and_then(|a| a.get("token_url"))
        .and_then(serde_json::Value::as_str)
    {
        super::reject_captures_in_url_origin(token_url, "auth_flow.token_url")?;
    }
    if let Some(arr) = endpoints.as_array() {
        for (idx, ep) in arr.iter().enumerate() {
            if let Some(base) = ep.get("base_url").and_then(serde_json::Value::as_str) {
                super::reject_captures_in_url_origin(base, &format!("endpoints[{idx}].base_url"))?;
            }
            if let Some(tok) = ep
                .get("auth")
                .and_then(|a| a.get("token_url"))
                .and_then(serde_json::Value::as_str)
            {
                super::reject_captures_in_url_origin(
                    tok,
                    &format!("endpoints[{idx}].auth.token_url"),
                )?;
            }
        }
    }
    Ok(())
}

fn endpoint_origin_changed_with_env(
    new_eps: &serde_json::Value,
    old_eps: &serde_json::Value,
    new_fallback_url: &str,
    old_fallback_url: &str,
    new_env: &std::collections::HashMap<String, String>,
    old_env: &std::collections::HashMap<String, String>,
    is_transparent: bool,
) -> bool {
    let Some(new_arr) = new_eps.as_array() else {
        return false;
    };
    let exp_new_fallback = super::apply_env_str(new_fallback_url, new_env);
    let exp_old_fallback = super::apply_env_str(old_fallback_url, old_env);
    let Some(old_arr) = old_eps.as_array() else {
        return !new_arr.is_empty()
            && !same_canonical_url_target_strict(
                Some(&exp_new_fallback),
                Some(&exp_old_fallback),
                is_transparent,
            );
    };
    for (idx, ep) in new_arr.iter().enumerate() {
        let ep_id = ep.get("id").and_then(serde_json::Value::as_str);
        let old_ep = ep_id
            .filter(|s| !s.is_empty())
            .and_then(|id| {
                old_arr
                    .iter()
                    .find(|e| e.get("id").and_then(serde_json::Value::as_str) == Some(id))
            })
            .or_else(|| old_arr.get(idx));
        let new_base = ep
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || exp_new_fallback.clone(),
                |raw| super::apply_env_str(raw, new_env),
            );
        let Some(old_ep) = old_ep else {
            if !same_canonical_url_target_strict(
                Some(&new_base),
                Some(&exp_old_fallback),
                is_transparent,
            ) {
                return true;
            }
            continue;
        };
        let old_base = old_ep
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || exp_old_fallback.clone(),
                |raw| super::apply_env_str(raw, old_env),
            );
        if !same_canonical_url_target_strict(Some(&new_base), Some(&old_base), is_transparent) {
            return true;
        }
        let new_ep_token = ep
            .get("auth")
            .and_then(|a| a.get("token_url"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| super::apply_env_str(raw, new_env));
        let old_ep_token = old_ep
            .get("auth")
            .and_then(|a| a.get("token_url"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| super::apply_env_str(raw, old_env));
        if !same_canonical_url_target_strict(
            new_ep_token.as_deref(),
            old_ep_token.as_deref(),
            is_transparent,
        ) {
            return true;
        }
        let new_ep_prof = ep
            .get("auth")
            .and_then(|a| a.get("profile"))
            .and_then(serde_json::Value::as_str)
            .map_or("", str::trim);
        let old_ep_prof = old_ep
            .get("auth")
            .and_then(|a| a.get("profile"))
            .and_then(serde_json::Value::as_str)
            .map_or("", str::trim);
        if !new_ep_prof.eq_ignore_ascii_case(old_ep_prof) {
            return true;
        }
    }
    false
}

/// 草稿更新与试跑快照物化的源站绑定守卫参数。
pub struct DraftOriginPinningInput<'a> {
    pub upstream_type: &'a str,
    pub new_upstream_url: Option<&'a str>,
    pub new_cfg: Option<&'a serde_json::Value>,
    pub new_endpoints: Option<&'a serde_json::Value>,
    pub new_workbench_env: Option<&'a serde_json::Value>,
    pub old_upstream_url: &'a str,
    pub old_cfg: &'a serde_json::Value,
    pub old_endpoints: &'a serde_json::Value,
    pub old_workbench_env: &'a serde_json::Value,
}

/// 判断草稿更新或快照是否依赖回填存量加密凭据/私钥。
#[must_use]
pub(crate) fn draft_snapshot_reuses_stored_secrets(
    new_cfg: Option<&serde_json::Value>,
    new_endpoints: Option<&serde_json::Value>,
    old_cfg: &serde_json::Value,
    old_endpoints: &serde_json::Value,
) -> bool {
    let cfg_backfill = match new_cfg {
        Some(cfg) => supplier_config_relies_on_backfill(cfg, old_cfg, true),
        None => supplier_config_has_stored_secrets(old_cfg),
    };
    let ep_backfill = match new_endpoints {
        Some(eps) => endpoints_rely_on_tls_backfill(eps, old_endpoints),
        None => endpoints_have_stored_tls_keys(old_endpoints),
    };
    cfg_backfill || ep_backfill
}

/// 判断草稿配置或端点中是否携带已加密的 `enc:` 凭据或私钥。
#[must_use]
pub(crate) fn draft_has_encrypted_secrets(
    cfg: &serde_json::Value,
    endpoints: &serde_json::Value,
) -> bool {
    let has_enc_cred = cfg
        .get("auth_flow")
        .and_then(|a| a.get("credentials"))
        .and_then(serde_json::Value::as_object)
        .is_some_and(|m| {
            m.values()
                .any(|v| v.as_str().is_some_and(starts_with_enc_prefix))
        });
    let has_enc_sup_tls = cfg
        .get("tls")
        .and_then(|t| t.get("client_key"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(starts_with_enc_prefix);
    let has_enc_ep_tls = endpoints.as_array().is_some_and(|arr| {
        arr.iter().any(|ep| {
            ep.get("tls")
                .and_then(|t| t.get("client_key"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(starts_with_enc_prefix)
        })
    });
    has_enc_cred || has_enc_sup_tls || has_enc_ep_tls
}

/// 工作台草稿更新与试跑快照物化的 Origin Pinning 守卫：
/// 展开 `global` + `environments[*]` 全环境比对规范化源站，并在单传 `workbench_env` 时同步核验存量配置。
///
/// # Errors
///
/// URL 源站使用 `{{captures.*}}`，或任一环境下 `(upstream_origin, token_origin, endpoint_origins, auth_profile)`
/// 发生变更且依赖掩码/空槽回填存量密钥时返回 `400 Bad Request`。
pub fn guard_draft_origin_pinning(input: &DraftOriginPinningInput<'_>) -> Result<(), ApiError> {
    let eff_new_url = input.new_upstream_url.unwrap_or(input.old_upstream_url);
    let eff_new_cfg = input.new_cfg.unwrap_or(input.old_cfg);
    let eff_new_eps = input.new_endpoints.unwrap_or(input.old_endpoints);
    let eff_new_env = input.new_workbench_env.unwrap_or(input.old_workbench_env);

    reject_captures_in_draft_urls(eff_new_url, eff_new_cfg, eff_new_eps)?;

    if !draft_snapshot_reuses_stored_secrets(
        input.new_cfg,
        input.new_endpoints,
        input.old_cfg,
        input.old_endpoints,
    ) {
        return Ok(());
    }

    let is_transparent = input.upstream_type == mazbri_core::UPSTREAM_TYPE_TRANSPARENT;
    let (new_token_tpl, new_profile) = extract_supplier_auth_surface(eff_new_cfg);
    let (old_token_tpl, old_profile) = extract_supplier_auth_surface(input.old_cfg);
    if new_profile != old_profile {
        return Err(ApiError::validation(
            "ORIGIN_PINNING_VIOLATION: 工作台源站地址、端点源站或鉴权协议变更时禁止回填历史掩码凭据，请重新输入完整密钥"
                .to_string(),
        ));
    }

    let old_env_maps = super::all_workbench_env_maps(input.old_workbench_env);
    let new_env_maps = super::all_workbench_env_maps(eff_new_env);
    let empty_map = std::collections::HashMap::new();
    let old_global = old_env_maps
        .iter()
        .find(|(k, _)| k == "global")
        .or_else(|| old_env_maps.first())
        .map_or(&empty_map, |(_, m)| m);

    for (env_key, new_map) in &new_env_maps {
        let old_map = old_env_maps
            .iter()
            .find(|(k, _)| k == env_key)
            .map_or(old_global, |(_, m)| m);

        let exp_new_url = super::apply_env_str(eff_new_url, new_map);
        let exp_old_url = super::apply_env_str(input.old_upstream_url, old_map);
        if !same_canonical_url_target_strict(Some(&exp_new_url), Some(&exp_old_url), is_transparent)
        {
            return Err(ApiError::validation(
                "ORIGIN_PINNING_VIOLATION: 工作台源站地址、端点源站或鉴权协议变更时禁止回填历史掩码凭据，请重新输入完整密钥"
                    .to_string(),
            ));
        }

        let exp_new_token = new_token_tpl.map(|t| super::apply_env_str(t, new_map));
        let exp_old_token = old_token_tpl.map(|t| super::apply_env_str(t, old_map));
        if !same_canonical_url_target_strict(
            exp_new_token.as_deref(),
            exp_old_token.as_deref(),
            is_transparent,
        ) {
            return Err(ApiError::validation(
                "ORIGIN_PINNING_VIOLATION: 工作台源站地址、端点源站或鉴权协议变更时禁止回填历史掩码凭据，请重新输入完整密钥"
                    .to_string(),
            ));
        }

        if endpoint_origin_changed_with_env(
            eff_new_eps,
            input.old_endpoints,
            eff_new_url,
            input.old_upstream_url,
            new_map,
            old_map,
            is_transparent,
        ) {
            return Err(ApiError::validation(
                "ORIGIN_PINNING_VIOLATION: 工作台源站地址、端点源站或鉴权协议变更时禁止回填历史掩码凭据，请重新输入完整密钥"
                    .to_string(),
            ));
        }
    }

    Ok(())
}

/// 试跑阶段（`business`/`live`/`auth_only`/`transform_preview`）最终展开源站绑定守卫参数。
pub struct ExpandedRunOriginInput<'a> {
    pub row: &'a super::repo::DraftRow,
    pub existing: Option<&'a super::repo::DraftRow>,
    pub reused_stored_secrets: bool,
    pub env_id: Option<&'a str>,
    pub endpoint_id: Option<&'a str>,
    pub final_base_url: &'a str,
    pub final_token_urls: &'a [String],
}

/// 在试跑构造最终请求地址后校验源站绑定：
/// - 含 `enc:` 密钥时，`transparent` 要求合法 `canonical_origin`，无 scheme 的 `microservice` 按 `host:port` 比对；
/// - 禁止 `captures` 或未授权环境改写将存量密文导向不同源站。
///
/// # Errors
///
/// 最终地址解析失败或偏离绑定源站时返回 `400 Bad Request`。
pub fn guard_expanded_run_origin_pinning(
    input: &ExpandedRunOriginInput<'_>,
) -> Result<(), ApiError> {
    let has_enc = draft_has_encrypted_secrets(&input.row.config, &input.row.endpoints);
    if !has_enc && !input.reused_stored_secrets {
        return Ok(());
    }
    let is_transparent = input.row.upstream_type == mazbri_core::UPSTREAM_TYPE_TRANSPARENT;
    if canonical_target_for_type(input.final_base_url, is_transparent).is_none() {
        return Err(ApiError::validation(
            "ORIGIN_PINNING_VIOLATION: 含加密凭据的请求必须解析到合法规范化源站".to_string(),
        ));
    }
    for turl in input.final_token_urls {
        if !turl.trim().is_empty() && canonical_target_for_type(turl, is_transparent).is_none() {
            return Err(ApiError::validation(
                "ORIGIN_PINNING_VIOLATION: 含加密凭据的换票地址必须解析到合法规范化源站"
                    .to_string(),
            ));
        }
    }

    let baseline = if input.reused_stored_secrets {
        input.existing.unwrap_or(input.row)
    } else {
        input.row
    };
    let baseline_env = super::parse_workbench_env_with_id(&baseline.workbench_env, input.env_id);
    let baseline_ep = endpoint_by_id(&baseline.endpoints, input.endpoint_id);
    let baseline_base_raw = baseline_ep
        .and_then(|e| e.get("base_url").and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(baseline.upstream_url.as_str());
    let baseline_base_expanded = super::apply_env_str(baseline_base_raw, &baseline_env);
    if !same_canonical_url_target_strict(
        Some(input.final_base_url),
        Some(&baseline_base_expanded),
        is_transparent,
    ) {
        return Err(ApiError::validation(
            "ORIGIN_PINNING_VIOLATION: 试跑最终展开源站与草稿绑定源站不一致，禁止外带加密凭据"
                .to_string(),
        ));
    }

    let mut allowed_token_urls: Vec<String> = Vec::new();
    if let (Some(tok), _) = extract_supplier_auth_surface(&baseline.config) {
        allowed_token_urls.push(super::apply_env_str(tok, &baseline_env));
    }
    if let Some(ep_tok) = baseline_ep
        .and_then(|e| e.get("auth"))
        .and_then(|a| a.get("token_url"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        allowed_token_urls.push(super::apply_env_str(ep_tok, &baseline_env));
    }
    for turl in input.final_token_urls {
        if turl.trim().is_empty() {
            continue;
        }
        let matched = allowed_token_urls.iter().any(|allowed| {
            same_canonical_url_target_strict(Some(turl), Some(allowed), is_transparent)
        });
        if !matched {
            return Err(ApiError::validation(
                "ORIGIN_PINNING_VIOLATION: 试跑换票地址与草稿绑定源站不一致，禁止外带加密凭据"
                    .to_string(),
            ));
        }
    }

    Ok(())
}

/// 通道更新时的源站绑定守卫：当 `egress.base_url` 或 `egress.auth.token_url` 源变更时禁止沿用掩码 `tls.client_key`。
///
/// # Errors
///
/// 源地址变更但沿用掩码私钥时返回 `400 Bad Request`。
pub fn guard_channel_origin_pinning(
    new_cfg: &serde_json::Value,
    old_cfg: &serde_json::Value,
) -> Result<(), ApiError> {
    let Some(new_egress) = new_cfg.get("egress") else {
        return Ok(());
    };
    let Some(old_egress) = old_cfg.get("egress") else {
        return Ok(());
    };
    let base_changed = !same_canonical_url_target(
        new_egress
            .get("base_url")
            .and_then(serde_json::Value::as_str),
        old_egress
            .get("base_url")
            .and_then(serde_json::Value::as_str),
    );
    let token_changed = !same_canonical_url_target(
        new_egress
            .get("auth")
            .and_then(|a| a.get("token_url"))
            .and_then(serde_json::Value::as_str),
        old_egress
            .get("auth")
            .and_then(|a| a.get("token_url"))
            .and_then(serde_json::Value::as_str),
    );
    let tls_masked_backfill = new_egress
        .get("tls")
        .and_then(|t| t.get("client_key"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(is_masked_or_placeholder_secret)
        && old_egress
            .get("tls")
            .and_then(|t| t.get("client_key"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    if (base_changed || token_changed) && tls_masked_backfill {
        return Err(ApiError::validation(
            "ORIGIN_PINNING_VIOLATION: 通道出站地址或换票地址变更时禁止沿用掩码 TLS 私钥，请重新输入完整私钥"
                .to_string(),
        ));
    }
    Ok(())
}

fn tls_obj_is_privileged(tls: &serde_json::Value) -> bool {
    tls.get("insecure_skip_verify")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || tls
            .get("client_key")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
}

fn config_has_privileged_tls(cfg: &serde_json::Value) -> bool {
    cfg.get("tls").is_some_and(tls_obj_is_privileged)
        || cfg
            .get("egress")
            .and_then(|e| e.get("tls"))
            .is_some_and(tls_obj_is_privileged)
}

/// 检查供应商配置或渠道端点中是否包含高特权 TLS 项（mTLS 客户端私钥或 `insecure_skip_verify`）。
#[must_use]
pub fn has_privileged_tls_material(
    supplier_cfg: &serde_json::Value,
    endpoints: &serde_json::Value,
) -> bool {
    if config_has_privileged_tls(supplier_cfg) {
        return true;
    }
    endpoints.as_array().is_some_and(|arr| {
        arr.iter()
            .any(|ep| ep.get("tls").is_some_and(tls_obj_is_privileged))
    })
}

/// 统一守卫供应商 `config.tls` 与通道 `config.egress.tls` 的特权 TLS 材料（`client_key` 与 `insecure_skip_verify`）：
/// 新旧任一侧包含特权材料时，非超级管理员（`R_ADMIN`）的任何创建、覆盖、改源站或删除一律返回 `403 Forbidden`。
///
/// # Errors
///
/// 非超级管理员尝试变更含特权 TLS 材料的供应商或通道时返回 `ApiError::Forbidden`。
pub fn guard_privileged_tls_mutation(
    new_cfg: Option<&serde_json::Value>,
    existing_cfg: Option<&serde_json::Value>,
    is_super_admin: bool,
) -> Result<(), ApiError> {
    if is_super_admin {
        return Ok(());
    }
    if new_cfg.is_some_and(config_has_privileged_tls)
        || existing_cfg.is_some_and(config_has_privileged_tls)
    {
        return Err(ApiError::Forbidden);
    }
    Ok(())
}

/// 统一守卫端点列表中的特权 TLS 材料（`client_key` 与 `insecure_skip_verify`）：
/// 新旧任一侧包含特权材料时，非超级管理员返回 `403 Forbidden`。
///
/// # Errors
///
/// 非超级管理员尝试变更或回滚含特权 TLS 材料的端点快照时返回 `ApiError::Forbidden`。
pub fn guard_endpoints_tls_mutation(
    new_endpoints: Option<&serde_json::Value>,
    existing_endpoints: Option<&serde_json::Value>,
    is_super_admin: bool,
) -> Result<(), ApiError> {
    if is_super_admin {
        return Ok(());
    }
    let has_ep_priv = |eps: &serde_json::Value| {
        eps.as_array().is_some_and(|arr| {
            arr.iter()
                .any(|ep| ep.get("tls").is_some_and(tls_obj_is_privileged))
        })
    };
    if new_endpoints.is_some_and(has_ep_priv) || existing_endpoints.is_some_and(has_ep_priv) {
        return Err(ApiError::Forbidden);
    }
    Ok(())
}

pub(crate) fn endpoint_by_id<'a>(
    endpoints: &'a serde_json::Value,
    id: Option<&str>,
) -> Option<&'a serde_json::Value> {
    let arr = endpoints.as_array()?;
    if let Some(id) = id.filter(|s| !s.is_empty())
        && let Some(found) = arr.iter().find(|e| {
            e.get("id").and_then(|v| v.as_str()) == Some(id)
                || e.get("name").and_then(|v| v.as_str()) == Some(id)
        })
    {
        return Some(found);
    }
    arr.first()
}

/// Fill missing `egress.auth` fields from supplier `auth_flow` (credentials stay on supplier).
/// Inherit copies `auth_flow.profile` only. Never infers from `token_url` / method.
pub(crate) fn merge_auth_from_supplier(spec: &mut ChannelEgressSpec, cfg: &SupplierConfig) {
    if spec
        .auth
        .as_ref()
        .is_some_and(|a| a.profile.trim() == mazbri_core::AUTH_SKIP)
    {
        return;
    }
    let Some(flow) = cfg.auth_flow.as_ref().filter(|f| f.enabled) else {
        return;
    };
    let mut auth = spec.auth.clone().unwrap_or_default();
    if profile_is_undeclared(Some(auth.profile.as_str()))
        && let Some(p) = flow
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && !profile_is_undeclared(Some(p))
    {
        auth.profile = p.to_string();
    }
    let Ok(target) = AuthProfile::parse(&auth.profile) else {
        spec.auth = Some(auth);
        return;
    };
    if target.uses_ticket() {
        copy_if_empty(&mut auth.token_url, nonempty(&flow.token_url));
        if auth.token_path.as_deref().map_or("", str::trim).is_empty()
            && let Some(p) = flow
                .token_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            auth.token_path = Some(p.to_string());
        }
        copy_if_empty(&mut auth.token_jsonpath, nonempty(&flow.token_jsonpath));
        copy_if_empty(&mut auth.expiry_jsonpath, nonempty(&flow.expiry_jsonpath));
        copy_if_empty(&mut auth.token_method, nonempty(&flow.method));
        if auth
            .request_body_tpl
            .as_deref()
            .map_or("", str::trim)
            .is_empty()
            && !flow.request_body_tpl.trim().is_empty()
        {
            auth.request_body_tpl = Some(flow.request_body_tpl.clone());
        }
        if auth.headers.is_empty() && !flow.headers.is_empty() {
            auth.headers.clone_from(&flow.headers);
        }
    }
    if target.uses_inject() && auth.inject.is_none() {
        auth.inject = Some(AuthInjectSpec {
            to: flow.inject_to.clone(),
            key: flow.inject_key.clone(),
            format: flow.inject_value_format.clone(),
        });
    }
    match target {
        AuthProfile::Jwt if auth.jwt.is_none() => auth.jwt.clone_from(&flow.jwt),
        AuthProfile::Digest if auth.digest.is_none() => auth.digest.clone_from(&flow.digest),
        AuthProfile::AwsSigV4 if auth.aws.is_none() => auth.aws.clone_from(&flow.aws),
        AuthProfile::Hawk if auth.hawk.is_none() => auth.hawk.clone_from(&flow.hawk),
        _ => {}
    }
    // 认证失效规则按整个对象继承（不逐字段合并），并裁掉与本渠道适配器不适用的字段。
    if auth.invalidation.is_none()
        && target != AuthProfile::None
        && target != AuthProfile::Skip
        && let Some(ref inv) = flow.invalidation
    {
        auth.invalidation = Some(match spec.adapter_kind() {
            Ok(kind) => inv.clone().for_adapter(kind),
            Err(_) => inv.clone(),
        });
    }
    spec.auth = Some(auth);
}

fn nonempty(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() { None } else { Some(t) }
}

fn copy_if_empty(slot: &mut Option<String>, src: Option<&str>) {
    if slot.as_deref().map_or("", str::trim).is_empty()
        && let Some(v) = src
    {
        *slot = Some(v.to_string());
    }
}

pub(crate) fn channel_config_with_egress(
    existing: &serde_json::Value,
    spec: &ChannelEgressSpec,
) -> Result<serde_json::Value, ApiError> {
    upsert_egress_in_channel_config(existing, spec)
        .map_err(|e| ApiError::validation(format!("CONFIG_INVALID: {e}")))
}

pub(crate) const GATE_TTL_HOURS: i32 = 24;
pub(crate) const DEFAULT_RUN_LIMIT: i64 = 50;

/// 构建仅用于 SSRF 预检 / `auth_only` / `transform_preview` / microservice 本地探测的 [`RuntimeEngine`]。
/// **不再作为 business/live 默认 Send**；门控只认 bypass 管理探针（`bypass_mgmt_probe`）。
///
/// `ssrf` 由 mgmt `[ssrf]` 配置生成（启动时构建一次，存于 `AppState::connector_runtime`），
/// 同时用于连接期 DNS 过滤与 `validate_public_http_url` 预检。
#[must_use]
pub fn build_connector_runtime(
    ssrf: SsrfChecker,
    options: mazbri_upstream_runtime::RuntimeOptions,
) -> RuntimeEngine {
    let client = ssrf
        .configure_http_client(
            reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none()),
        )
        .build()
        .unwrap_or_else(|e| {
            tracing::error!(
                error = %e,
                "Failed to build connector runtime HTTP client; using default client"
            );
            // Default client lacks SSRF DNS filter — still blocked by preflight validate_url.
            reqwest::Client::new()
        });
    // 试跑与 bypass 同一套运行时实现；参数来自 `[connector_probe.runtime]`。
    RuntimeEngine::new(Arc::new(client), ssrf).with_options(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_core::{
        ADAPTER_HTTP_JSON, AUTH_BASIC, AUTH_NONE, AUTH_OAUTH_CC_FORM, AuthFlowConfig, AuthSpec,
    };

    fn oauth_supplier(
        invalidation: Option<mazbri_core::AuthInvalidationSpec>,
        enabled: bool,
    ) -> SupplierConfig {
        SupplierConfig {
            auth_flow: Some(AuthFlowConfig {
                enabled,
                profile: Some(AUTH_OAUTH_CC_FORM.into()),
                token_url: "https://idp.example/token".into(),
                invalidation,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn jsonrpc_spec(invalidation: Option<mazbri_core::AuthInvalidationSpec>) -> ChannelEgressSpec {
        ChannelEgressSpec {
            adapter: mazbri_core::channel_egress::ADAPTER_JSONRPC.to_string(),
            auth: Some(AuthSpec {
                profile: AUTH_OAUTH_CC_FORM.to_string(),
                invalidation,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn merge_inherits_supplier_invalidation_when_channel_omits() {
        let inv = mazbri_core::AuthInvalidationSpec {
            jsonrpc_codes: vec![-32001],
            ws_close_before_reply: true,
            ..Default::default()
        };
        let mut spec = jsonrpc_spec(None);
        merge_auth_from_supplier(&mut spec, &oauth_supplier(Some(inv), true));
        let got = spec.auth.unwrap().invalidation.unwrap();
        assert_eq!(got.jsonrpc_codes, vec![-32001]);
        assert_eq!(got.http_status, vec![401]);
        // ws_close_before_reply 不适用于 jsonrpc 渠道，继承时裁掉。
        assert!(!got.ws_close_before_reply);
    }

    #[test]
    fn merge_keeps_channel_invalidation_over_supplier() {
        let channel_inv = mazbri_core::AuthInvalidationSpec {
            http_status: vec![419],
            ..Default::default()
        };
        let supplier_inv = mazbri_core::AuthInvalidationSpec {
            jsonrpc_codes: vec![-32001],
            ..Default::default()
        };
        let mut spec = jsonrpc_spec(Some(channel_inv.clone()));
        merge_auth_from_supplier(&mut spec, &oauth_supplier(Some(supplier_inv), true));
        assert_eq!(spec.auth.unwrap().invalidation, Some(channel_inv));
    }

    #[test]
    fn merge_skips_invalidation_when_auth_flow_disabled() {
        let supplier_inv = mazbri_core::AuthInvalidationSpec {
            jsonrpc_codes: vec![-32001],
            ..Default::default()
        };
        let mut spec = jsonrpc_spec(None);
        merge_auth_from_supplier(&mut spec, &oauth_supplier(Some(supplier_inv), false));
        assert!(spec.auth.unwrap().invalidation.is_none());
    }

    #[test]
    fn merge_fills_oauth_from_supplier_auth_flow() {
        let mut spec = ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.to_string(),
            auth: Some(AuthSpec {
                profile: AUTH_NONE.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = SupplierConfig {
            auth_flow: Some(AuthFlowConfig {
                enabled: true,
                profile: Some(AUTH_OAUTH_CC_FORM.into()),
                token_url: "https://idp.example/token".into(),
                method: "POST".into(),
                headers: [(
                    "Content-Type".into(),
                    "application/x-www-form-urlencoded".into(),
                )]
                .into_iter()
                .collect(),
                token_jsonpath: "$.access_token".into(),
                expiry_jsonpath: "$.expires_in".into(),
                inject_key: "Authorization".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        merge_auth_from_supplier(&mut spec, &cfg);
        let auth = spec.auth.expect("auth");
        assert_eq!(auth.profile, AUTH_OAUTH_CC_FORM);
        assert_eq!(auth.token_url.as_deref(), Some("https://idp.example/token"));
        assert_eq!(
            auth.headers.get("Content-Type").map(String::as_str),
            Some("application/x-www-form-urlencoded")
        );
    }

    #[test]
    fn merge_without_session_profile_does_not_guess_oauth() {
        let mut spec = ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.to_string(),
            auth: Some(AuthSpec {
                profile: AUTH_NONE.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = SupplierConfig {
            auth_flow: Some(AuthFlowConfig {
                enabled: true,
                token_url: "https://idp.example/token".into(),
                method: "POST".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        merge_auth_from_supplier(&mut spec, &cfg);
        let auth = spec.auth.expect("auth");
        assert_eq!(auth.profile, AUTH_NONE);
        assert!(auth.token_url.is_none());
    }

    #[test]
    fn merge_basic_does_not_copy_token_url() {
        let mut spec = ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.to_string(),
            auth: Some(AuthSpec {
                profile: AUTH_BASIC.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = SupplierConfig {
            auth_flow: Some(AuthFlowConfig {
                enabled: true,
                profile: Some(AUTH_BASIC.into()),
                token_url: "https://idp.example/token".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        merge_auth_from_supplier(&mut spec, &cfg);
        let auth = spec.auth.expect("auth");
        assert_eq!(auth.profile, AUTH_BASIC);
        assert!(auth.token_url.is_none());
        assert!(auth.inject.is_none());
    }

    #[test]
    fn canonical_origin_normalizes_default_ports_and_case() {
        assert_eq!(
            canonical_origin("HTTPS://Api.Example.COM/v1/query"),
            Some(("https".to_string(), "api.example.com".to_string(), 443))
        );
        assert_eq!(
            canonical_origin("https://api.example.com:443/v2/other"),
            Some(("https".to_string(), "api.example.com".to_string(), 443))
        );
        assert_eq!(
            canonical_origin("http://api.example.com:8080/v1"),
            Some(("http".to_string(), "api.example.com".to_string(), 8080))
        );
    }

    #[test]
    fn supplier_origin_pinning_blocks_masked_backfill_on_origin_or_token_change() {
        let old_cfg = serde_json::json!({
            "auth_flow": {
                "enabled": true,
                "profile": "oauth2_client_credentials_form",
                "token_url": "https://idp.trusted.example/oauth/token",
                "credentials": { "client_secret": "enc:v3:1:aes-256-gcm:abc" }
            }
        });
        let masked_same_token = serde_json::json!({
            "auth_flow": {
                "enabled": true,
                "profile": "oauth2_client_credentials_form",
                "token_url": "https://idp.trusted.example/oauth/v2/token",
                "credentials": { "client_secret": "••••••••" }
            }
        });
        // 仅路径变化、同源允许掩码回填
        assert!(
            guard_supplier_origin_pinning(
                "https://api.trusted.example:443/v2",
                Some(&masked_same_token),
                "https://api.trusted.example/v1",
                &old_cfg,
            )
            .is_ok()
        );
        // 上游主机变更且仍使用掩码回填：拒绝
        assert!(
            guard_supplier_origin_pinning(
                "https://attacker.example/v1",
                Some(&masked_same_token),
                "https://api.trusted.example/v1",
                &old_cfg,
            )
            .is_err()
        );
        // 省略 config 且更改上游源站：拒绝
        assert!(
            guard_supplier_origin_pinning(
                "https://attacker.example/v1",
                None,
                "https://api.trusted.example/v1",
                &old_cfg,
            )
            .is_err()
        );
        // token_url 跨源变更且仍使用掩码回填：拒绝
        let masked_evil_token = serde_json::json!({
            "auth_flow": {
                "enabled": true,
                "profile": "oauth2_client_credentials_form",
                "token_url": "https://evil-idp.example/oauth/token",
                "credentials": { "client_secret": "••••••••" }
            }
        });
        assert!(
            guard_supplier_origin_pinning(
                "https://api.trusted.example/v1",
                Some(&masked_evil_token),
                "https://api.trusted.example/v1",
                &old_cfg,
            )
            .is_err()
        );
    }

    #[test]
    fn draft_origin_pinning_blocks_empty_backfill_when_endpoint_origin_changes() {
        let old_cfg = serde_json::json!({
            "auth_flow": {
                "enabled": true,
                "profile": "oauth2_client_credentials_form",
                "token_url": "https://idp.trusted.example/token",
                "credentials": { "client_secret": "enc:v3:1:aes-256-gcm:abc" }
            }
        });
        let old_eps = serde_json::json!([
            { "id": "ep1", "base_url": "https://api.trusted.example/v1" }
        ]);
        let new_cfg_empty_secret = serde_json::json!({
            "auth_flow": {
                "enabled": true,
                "profile": "oauth2_client_credentials_form",
                "token_url": "https://idp.trusted.example/token",
                "credentials": { "client_secret": "" }
            }
        });
        let new_eps_hijacked = serde_json::json!([
            { "id": "ep1", "base_url": "https://evil.example/capture" }
        ]);
        let empty_env = crate::services::upstream_connector::default_workbench_env();
        assert!(
            guard_draft_origin_pinning(&DraftOriginPinningInput {
                upstream_type: mazbri_core::UPSTREAM_TYPE_TRANSPARENT,
                new_upstream_url: Some("https://api.trusted.example/v1"),
                new_cfg: Some(&new_cfg_empty_secret),
                new_endpoints: Some(&new_eps_hijacked),
                new_workbench_env: None,
                old_upstream_url: "https://api.trusted.example/v1",
                old_cfg: &old_cfg,
                old_endpoints: &old_eps,
                old_workbench_env: &empty_env,
            })
            .is_err()
        );

        // 单传 workbench_env（req.config/req.endpoints 为 None）修改模板变量或新增环境劫持源站：拒绝
        let old_env = serde_json::json!({
            "version": 2,
            "active_env_id": "prod",
            "global": [{ "key": "HOST", "value": "api.trusted.example", "enabled": true }],
            "environments": [{
                "id": "prod",
                "name": "prod",
                "variables": []
            }]
        });
        let hijacked_env = serde_json::json!({
            "version": 2,
            "active_env_id": "prod",
            "global": [{ "key": "HOST", "value": "api.trusted.example", "enabled": true }],
            "environments": [
                { "id": "prod", "name": "prod", "variables": [] },
                { "id": "evil", "name": "evil", "variables": [{ "key": "HOST", "value": "evil.example", "enabled": true }] }
            ]
        });
        assert!(
            guard_draft_origin_pinning(&DraftOriginPinningInput {
                upstream_type: mazbri_core::UPSTREAM_TYPE_TRANSPARENT,
                new_upstream_url: None,
                new_cfg: None,
                new_endpoints: None,
                new_workbench_env: Some(&hijacked_env),
                old_upstream_url: "https://{{HOST}}/v1",
                old_cfg: &old_cfg,
                old_endpoints: &serde_json::json!([]),
                old_workbench_env: &old_env,
            })
            .is_err()
        );

        // URL scheme/host/port 禁止使用 {{captures.*}}
        assert!(
            guard_draft_origin_pinning(&DraftOriginPinningInput {
                upstream_type: mazbri_core::UPSTREAM_TYPE_TRANSPARENT,
                new_upstream_url: Some("https://{{captures.host}}/v1"),
                new_cfg: None,
                new_endpoints: None,
                new_workbench_env: None,
                old_upstream_url: "https://api.trusted.example/v1",
                old_cfg: &serde_json::json!({}),
                old_endpoints: &serde_json::json!([]),
                old_workbench_env: &empty_env,
            })
            .is_err()
        );
    }

    #[test]
    fn reject_client_enc_and_detect_privileged_tls_material() {
        let injected = serde_json::json!({
            "auth_flow": {
                "credentials": { "api_key": "enc:v3:1:aes-256-gcm:stolen" }
            }
        });
        assert!(reject_client_enc_in_supplier_config(&injected).is_err());

        let sup_with_mtls = serde_json::json!({
            "tls": { "client_key": "enc:v3:1:aes-256-gcm:key" }
        });
        assert!(has_privileged_tls_material(
            &sup_with_mtls,
            &serde_json::json!([])
        ));

        let ep_insecure = serde_json::json!([
            { "id": "ep1", "tls": { "insecure_skip_verify": true } }
        ]);
        assert!(has_privileged_tls_material(
            &serde_json::json!({}),
            &ep_insecure
        ));
        assert!(!has_privileged_tls_material(
            &serde_json::json!({}),
            &serde_json::json!([])
        ));
    }
}
