use super::{
    ProductLookupError, ProductLookupOutcome, ProductService, TenantProductDetail, Uuid, debug,
    info,
};

impl ProductService {
    pub fn clear_cache(&self) {
        self.product_detail_store.clear_cache();
        info!("Product cache cleared");
    }

    /// Resolve tenant product authorization detail along with cache provenance (`FreshHit`,
    /// `StaleHit`, or `ColdFetched`).
    ///
    /// # Errors
    ///
    /// Returns a sanitized [`ProductLookupError`] when the platform database times out, is
    /// unavailable, or contains invalid product configuration data.
    pub async fn get_tenant_product_config_with_source(
        &self,
        tenant_id: Uuid,
        product_id: &str,
    ) -> std::result::Result<ProductLookupOutcome, ProductLookupError> {
        let outcome = self
            .product_detail_store
            .get_with_source(tenant_id, product_id)
            .await?;
        debug!(
            tenant_id = %tenant_id,
            product_id = %product_id,
            hit = outcome.detail.is_some(),
            source = ?outcome.source,
            "Resolved tenant product detail"
        );
        Ok(outcome)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_tenant_product_config(
        &self,
        tenant_id: Uuid,
        product_id: &str,
    ) -> std::result::Result<Option<TenantProductDetail>, ProductLookupError> {
        self.get_tenant_product_config_with_source(tenant_id, product_id)
            .await
            .map(|outcome| outcome.detail)
    }
}
