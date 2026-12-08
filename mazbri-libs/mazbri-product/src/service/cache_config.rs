use super::{
    ProductService, Result, TenantProductDetail, Uuid, debug, info, tenant_product_detail_from_row,
};
use tracing::Instrument as _;

impl ProductService {
    pub fn clear_cache(&self) {
        self.tenant_product_detail_cache.invalidate_all();
        self.cache_enabled_lookup.invalidate_all();
        info!("Product cache cleared");
    }

    /// Overlay `response_cache.enabled` from cache DB (30s mem / negative cache).
    async fn apply_cache_enabled(&self, tenant_id: Uuid, detail: &mut TenantProductDetail) {
        detail.response_cache.enabled = self.cache_enabled_lookup.is_enabled(tenant_id).await;
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_tenant_product_config(
        &self,
        tenant_id: Uuid,
        product_id: &str,
    ) -> Result<Option<TenantProductDetail>> {
        let cache_key = Self::tenant_product_detail_cache_key(tenant_id, product_id);
        let db = self.db.clone();
        let product_id_owned = product_id.to_string();
        let mut detail = self
            .tenant_product_detail_cache
            .try_get_with(cache_key, async move {
                let lookup_span = tracing::info_span!(
                    "product_detail_lookup",
                    tenant_id = %tenant_id,
                    product_id = %product_id_owned,
                    otel.status_code = tracing::field::Empty,
                    error_message = tracing::field::Empty,
                );
                let result = async {
                    let row = sqlx::query(
                        r"
                        SELECT
                            tp.id,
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
                        WHERE tp.tenant_id = $1
                          AND p.product_id = $2
                          AND tp.enabled = true
                          AND p.enabled = true
                        ",
                    )
                    .bind(tenant_id)
                    .bind(&product_id_owned)
                    .fetch_optional(&db)
                    .await?;
                    row.as_ref().map(tenant_product_detail_from_row).transpose()
                }
                .instrument(lookup_span.clone())
                .await;
                if let Err(ref err) = result {
                    lookup_span.record("otel.status_code", "ERROR");
                    lookup_span.record("error_message", tracing::field::display(err));
                }
                result
            })
            .await
            .map_err(|err| anyhow::anyhow!("{err:#}"))?;
        debug!(
            tenant_id = %tenant_id,
            product_id = %product_id,
            hit = detail.is_some(),
            "Resolved tenant product detail"
        );
        if let Some(ref mut d) = detail {
            self.apply_cache_enabled(tenant_id, d).await;
        }
        Ok(detail)
    }
}
