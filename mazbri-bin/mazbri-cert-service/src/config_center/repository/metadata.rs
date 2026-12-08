use super::super::error::ConfigResult;
use super::super::models::{ConfigEntry, ConfigEntryWithMeta, ConfigSearchPage, ConfigSearchQuery};
use sqlx::Row;

impl super::super::ConfigRepository {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn search_configs(
        &self,
        query: &ConfigSearchQuery,
    ) -> ConfigResult<ConfigSearchPage> {
        let mut count_builder = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            r"
            SELECT COUNT(*)
            FROM config_entries ce
            WHERE 1 = 1",
        );
        push_search_filters(&mut count_builder, query);
        let total: i64 = count_builder
            .build_query_scalar()
            .fetch_one(&*self.db)
            .await?;

        let mut builder = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            r"
            SELECT ce.id, ce.service_name, ce.content,
                   ce.content_hash, ce.is_sensitive, ce.updated_by,
                   ce.created_at, ce.updated_at,
                   COALESCE(
                       (SELECT MAX(ch.version_number)
                        FROM config_history ch
                        WHERE ch.service_name = ce.service_name),
                       1
                   ) AS version
            FROM config_entries ce
            WHERE 1 = 1",
        );
        push_search_filters(&mut builder, query);
        builder.push(" ORDER BY ce.service_name LIMIT ");
        builder.push_bind(query.limit);
        builder.push(" OFFSET ");
        builder.push_bind(query.offset);
        let rows = builder.build().fetch_all(&*self.db).await?;
        Ok(ConfigSearchPage {
            items: rows.iter().map(row_to_entry_with_meta).collect(),
            total,
        })
    }
}

fn push_search_filters(
    builder: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    query: &ConfigSearchQuery,
) {
    if let Some(ref service_name) = query.service_name {
        builder.push(" AND ce.service_name ILIKE ");
        builder.push_bind(contains_pattern(service_name));
        builder.push(" ESCAPE '\\'");
    }
    if let Some(ref service_name_eq) = query.service_name_eq {
        builder.push(" AND ce.service_name = ");
        builder.push_bind(service_name_eq);
    }
    if let Some(ref updated_by) = query.updated_by {
        builder.push(" AND ce.updated_by ILIKE ");
        builder.push_bind(contains_pattern(updated_by));
        builder.push(" ESCAPE '\\'");
    }
    if let Some(ref gte) = query.updated_at_gte {
        builder.push(" AND ce.updated_at >= ");
        builder.push_bind(gte);
        builder.push("::timestamptz");
    }
    if let Some(ref lte) = query.updated_at_lte {
        builder.push(" AND ce.updated_at <= ");
        builder.push_bind(lte);
        builder.push("::timestamptz");
    }
    if let Some(ref q) = query.q {
        let pat = contains_pattern(q);
        builder.push(" AND (ce.service_name ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR ce.updated_by ILIKE ");
        builder.push_bind(pat);
        builder.push(" ESCAPE '\\')");
    }
}

fn row_to_entry_with_meta(row: &sqlx::postgres::PgRow) -> ConfigEntryWithMeta {
    let entry = ConfigEntry {
        id: row.get("id"),
        service_name: row.get("service_name"),
        content: row.get("content"),
        content_hash: row.get("content_hash"),
        is_sensitive: row.get("is_sensitive"),
        updated_by: row.get("updated_by"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    };
    let version: i32 = row.try_get("version").unwrap_or(1);
    ConfigEntryWithMeta { entry, version }
}

/// 转义通配符并包成 `%value%`（ILIKE 包含匹配，检索词最长 128 字符）。
fn contains_pattern(value: &str) -> String {
    mazbri_core::config::contains_ilike_pattern(value)
}
