use super::super::encryption::ConfigEncryption;
use super::super::error::{ConfigError, ConfigResult};
use super::super::models::{BatchUpsertConfigItem, BatchUpsertConfigResponse, ConfigEntry};
use super::super::validator::{compute_content_hash, validate_toml};

impl super::super::ConfigRepository {
    /// 在单个数据库事务中批量 Upsert 多个服务配置（同内容同敏感级别幂等跳过，任一失败全量回滚）。
    ///
    /// # Errors
    ///
    /// TOML 语法非法、加解密失败或数据库事务失败时返回错误。
    pub async fn batch_upsert_tx(
        &self,
        items: &[BatchUpsertConfigItem],
        updated_by: &str,
    ) -> ConfigResult<BatchUpsertConfigResponse> {
        for item in items {
            validate_toml(&item.content)?;
        }
        // 开启事务前预取一次派生密钥，严禁在事务内再次向同一连接池借连查询 system_settings。
        let prefetched_key = self.encryption.current_key().await;
        let resolve_key = || -> ConfigResult<&[u8; 32]> {
            match &prefetched_key {
                Ok(key) => Ok(key),
                Err(err) => Err(ConfigError::Encryption(err.to_string())),
            }
        };
        let mut tx = self.db.begin().await?;
        let mut imported = 0u32;
        let mut skipped = 0u32;
        let mut imported_services = Vec::with_capacity(items.len());
        let mut skipped_services = Vec::new();
        for item in items {
            let existing = sqlx::query_as::<_, ConfigEntry>(
                "SELECT * FROM config_entries WHERE service_name = $1 FOR UPDATE",
            )
            .bind(&item.service_name)
            .fetch_optional(&mut *tx)
            .await?;

            if let Some(mut curr) = existing {
                if curr.is_sensitive {
                    let key = resolve_key()?;
                    curr.content =
                        ConfigEncryption::decrypt_with_key(key, &curr.service_name, &curr.content)?;
                }
                let target_sensitive = item.is_sensitive.unwrap_or(curr.is_sensitive);
                let content_hash = compute_content_hash(&item.content);
                if curr.content == item.content && curr.is_sensitive == target_sensitive {
                    skipped += 1;
                    skipped_services.push(item.service_name.clone());
                    continue;
                }
                let stored_content = if target_sensitive {
                    let key = resolve_key()?;
                    ConfigEncryption::encrypt_with_key(key, &item.service_name, &item.content)?
                } else {
                    item.content.clone()
                };
                sqlx::query(
                    r"
                    UPDATE config_entries
                    SET content = $2, content_hash = $3, is_sensitive = $4, updated_by = $5, updated_at = NOW()
                    WHERE service_name = $1
                    ",
                )
                .bind(&item.service_name)
                .bind(&stored_content)
                .bind(&content_hash)
                .bind(target_sensitive)
                .bind(updated_by)
                .execute(&mut *tx)
                .await?;
                imported += 1;
                imported_services.push(item.service_name.clone());
            } else {
                let target_sensitive = item.is_sensitive.unwrap_or(false);
                let content_hash = compute_content_hash(&item.content);
                let stored_content = if target_sensitive {
                    let key = resolve_key()?;
                    ConfigEncryption::encrypt_with_key(key, &item.service_name, &item.content)?
                } else {
                    item.content.clone()
                };
                sqlx::query(
                    r"
                    INSERT INTO config_entries (service_name, content, content_hash, is_sensitive, updated_by)
                    VALUES ($1, $2, $3, $4, $5)
                    ",
                )
                .bind(&item.service_name)
                .bind(&stored_content)
                .bind(&content_hash)
                .bind(target_sensitive)
                .bind(updated_by)
                .execute(&mut *tx)
                .await?;
                imported += 1;
                imported_services.push(item.service_name.clone());
            }
        }
        tx.commit().await?;
        Ok(BatchUpsertConfigResponse {
            imported,
            skipped,
            imported_services,
            skipped_services,
        })
    }
}
