use super::{ProductService, Result, Uuid, debug};

impl ProductService {
    pub(crate) fn tenant_product_detail_cache_key(tenant_id: Uuid, product_id: &str) -> String {
        format!("{tenant_id}|{product_id}")
    }

    pub(crate) fn invalidate_tenant_product_detail_cache(&self, tenant_id: Uuid, product_id: &str) {
        self.clear_cache();
        debug!(
            "Invalidated tenant product detail cache via epoch fence for: {}:{}",
            tenant_id, product_id
        );
    }

    /// Preload or refresh all active tenant-product details in place using lock-free epoch fencing,
    /// isolating dirty rows and evicting any previously cached keys that are no longer active.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络或列级解码）失败时返回错误。
    pub async fn warm_tenant_product_detail_cache(&self) -> Result<usize> {
        self.product_detail_store.warm_all().await
    }
}
