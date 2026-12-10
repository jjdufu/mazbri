use crate::error::ApiError;
use crate::handlers::types::SystemSettingsUpdate;
use crate::repositories::admin as repo;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::info;
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_system_settings(db: &PgPool) -> Result<serde_json::Value, ApiError> {
    let mut settings = repo::get_system_settings(db)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to fetch settings: {e}")))?;

    let allowed_keys = [
        "site_name",
        "tenant_gateway_url",
        "enable_audit_log",
        "watermark_visible",
        "session_timeout",
        "token_rate_limit_qps",
        "token_rate_limit_burst",
    ];
    settings.retain(|key, _| allowed_keys.contains(&key.as_str()));
    settings
        .entry("watermark_visible".to_string())
        .or_insert(serde_json::Value::Bool(false));
    settings
        .entry("token_rate_limit_qps".to_string())
        .or_insert_with(|| serde_json::json!(0));
    settings
        .entry("token_rate_limit_burst".to_string())
        .or_insert_with(|| serde_json::json!(0));

    serde_json::to_value(settings)
        .map_err(|e| ApiError::internal(format!("Failed to serialize settings: {e}")))
}

/// 规范化租户网关 URL：允许空串清空回默认占位态；非空时去空白、去尾 `/`，强制 http(s)。
fn normalize_tenant_gateway_url(raw: &str) -> Result<String, ApiError> {
    let url = raw.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Ok(String::new());
    }
    if url.len() > 500 {
        return Err(ApiError::validation(
            "tenant_gateway_url 长度不得超过 500".to_string(),
        ));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(ApiError::validation(
            "tenant_gateway_url 必须以 http:// 或 https:// 开头".to_string(),
        ));
    }
    // 粗粒度 host 检查：禁止明显空白/控制字符
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ApiError::validation(
            "tenant_gateway_url 不能包含空白或控制字符".to_string(),
        ));
    }
    Ok(url)
}

fn collect_system_setting_entries(
    req: &SystemSettingsUpdate,
) -> Result<Vec<(&'static str, serde_json::Value, &'static str)>, ApiError> {
    let mut entries = Vec::new();
    if let Some(ref site_name) = req.site_name {
        entries.push(("site_name", serde_json::json!(site_name), "general"));
    }
    if let Some(ref tenant_gateway_url) = req.tenant_gateway_url {
        let normalized = normalize_tenant_gateway_url(tenant_gateway_url)?;
        entries.push((
            "tenant_gateway_url",
            serde_json::json!(normalized),
            "integration",
        ));
    }
    if let Some(enable_audit_log) = req.enable_audit_log {
        entries.push((
            "enable_audit_log",
            serde_json::json!(enable_audit_log),
            "general",
        ));
    }
    if let Some(watermark_visible) = req.watermark_visible {
        entries.push((
            "watermark_visible",
            serde_json::json!(watermark_visible),
            "security",
        ));
    }
    if let Some(session_timeout) = req.session_timeout {
        entries.push((
            "session_timeout",
            serde_json::json!(session_timeout),
            "security",
        ));
    }
    if let Some(qps) = req.token_rate_limit_qps {
        if qps > 1_000_000 {
            return Err(ApiError::validation(
                "token_rate_limit_qps 不得超过 1000000".to_string(),
            ));
        }
        entries.push(("token_rate_limit_qps", serde_json::json!(qps), "security"));
    }
    if let Some(burst) = req.token_rate_limit_burst {
        if burst > 1_000_000 {
            return Err(ApiError::validation(
                "token_rate_limit_burst 不得超过 1000000".to_string(),
            ));
        }
        entries.push((
            "token_rate_limit_burst",
            serde_json::json!(burst),
            "security",
        ));
    }
    Ok(entries)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_system_settings(
    db: Arc<PgPool>,
    req: &SystemSettingsUpdate,
) -> Result<serde_json::Value, ApiError> {
    info!("Updating system settings");
    let entries = collect_system_setting_entries(req)?;
    let mut tx = db
        .begin()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to begin transaction: {e}")))?;
    let mut errors = Vec::new();
    for (key, value, category) in &entries {
        if let Err(e) = repo::upsert_system_setting(&mut tx, key, value, category).await {
            errors.push(format!("{key}: {e}"));
        }
    }
    if !errors.is_empty() {
        let _ = tx.rollback().await;
        return Err(ApiError::internal(format!(
            "Failed to update some settings: {}",
            errors.join(", ")
        )));
    }
    if let Err(e) = tx.commit().await {
        return Err(ApiError::internal(format!(
            "Failed to commit transaction: {e}"
        )));
    }
    info!("System settings updated successfully");
    Ok(serde_json::json!({ "message" : "设置已更新" }))
}
