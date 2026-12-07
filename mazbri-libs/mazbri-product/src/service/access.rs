use super::{ProductService, Result, Row, Uuid, debug, info, tenant_product_detail_from_row};
use std::collections::HashSet;

impl ProductService {
    pub(crate) fn tenant_product_detail_cache_key(tenant_id: Uuid, product_id: &str) -> String {
        format!("{tenant_id}|{product_id}")
    }
    pub(crate) async fn invalidate_tenant_product_detail_cache(
        &self,
        tenant_id: Uuid,
        product_id: &str,
    ) {
        let cache_key = Self::tenant_product_detail_cache_key(tenant_id, product_id);
        self.tenant_product_detail_cache
            .invalidate(&cache_key)
            .await;
        debug!(
            "Invalidated tenant product detail cache for: {}:{}",
            tenant_id, product_id
        );
    }
    /// Preload or refresh all active tenant-product details in place and evict
    /// any previously cached keys that are no longer active (zero clear-before-warm stampede).
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn warm_tenant_product_detail_cache(&self) -> Result<usize> {
        let rows = sqlx::query(
            r"
            SELECT
                tp.id,
                tp.tenant_id,
                tp.product_id,
                p.product_id AS product_code,
                p.name AS product_name,
                p.description,
                p.timeout_secs,
                tp.enabled,
                p.cb_pro_enabled,
                p.cb_failure_threshold,
                p.cb_success_threshold,
                p.cb_cooldown_secs,
                tp.custom_config,
                COALESCE((tp.custom_config->>'unit_price')::TEXT, '0.001') AS unit_price,
                COALESCE(tp.custom_config->>'currency', 'CNY') AS currency,
                COALESCE((tp.custom_config->>'cb_pro_fallback')::BOOLEAN, false) AS cb_pro_fallback,
                tp.created_at,
                COALESCE(tp.updated_at, tp.created_at) AS updated_at
            FROM tenant_products tp
            JOIN products p ON tp.product_id = p.id
            WHERE tp.enabled = true
              AND p.enabled = true
            ",
        )
        .fetch_all(&self.db)
        .await?;
        let mut loaded_keys = HashSet::with_capacity(rows.len());
        let mut warmed = 0usize;
        for row in rows {
            let mut detail = tenant_product_detail_from_row(&row)?;
            let tenant_id: Uuid = row.get("tenant_id");
            detail.response_cache.enabled = self.cache_enabled_lookup.is_enabled(tenant_id).await;
            let product_code = detail.product_code.clone();
            let cache_key = Self::tenant_product_detail_cache_key(tenant_id, &product_code);
            loaded_keys.insert(cache_key.clone());
            self.tenant_product_detail_cache
                .insert(cache_key, Some(detail))
                .await;
            warmed += 1;
        }
        let stale_keys: Vec<String> = self
            .tenant_product_detail_cache
            .iter()
            .filter_map(|(cached_key, _)| {
                (!loaded_keys.contains(cached_key.as_str())).then(|| cached_key.as_ref().clone())
            })
            .collect();
        let evicted = stale_keys.len();
        for stale_key in stale_keys {
            self.tenant_product_detail_cache
                .invalidate(&stale_key)
                .await;
        }
        info!(
            count = warmed,
            evicted, "Warm tenant product detail cache completed"
        );
        Ok(warmed)
    }
}
