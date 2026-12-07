use sqlx::PgPool;

/// 平台规模（非时间窗）：租户总数、已启用租户数、已启用产品数。
///
/// # Errors
///
/// DB 失败。
pub async fn platform_inventory(db: &PgPool) -> Result<(i64, i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM tenants), \
                (SELECT COUNT(*) FROM tenants WHERE enabled), \
                (SELECT COUNT(*) FROM products WHERE enabled = true)",
    )
    .fetch_one(db)
    .await
}
