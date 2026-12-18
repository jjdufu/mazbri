use sqlx::PgPool;

/// # Errors
///
/// 数据库查询失败时透传 `sqlx::Error`，严禁吞错返回 `false` 误报 404。
pub async fn tenant_exists(pool: &PgPool, tenant_id: uuid::Uuid) -> Result<bool, sqlx::Error> {
    let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tenants WHERE id = $1")
        .bind(tenant_id)
        .fetch_one(pool)
        .await?;
    Ok(count > 0)
}
