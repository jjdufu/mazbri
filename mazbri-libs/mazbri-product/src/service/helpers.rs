use super::{
    AuthorizationDetail, MAX_PRODUCT_ID_NUMBER, MIN_PRODUCT_ID_NUMBER, PgRow, Product,
    ProductWriteError, Result, Row, TenantProductConfig, TenantProductDetail,
};
use sqlx::types::Decimal;
use tracing::error;

pub(crate) fn next_product_id_from_max(
    max_product_id: Option<i64>,
) -> std::result::Result<String, ProductWriteError> {
    let next_product_id = max_product_id.unwrap_or(MIN_PRODUCT_ID_NUMBER - 1) + 1;
    if next_product_id > MAX_PRODUCT_ID_NUMBER {
        return Err(ProductWriteError::ExhaustedProductIdSpace);
    }
    Ok(next_product_id.to_string())
}

pub(crate) fn tenant_product_config_from_value(
    value: serde_json::Value,
) -> Result<TenantProductConfig> {
    let config: TenantProductConfig = serde_json::from_value(value).map_err(|err| {
        error!(error = %err, "Failed to parse tenant_products.custom_config JSON");
        anyhow::anyhow!("invalid tenant_products.custom_config JSON: {err}")
    })?;
    config.validate().map_err(|reason| {
        error!(reason = %reason, "Invalid tenant_products.custom_config fields");
        anyhow::anyhow!("invalid tenant_products.custom_config: {reason}")
    })?;
    Ok(config)
}

fn validate_unit_price_str(unit_price: &str) -> Result<()> {
    let trimmed = unit_price.trim();
    if trimmed.is_empty()
        || trimmed != unit_price
        || trimmed.starts_with('-')
        || trimmed.starts_with('+')
    {
        error!(unit_price = %unit_price, "Invalid tenant product unit_price format");
        return Err(anyhow::anyhow!(
            "invalid tenant product unit_price '{unit_price}'"
        ));
    }
    let parsed = Decimal::from_str_exact(trimmed).map_err(|err| {
        error!(unit_price = %unit_price, error = %err, "Failed to parse tenant product unit_price");
        anyhow::anyhow!("invalid tenant product unit_price '{unit_price}': {err}")
    })?;
    if parsed.is_sign_negative() {
        error!(unit_price = %unit_price, "Negative tenant product unit_price rejected");
        return Err(anyhow::anyhow!(
            "negative tenant product unit_price '{unit_price}'"
        ));
    }
    Ok(())
}

pub(crate) fn tenant_product_detail_from_row(row: &PgRow) -> Result<TenantProductDetail> {
    let config = tenant_product_config_from_value(row.try_get("custom_config")?)?;
    let unit_price: String = row.try_get("unit_price")?;
    validate_unit_price_str(&unit_price)?;
    Ok(TenantProductDetail {
        id: row.try_get("id")?,
        product_id: row.try_get("product_id")?,
        product_code: row.try_get("product_code")?,
        product_name: row.try_get("product_name")?,
        description: row.try_get("description")?,
        timeout_secs: row.try_get("timeout_secs")?,
        enabled: row.try_get("enabled")?,
        cb_pro_enabled: row.try_get("cb_pro_enabled")?,
        cb_failure_threshold: row.try_get("cb_failure_threshold")?,
        cb_success_threshold: row.try_get("cb_success_threshold")?,
        cb_cooldown_secs: row.try_get("cb_cooldown_secs")?,
        unit_price,
        currency: row.try_get("currency")?,
        cb_pro_fallback: row.try_get("cb_pro_fallback")?,
        // Filled by ProductService from cache DB `cache_configs` (not platform SQL).
        response_cache: crate::model::TenantResponseCache::default(),
        config,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub(crate) fn authorization_detail_from_row(row: &PgRow) -> Result<AuthorizationDetail> {
    let config = tenant_product_config_from_value(row.try_get("custom_config")?)?;
    let unit_price: String = row.try_get("unit_price")?;
    validate_unit_price_str(&unit_price)?;
    Ok(AuthorizationDetail {
        id: row.try_get("id")?,
        tenant_id: row.try_get("tenant_id")?,
        tenant_code: row.try_get("tenant_code")?,
        tenant_name: row.try_get("tenant_name")?,
        product_id: row.try_get("product_id")?,
        product_code: row.try_get("product_code")?,
        product_name: row.try_get("product_name")?,
        enabled: row.try_get("enabled")?,
        cb_pro_enabled: row.try_get("cb_pro_enabled")?,
        unit_price,
        currency: row.try_get("currency")?,
        cb_pro_fallback: row.try_get("cb_pro_fallback")?,
        config,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}
pub(crate) fn product_from_row(row: &PgRow) -> Product {
    Product {
        id: row.get("id"),
        product_id: row.get("product_id"),
        name: row.get("name"),
        description: row.get("description"),
        timeout_secs: row.get("timeout_secs"),
        enabled: row.get("enabled"),
        cb_pro_enabled: row.get("cb_pro_enabled"),
        cb_failure_threshold: row.get("cb_failure_threshold"),
        cb_success_threshold: row.get("cb_success_threshold"),
        cb_cooldown_secs: row.get("cb_cooldown_secs"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}
pub(crate) fn classify_product_write_error(
    error: sqlx::Error,
    product_id: &str,
) -> ProductWriteError {
    match error {
        sqlx::Error::Database(database_error)
            if is_duplicate_product_id_error(database_error.as_ref()) =>
        {
            ProductWriteError::DuplicateProductId(product_id.to_owned())
        }
        other => ProductWriteError::Database(other),
    }
}
pub(crate) fn is_duplicate_product_id_error(
    database_error: &(dyn sqlx::error::DatabaseError + 'static),
) -> bool {
    if !database_error.is_unique_violation() {
        return false;
    }
    matches!(database_error.constraint(), Some("products_product_id_key"))
        || (database_error.table() == Some("products")
            && database_error.message().contains("(product_id)"))
}
