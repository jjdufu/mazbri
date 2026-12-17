//! 步骤 25：安全规则任务——Key 突增 / 新 IP / IP 失败突增，经冷却去重后单轮批量写入 `security_events`。

use crate::clickhouse::ClickHouseClient;
use chrono::Utc;
use mazbri_core::call_semantics::SQL_IS_FAILURE;
use mazbri_core::list_query::BoundValue;
use mazbri_core::sqlx::{self, PgPool, Postgres, pool::PoolConnection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 安全规则巡检的 PG advisory lock 键（"mzbrsec1"，独立于告警与 SLO 咨询锁）。
pub const SECURITY_LOCK_KEY: i64 = 0x6D7A_6272_7365_6331;

/// 持有安全巡检咨询锁的单条连接；未解锁即丢弃时关闭物理连接。
struct SecurityLockSession {
    conn: PoolConnection<Postgres>,
    released: bool,
}

impl Drop for SecurityLockSession {
    fn drop(&mut self) {
        if !self.released {
            self.conn.close_on_drop();
        }
    }
}

impl SecurityLockSession {
    async fn try_acquire(pool: &PgPool) -> Result<Option<Self>, sqlx::Error> {
        let mut conn = pool.acquire().await?;
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(SECURITY_LOCK_KEY)
            .fetch_one(&mut *conn)
            .await?;
        if !acquired {
            drop(conn);
            return Ok(None);
        }
        Ok(Some(Self {
            conn,
            released: false,
        }))
    }

    async fn release(mut self) {
        let unlocked: Result<bool, sqlx::Error> =
            sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
                .bind(SECURITY_LOCK_KEY)
                .fetch_one(&mut *self.conn)
                .await;
        match unlocked {
            Ok(true) => self.released = true,
            Ok(false) => {
                tracing::warn!(target: "security", "安全巡检咨询锁已不在本会话持有，关闭连接");
            }
            Err(error) => {
                tracing::warn!(target: "security", %error, "释放安全巡检咨询锁失败，关闭连接");
            }
        }
    }
}

/// 同一 `(kind, tenant_code, api_key_id, client_ip)` 安全事件内存冷却时长（15 分钟）。
pub const COOLDOWN_TTL: Duration = Duration::from_mins(15);
/// `key_spike` 近 1 分钟最小请求门槛，防止低流量冷启动误报。
pub const KEY_SPIKE_MIN_RECENT: u64 = 60;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
    /// 相对基线倍数，超过则判定 `key_spike`。
    #[serde(default = "default_spike_ratio")]
    pub key_spike_ratio: f64,
    /// 近窗失败数阈值，超过则判定 `ip_fail_spike`。
    #[serde(default = "default_ip_fail")]
    pub ip_fail_threshold: u64,
}

const fn default_enabled() -> bool {
    true
}
const fn default_interval() -> u64 {
    60
}
const fn default_spike_ratio() -> f64 {
    10.0
}
const fn default_ip_fail() -> u64 {
    50
}

impl SecurityConfig {
    /// # Errors
    ///
    /// 参数越界时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        if !(15..=3600).contains(&self.interval_secs) {
            return Err("security.interval_secs 必须在 15..=3600".into());
        }
        if !self.key_spike_ratio.is_finite() || !(2.0..=1000.0).contains(&self.key_spike_ratio) {
            return Err("security.key_spike_ratio 必须在 2..=1000".into());
        }
        if self.ip_fail_threshold == 0 {
            return Err("security.ip_fail_threshold 必须大于 0".into());
        }
        Ok(())
    }
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct KeyCountRow {
    key_id: String,
    tenant: String,
    recent: u64,
    baseline: u64,
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct NewIpCandidateRow {
    tenant: String,
    ip: String,
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct NewIpRow {
    tenant: String,
    key_id: String,
    ip: String,
    geo_country: String,
    geo_city: String,
    asn: String,
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct IpFailRow {
    tenant: String,
    ip: String,
    fails: u64,
    geo_country: String,
    geo_city: String,
    asn: String,
}

#[derive(Debug, Clone)]
struct EventDraft {
    kind: &'static str,
    tenant: String,
    key_id: String,
    ip: String,
    detail: String,
    geo_country: String,
    geo_city: String,
    asn: String,
}

/// 对应 `mazbri_logs.security_events` 表结构的 `RowBinary` 批量写入行。
#[derive(Debug, Clone, PartialEq, Eq, clickhouse::Row, Serialize)]
struct SecurityEventInsertRow {
    /// `DateTime64(3, 'UTC')` 毫秒级 Unix 时间戳。
    ts: i64,
    #[serde(rename = "type")]
    event_type: String,
    tenant: String,
    key_id: String,
    ip: String,
    detail: String,
    geo_country: String,
    geo_city: String,
    asn: String,
}

type CooldownKey = (String, String, String, String);

#[derive(Debug, Default)]
struct CooldownCache {
    ttl: Duration,
    entries: HashMap<CooldownKey, Instant>,
}

impl CooldownCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: HashMap::new(),
        }
    }

    fn prune(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, recorded_at| now.saturating_duration_since(*recorded_at) < ttl);
    }

    fn is_cooling_down(&self, key: &CooldownKey, now: Instant) -> bool {
        self.entries
            .get(key)
            .is_some_and(|recorded_at| now.saturating_duration_since(*recorded_at) < self.ttl)
    }

    fn record(&mut self, key: CooldownKey, now: Instant) {
        self.entries.insert(key, now);
    }
}

const KEY_SPIKE_SQL: &str = r"
SELECT
    api_key_id AS key_id,
    tenant_code AS tenant,
    countIf(timestamp >= now() - INTERVAL 1 MINUTE) AS recent,
    toUInt64(greatest(countIf(timestamp >= now() - INTERVAL 11 MINUTE AND timestamp < now() - INTERVAL 1 MINUTE) / 10, 1)) AS baseline
FROM request_logs
WHERE service = 'mazbri-gateway'
  AND event_target = 'gateway'
  AND tenant_code != ''
  AND api_key_id != ''
  AND timestamp >= now() - INTERVAL 11 MINUTE
GROUP BY key_id, tenant
HAVING recent >= ? AND toFloat64(recent) >= toFloat64(baseline) * ?
LIMIT 50
";

const NEW_IP_CANDIDATES_SQL: &str = r"
WITH cur_hour_new AS (
    SELECT
        tenant_code AS tenant,
        client_ip AS ip
    FROM request_logs
    WHERE service = 'mazbri-gateway'
      AND event_target = 'gateway'
      AND tenant_code != ''
      AND client_ip != ''
      AND timestamp >= toStartOfHour(now(), 'UTC')
    GROUP BY tenant, ip
    HAVING min(timestamp) >= now() - INTERVAL 2 MINUTE
),
hist AS (
    SELECT DISTINCT tenant, ip
    FROM security_agg_1h
    WHERE tenant != ''
      AND ip != ''
      AND window_start >= toStartOfHour(now(), 'UTC') - INTERVAL 7 DAY
      AND window_start < toStartOfHour(now(), 'UTC')
)
SELECT c.tenant AS tenant, c.ip AS ip
FROM cur_hour_new c
LEFT ANTI JOIN hist h ON c.tenant = h.tenant AND c.ip = h.ip
LIMIT 50
";

fn new_ip_details_sql(candidate_count: usize) -> String {
    let pair_preds = vec!["(tenant_code = ? AND client_ip = ?)"; candidate_count].join(" OR ");
    format!(
        r"
SELECT
    tenant_code AS tenant,
    api_key_id AS key_id,
    client_ip AS ip,
    any(geo_country) AS geo_country,
    any(geo_city) AS geo_city,
    any(asn) AS asn
FROM request_logs
WHERE service = 'mazbri-gateway'
  AND event_target = 'gateway'
  AND tenant_code != ''
  AND client_ip != ''
  AND timestamp >= now() - INTERVAL 3 MINUTE
  AND ({pair_preds})
GROUP BY tenant, key_id, ip
LIMIT 50
"
    )
}

fn ip_fail_spike_sql() -> String {
    format!(
        r"
SELECT
    tenant_code AS tenant,
    client_ip AS ip,
    countIf({SQL_IS_FAILURE}) AS fails,
    any(geo_country) AS geo_country,
    any(geo_city) AS geo_city,
    any(asn) AS asn
FROM request_logs
WHERE service = 'mazbri-gateway'
  AND event_target = 'gateway'
  AND tenant_code != ''
  AND client_ip != ''
  AND timestamp >= now() - INTERVAL 5 MINUTE
GROUP BY tenant, ip
HAVING fails >= ?
LIMIT 50
"
    )
}

struct Runner {
    clickhouse: Arc<ClickHouseClient>,
    admin_pool: Option<Arc<PgPool>>,
    key_spike_ratio: f64,
    ip_fail_threshold: u64,
    cooldown: CooldownCache,
}

impl Runner {
    async fn tick(&mut self) {
        let lock_session = if let Some(ref pool) = self.admin_pool {
            match SecurityLockSession::try_acquire(pool.as_ref()).await {
                Ok(Some(session)) => Some(session),
                Ok(None) => {
                    tracing::debug!(target: "security", "其他实例持有安全巡检咨询锁，本轮跳过");
                    return;
                }
                Err(error) => {
                    tracing::warn!(target: "security", %error, "获取安全巡检咨询锁失败，本轮跳过");
                    return;
                }
            }
        } else {
            None
        };
        self.tick_inner().await;
        if let Some(session) = lock_session {
            session.release().await;
        }
    }

    async fn tick_inner(&mut self) {
        let now_instant = Instant::now();
        self.cooldown.prune(now_instant);

        let mut drafts = Vec::new();
        match self.detect_key_spikes().await {
            Ok(mut items) => drafts.append(&mut items),
            Err(e) => tracing::warn!(target: "security", error = %e, "key_spike 检测失败"),
        }
        match self.detect_new_ips().await {
            Ok(mut items) => drafts.append(&mut items),
            Err(e) => tracing::warn!(target: "security", error = %e, "new_ip 检测失败"),
        }
        match self.detect_ip_fail_spikes().await {
            Ok(mut items) => drafts.append(&mut items),
            Err(e) => tracing::warn!(target: "security", error = %e, "ip_fail_spike 检测失败"),
        }

        if drafts.is_empty() {
            return;
        }

        let ts_ms = Utc::now().timestamp_millis();
        let mut batch = Vec::with_capacity(drafts.len());
        let mut emitted_keys = Vec::with_capacity(drafts.len());
        let mut seen_this_round = std::collections::HashSet::new();

        for draft in drafts {
            if draft.tenant.is_empty() {
                continue;
            }
            let key: CooldownKey = (
                draft.kind.to_string(),
                draft.tenant.clone(),
                draft.key_id.clone(),
                draft.ip.clone(),
            );
            if self.cooldown.is_cooling_down(&key, now_instant)
                || !seen_this_round.insert(key.clone())
            {
                continue;
            }
            emitted_keys.push(key);
            batch.push(SecurityEventInsertRow {
                ts: ts_ms,
                event_type: draft.kind.to_string(),
                tenant: draft.tenant,
                key_id: draft.key_id,
                ip: draft.ip,
                detail: draft.detail,
                geo_country: draft.geo_country,
                geo_city: draft.geo_city,
                asn: draft.asn,
            });
        }

        if batch.is_empty() {
            return;
        }

        if let Err(err) = self.clickhouse.insert_rows("security_events", &batch).await {
            tracing::warn!(
                target: "security",
                count = batch.len(),
                error = %err,
                "批量写入 security_events 失败"
            );
            return;
        }

        for key in emitted_keys {
            self.cooldown.record(key, now_instant);
        }
        for row in &batch {
            tracing::warn!(
                target: "security",
                kind = %row.event_type,
                tenant = %row.tenant,
                key_id = %row.key_id,
                ip = %row.ip,
                "安全事件已写入"
            );
        }
    }

    async fn detect_key_spikes(&self) -> Result<Vec<EventDraft>, String> {
        let binds = [
            BoundValue::U64(KEY_SPIKE_MIN_RECENT),
            BoundValue::F64(self.key_spike_ratio),
        ];
        let rows: Vec<KeyCountRow> = self
            .clickhouse
            .execute_bound_query(KEY_SPIKE_SQL, &binds)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| EventDraft {
                kind: "key_spike",
                tenant: row.tenant,
                key_id: row.key_id,
                ip: String::new(),
                detail: format!(
                    "recent={} baseline={} ratio>={}",
                    row.recent, row.baseline, self.key_spike_ratio
                ),
                geo_country: String::new(),
                geo_city: String::new(),
                asn: String::new(),
            })
            .collect())
    }

    async fn detect_new_ips(&self) -> Result<Vec<EventDraft>, String> {
        let candidates: Vec<NewIpCandidateRow> = self
            .clickhouse
            .execute_query(NEW_IP_CANDIDATES_SQL)
            .await
            .map_err(|e| e.to_string())?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let detail_sql = new_ip_details_sql(candidates.len());
        let mut binds = Vec::with_capacity(candidates.len() * 2);
        for c in candidates {
            binds.push(BoundValue::Str(c.tenant));
            binds.push(BoundValue::Str(c.ip));
        }
        let rows: Vec<NewIpRow> = self
            .clickhouse
            .execute_bound_query(&detail_sql, &binds)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| EventDraft {
                kind: "new_ip",
                tenant: row.tenant,
                key_id: row.key_id,
                ip: row.ip,
                detail: "first seen in last 2m vs 7d history".to_string(),
                geo_country: row.geo_country,
                geo_city: row.geo_city,
                asn: row.asn,
            })
            .collect())
    }

    async fn detect_ip_fail_spikes(&self) -> Result<Vec<EventDraft>, String> {
        let sql = ip_fail_spike_sql();
        let binds = [BoundValue::U64(self.ip_fail_threshold)];
        let rows: Vec<IpFailRow> = self
            .clickhouse
            .execute_bound_query(&sql, &binds)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| EventDraft {
                kind: "ip_fail_spike",
                tenant: row.tenant,
                key_id: String::new(),
                ip: row.ip,
                detail: format!("fails_5m={}", row.fails),
                geo_country: row.geo_country,
                geo_city: row.geo_city,
                asn: row.asn,
            })
            .collect())
    }

    async fn run(mut self, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            self.tick().await;
        }
    }
}

/// 启动安全规则后台任务。
///
/// # Errors
///
/// 配置无效时返回错误。
pub fn spawn(
    config: &SecurityConfig,
    clickhouse: Arc<ClickHouseClient>,
    admin_pool: Option<Arc<PgPool>>,
) -> anyhow::Result<()> {
    if !config.enabled {
        tracing::info!(target: "security", "安全规则任务已停用");
        return Ok(());
    }
    config.validate().map_err(anyhow::Error::msg)?;
    let runner = Runner {
        clickhouse,
        admin_pool,
        key_spike_ratio: config.key_spike_ratio,
        ip_fail_threshold: config.ip_fail_threshold,
        cooldown: CooldownCache::new(COOLDOWN_TTL),
    };
    let interval = Duration::from_secs(config.interval_secs);
    tokio::spawn(runner.run(interval));
    tracing::info!(
        target: "security",
        interval_secs = config.interval_secs,
        "安全规则任务已启动"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_defaults() {
        let c = SecurityConfig {
            enabled: true,
            interval_secs: 60,
            key_spike_ratio: 10.0,
            ip_fail_threshold: 50,
        };
        assert!(c.validate().is_ok());
        let bad = SecurityConfig {
            interval_secs: 1,
            ..c.clone()
        };
        assert!(bad.validate().is_err());
        let zero_fail = SecurityConfig {
            ip_fail_threshold: 0,
            ..c
        };
        assert!(zero_fail.validate().is_err());
    }

    #[test]
    fn cooldown_cache_suppresses_duplicates_until_ttl_expires() {
        let mut cache = CooldownCache::new(COOLDOWN_TTL);
        let t0 = Instant::now();
        let key: CooldownKey = (
            "key_spike".into(),
            "tenant_a".into(),
            "key_1".into(),
            String::new(),
        );
        assert!(!cache.is_cooling_down(&key, t0));
        cache.record(key.clone(), t0);
        assert!(cache.is_cooling_down(&key, t0 + Duration::from_mins(1)));
        assert!(cache.is_cooling_down(&key, t0 + Duration::from_secs(14 * 60 + 59)));
        assert!(!cache.is_cooling_down(&key, t0 + COOLDOWN_TTL));
        cache.prune(t0 + COOLDOWN_TTL);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn security_queries_enforce_tenant_filter_service_prefix_and_hourly_agg_baseline() {
        assert_eq!(KEY_SPIKE_MIN_RECENT, 60);
        assert!(KEY_SPIKE_SQL.contains("FROM request_logs\n"));
        assert!(!KEY_SPIKE_SQL.contains("FINAL"));
        assert!(KEY_SPIKE_SQL.contains("service = 'mazbri-gateway'"));
        assert!(KEY_SPIKE_SQL.contains("event_target = 'gateway'"));
        assert!(KEY_SPIKE_SQL.contains("tenant_code != ''"));
        assert!(KEY_SPIKE_SQL.contains("HAVING recent >= ?"));

        assert_eq!(
            NEW_IP_CANDIDATES_SQL.matches("FROM request_logs").count(),
            1
        );
        assert!(!NEW_IP_CANDIDATES_SQL.contains("FINAL"));
        assert!(NEW_IP_CANDIDATES_SQL.contains("service = 'mazbri-gateway'"));
        assert!(NEW_IP_CANDIDATES_SQL.contains("event_target = 'gateway'"));
        assert!(
            NEW_IP_CANDIDATES_SQL.contains("HAVING min(timestamp) >= now() - INTERVAL 2 MINUTE")
        );
        assert!(NEW_IP_CANDIDATES_SQL.contains("FROM security_agg_1h"));
        assert!(
            NEW_IP_CANDIDATES_SQL
                .contains("window_start >= toStartOfHour(now(), 'UTC') - INTERVAL 7 DAY")
        );
        assert!(NEW_IP_CANDIDATES_SQL.contains("LEFT ANTI JOIN hist"));
        assert!(NEW_IP_CANDIDATES_SQL.contains("tenant_code != ''"));

        let detail_sql = new_ip_details_sql(2);
        assert!(!detail_sql.contains("FINAL"));
        assert!(detail_sql.contains("service = 'mazbri-gateway'"));
        assert!(detail_sql.contains("event_target = 'gateway'"));
        assert!(detail_sql.contains(
            "(tenant_code = ? AND client_ip = ?) OR (tenant_code = ? AND client_ip = ?)"
        ));

        let ip_fail_sql = ip_fail_spike_sql();
        assert!(ip_fail_sql.contains("FROM request_logs\n"));
        assert!(!ip_fail_sql.contains("FINAL"));
        assert!(ip_fail_sql.contains("service = 'mazbri-gateway'"));
        assert!(ip_fail_sql.contains("event_target = 'gateway'"));
        assert!(ip_fail_sql.contains("tenant_code != ''"));
        assert!(ip_fail_sql.contains(SQL_IS_FAILURE));
        assert!(ip_fail_sql.contains("HAVING fails >= ?"));
    }

    #[test]
    fn security_event_insert_row_maps_type_column() {
        let row = SecurityEventInsertRow {
            ts: 1_700_000_000_123,
            event_type: "new_ip".into(),
            tenant: "t1".into(),
            key_id: "k1".into(),
            ip: "203.0.113.10".into(),
            detail: "first seen".into(),
            geo_country: "CN".into(),
            geo_city: "Shanghai".into(),
            asn: "AS4134".into(),
        };
        let v = serde_json::to_value(&row).expect("json");
        assert_eq!(v["type"], "new_ip");
        assert!(v.get("event_type").is_none());
    }

    #[test]
    fn security_lock_key_is_distinct_from_alerting_and_slo() {
        assert_eq!(SECURITY_LOCK_KEY.to_be_bytes(), *b"mzbrsec1");
        assert_ne!(
            SECURITY_LOCK_KEY,
            crate::alerting::store::EVALUATION_LOCK_KEY
        );
        assert_ne!(SECURITY_LOCK_KEY, crate::slo::SLO_LOCK_KEY);
    }
}
