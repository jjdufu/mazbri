//! 配置版本监听：轮询版本表，可选 LISTEN/NOTIFY 只负责叫醒。
//!
//! 通知到达后仍要核对版本号。版本没变就不清缓存，避免别的配置变更把无关缓存打空。

use crate::config::DatabaseConfig;
use crate::db::connect_listener;
use anyhow::Result;
use serde::Deserialize;
use sqlx::{PgPool, Row};
use std::future::Future;
use std::time::Duration;

pub const CONFIG_CHANGED_CHANNEL: &str = "mazbri_config_changed";
pub const PRODUCT_DETAIL_VERSION_KEY: &str = "product_detail_version";
pub const AUTH_WHITELIST_VERSION_KEY: &str = "auth_whitelist_version";
pub const AUTH_API_KEY_VERSION_KEY: &str = "auth_api_key_version";
pub const CACHE_L1_VERSION_KEY: &str = "cache_l1_version";
pub const CALLBACK_SUBSCRIPTION_VERSION_KEY: &str = "callback_subscription_version";
pub const AUTH_TOKEN_RATE_LIMIT_VERSION_KEY: &str = "auth_token_rate_limit_version";
pub const AUTH_TOKEN_RATE_LIMIT_QPS_KEY: &str = "auth_token_rate_limit_qps";
pub const AUTH_TOKEN_RATE_LIMIT_BURST_KEY: &str = "auth_token_rate_limit_burst";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigWatchConfig {
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_max_backoff_secs")]
    pub max_backoff_secs: u64,
    /// 默认打开。漏配配置文件时也不要退回几分钟的旧缓存。
    #[serde(default = "default_listen_notify")]
    pub listen_notify: bool,
    #[serde(default = "default_notify_channel")]
    pub notify_channel: String,
}

fn default_interval_secs() -> u64 {
    5
}

fn default_max_backoff_secs() -> u64 {
    60
}

fn default_listen_notify() -> bool {
    true
}

fn default_notify_channel() -> String {
    CONFIG_CHANGED_CHANNEL.to_string()
}

impl Default for ConfigWatchConfig {
    fn default() -> Self {
        Self {
            interval_secs: default_interval_secs(),
            max_backoff_secs: default_max_backoff_secs(),
            listen_notify: default_listen_notify(),
            notify_channel: default_notify_channel(),
        }
    }
}

impl ConfigWatchConfig {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<()> {
        if self.interval_secs == 0 {
            anyhow::bail!("config_watch.interval_secs 必须 ≥ 1");
        }
        if self.interval_secs > 300 {
            anyhow::bail!("config_watch.interval_secs 不得超过 300");
        }
        if self.max_backoff_secs < self.interval_secs {
            anyhow::bail!("config_watch.max_backoff_secs 不得小于 interval_secs");
        }
        if self.notify_channel.trim().is_empty() {
            anyhow::bail!("config_watch.notify_channel 不能为空");
        }
        Ok(())
    }
}

/// 启动时还没有见过版本，第一次读到不算变更。
#[must_use]
pub fn should_reload(last_seen: Option<i64>, current: i64) -> bool {
    match last_seen {
        None => false,
        Some(previous) => previous != current,
    }
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn fetch_config_version(pool: &PgPool, key: &str) -> Result<Option<i64>, sqlx::Error> {
    let row = sqlx::query("SELECT version FROM route_sync_metadata WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|row| row.get("version")))
}

/// 读取控制面下发的网关换票接口单 IP 限流配置（`qps`, `burst`）；未落库时返回 `None`。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn fetch_token_rate_limit(pool: &PgPool) -> Result<Option<(u64, u64)>, sqlx::Error> {
    let rows = sqlx::query("SELECT key, version FROM route_sync_metadata WHERE key IN ($1, $2)")
        .bind(AUTH_TOKEN_RATE_LIMIT_QPS_KEY)
        .bind(AUTH_TOKEN_RATE_LIMIT_BURST_KEY)
        .fetch_all(pool)
        .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut qps: Option<u64> = None;
    let mut burst: Option<u64> = None;
    for row in rows {
        let key: String = row.get("key");
        let raw: i64 = row.get("version");
        let val = u64::try_from(raw).unwrap_or(0);
        if key == AUTH_TOKEN_RATE_LIMIT_QPS_KEY {
            qps = Some(val);
        } else if key == AUTH_TOKEN_RATE_LIMIT_BURST_KEY {
            burst = Some(val);
        }
    }
    Ok(Some((qps.unwrap_or(0), burst.unwrap_or(0))))
}

/// 原子写入网关换票接口单 IP 限流配置并广播唤醒全部网关副本热生效（`0` 表示完全关闭）。
///
/// # Errors
///
/// 数据库写入或通知失败时返回错误。
pub async fn set_token_rate_limit_and_notify(
    pool: &PgPool,
    qps: u64,
    burst: u64,
) -> Result<i64, sqlx::Error> {
    let qps_i64 = i64::try_from(qps).unwrap_or(i64::MAX);
    let burst_i64 = i64::try_from(burst).unwrap_or(i64::MAX);
    let mut tx = pool.begin().await?;
    for (key, val) in [
        (AUTH_TOKEN_RATE_LIMIT_QPS_KEY, qps_i64),
        (AUTH_TOKEN_RATE_LIMIT_BURST_KEY, burst_i64),
    ] {
        sqlx::query(
            r"
            INSERT INTO route_sync_metadata (key, version, updated_at)
            VALUES ($1, $2, CURRENT_TIMESTAMP)
            ON CONFLICT (key) DO UPDATE
            SET version = EXCLUDED.version,
                updated_at = CURRENT_TIMESTAMP
            ",
        )
        .bind(key)
        .bind(val)
        .execute(&mut *tx)
        .await?;
    }
    let version = bump_config_version(&mut *tx, AUTH_TOKEN_RATE_LIMIT_VERSION_KEY).await?;
    tx.commit().await?;
    notify_config_changed(pool, AUTH_TOKEN_RATE_LIMIT_VERSION_KEY).await?;
    Ok(version)
}

/// 幂等写入或递增配置版本号（支持传入事务 `&mut *tx` 或连接池 `&PgPool` 原子提交）。
///
/// # Errors
///
/// 数据库写入失败时返回错误。
pub async fn bump_config_version<'e, E>(executor: E, key: &str) -> Result<i64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_scalar(
        r"
        INSERT INTO route_sync_metadata (key, version, updated_at)
        VALUES ($1, 1, CURRENT_TIMESTAMP)
        ON CONFLICT (key) DO UPDATE
        SET version = route_sync_metadata.version + 1,
            updated_at = CURRENT_TIMESTAMP
        RETURNING version
        ",
    )
    .bind(key)
    .fetch_one(executor)
    .await
}

/// 发送 `pg_notify` 广播唤醒配置版本监听进程（建议在数据库事务提交后调用）。
///
/// # Errors
///
/// 通知发送失败时返回错误。
pub async fn notify_config_changed(pool: &PgPool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(CONFIG_CHANGED_CHANNEL)
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// 幂等写入或递增配置版本号并发送 `pg_notify` 广播唤醒监听进程。
///
/// # Errors
///
/// 数据库写入或通知发送失败时返回错误。
pub async fn bump_config_version_and_notify(pool: &PgPool, key: &str) -> Result<i64, sqlx::Error> {
    let version = bump_config_version(pool, key).await?;
    notify_config_changed(pool, key).await?;
    Ok(version)
}

pub fn spawn_config_watch<F, Fut>(
    pool: PgPool,
    listen_database: DatabaseConfig,
    cfg: ConfigWatchConfig,
    version_key: &'static str,
    label: &'static str,
    on_change: F,
) where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    spawn_config_watch_fallible(
        pool,
        listen_database,
        cfg,
        version_key,
        label,
        move |_version| {
            let fut = on_change();
            async move {
                fut.await;
                true
            }
        },
    );
}

/// 启动可失败重试的配置版本监听：回调接收当前版本号，返回 `false` 时保留状态并按指数退避重试。
pub fn spawn_config_watch_fallible<F, Fut>(
    pool: PgPool,
    listen_database: DatabaseConfig,
    cfg: ConfigWatchConfig,
    version_key: &'static str,
    label: &'static str,
    on_change: F,
) where
    F: Fn(i64) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    tokio::spawn(async move {
        run_config_watch_fallible(pool, listen_database, cfg, version_key, label, on_change).await;
    });
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WatchLoopState {
    last_seen: Option<i64>,
    missing_warned: bool,
    initial_fetch_failed: bool,
    consecutive_failures: u32,
}

/// 启动时对齐当前版本；返回初始监听状态。
async fn initial_config_version(
    pool: &PgPool,
    version_key: &'static str,
    label: &'static str,
    interval_secs: u64,
    listen_notify: bool,
) -> WatchLoopState {
    let mut state = WatchLoopState::default();
    match fetch_config_version(pool, version_key).await {
        Ok(Some(version)) => {
            state.last_seen = Some(version);
            tracing::info!(
                label,
                version,
                interval_secs,
                listen_notify,
                "Config watch aligned to current version"
            );
        }
        Ok(None) => {
            state.missing_warned = true;
            tracing::warn!(
                label,
                key = version_key,
                "Config watch version row is missing; cache stays until the row exists"
            );
        }
        Err(error) => {
            state.initial_fetch_failed = true;
            tracing::warn!(
                label,
                error = %error,
                "Config watch initial version check failed; will retry"
            );
        }
    }
    state
}

async fn apply_poll_outcome<F, Fut>(
    state: &mut WatchLoopState,
    outcome: Result<Option<i64>, String>,
    version_key: &'static str,
    label: &'static str,
    interval_secs: u64,
    max_backoff: u64,
    on_change: &F,
) -> Option<u64>
where
    F: Fn(i64) -> Fut + Send + Sync,
    Fut: Future<Output = bool> + Send,
{
    match outcome {
        Ok(None) => {
            if !state.missing_warned {
                state.missing_warned = true;
                tracing::warn!(
                    label,
                    key = version_key,
                    "Config watch version row is missing; cache stays until the row exists"
                );
            }
            None
        }
        Ok(Some(version)) => {
            let appeared_after_missing =
                state.last_seen.is_none() && (state.missing_warned || state.initial_fetch_failed);
            if should_reload(state.last_seen, version) || appeared_after_missing {
                tracing::info!(
                    label,
                    old_version = state.last_seen,
                    new_version = version,
                    "Config version changed; reloading local cache"
                );
                if on_change(version).await {
                    state.missing_warned = false;
                    state.initial_fetch_failed = false;
                    state.consecutive_failures = 0;
                    state.last_seen = Some(version);
                    Some(interval_secs)
                } else {
                    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                    let backoff_secs = (interval_secs
                        * (1u64 << state.consecutive_failures.min(6)))
                    .min(max_backoff);
                    tracing::warn!(
                        label,
                        version,
                        consecutive_failures = state.consecutive_failures,
                        next_retry_secs = backoff_secs,
                        "Config watch reload callback failed; keeping version cursor and scheduling retry"
                    );
                    Some(backoff_secs)
                }
            } else {
                state.missing_warned = false;
                state.initial_fetch_failed = false;
                state.consecutive_failures = 0;
                if state.last_seen.is_none() {
                    state.last_seen = Some(version);
                    tracing::info!(label, version, "Config watch aligned to current version");
                }
                Some(interval_secs)
            }
        }
        Err(error) => {
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            let backoff_secs =
                (interval_secs * (1u64 << state.consecutive_failures.min(6))).min(max_backoff);
            tracing::error!(
                label,
                error = %error,
                consecutive_failures = state.consecutive_failures,
                next_retry_secs = backoff_secs,
                "Config watch version check failed; keeping previous cache"
            );
            Some(backoff_secs)
        }
    }
}

async fn run_config_watch_fallible<F, Fut>(
    pool: PgPool,
    listen_database: DatabaseConfig,
    cfg: ConfigWatchConfig,
    version_key: &'static str,
    label: &'static str,
    on_change: F,
) where
    F: Fn(i64) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    let interval_secs = cfg.interval_secs.max(1);
    let max_backoff = cfg.max_backoff_secs.max(interval_secs);
    let mut state =
        initial_config_version(&pool, version_key, label, interval_secs, cfg.listen_notify).await;

    let (notify_tx, mut notify_rx) = tokio::sync::mpsc::channel::<()>(8);
    let mut listen_active = cfg.listen_notify;
    if listen_active {
        let channel = cfg.notify_channel.clone();
        let listen_label = label;
        tokio::spawn(async move {
            run_listen_notify_loop(listen_database, channel, listen_label, notify_tx).await;
        });
    }

    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 第一次 tick 立刻完成，避免启动后再空等一个间隔才开始轮询。
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            maybe = notify_rx.recv(), if listen_active => {
                if maybe.is_none() {
                    listen_active = false;
                    tracing::warn!(label, "Config watch notify channel closed; continuing with poll only");
                }
            }
        }

        let outcome = fetch_config_version(&pool, version_key)
            .await
            .map_err(|err| err.to_string());
        if let Some(next_secs) = apply_poll_outcome(
            &mut state,
            outcome,
            version_key,
            label,
            interval_secs,
            max_backoff,
            &on_change,
        )
        .await
        {
            ticker = tokio::time::interval(Duration::from_secs(next_secs));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
        }
    }
}

async fn run_listen_notify_loop(
    listen_database: DatabaseConfig,
    channel: String,
    label: &'static str,
    notify_tx: tokio::sync::mpsc::Sender<()>,
) {
    let mut backoff_secs = 1u64;
    loop {
        match connect_listener(&listen_database, None).await {
            Ok(mut listener) => {
                if let Err(error) = listener.listen(&channel).await {
                    tracing::error!(label, error = %error, channel = %channel, "LISTEN failed");
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(60);
                    continue;
                }
                tracing::info!(label, channel = %channel, "Listening for config change notifications");
                backoff_secs = 1;
                let _ = notify_tx.try_send(());
                loop {
                    match listener.recv().await {
                        Ok(_notification) => {
                            let _ = notify_tx.try_send(());
                        }
                        Err(error) => {
                            tracing::warn!(label, error = %error, "PgListener recv error; reconnecting");
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::error!(label, error = %error, "PgListener connect failed; retrying");
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(60);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_seen_version_does_not_reload() {
        assert!(!should_reload(None, 1));
        assert!(!should_reload(None, 7));
    }

    #[test]
    fn unchanged_version_does_not_reload() {
        assert!(!should_reload(Some(3), 3));
    }

    #[test]
    fn changed_version_reloads() {
        assert!(should_reload(Some(3), 4));
        assert!(should_reload(Some(4), 3));
    }

    #[test]
    fn default_watch_config_is_valid_and_listens() {
        let cfg = ConfigWatchConfig::default();
        cfg.validate().expect("default config");
        assert!(cfg.listen_notify);
        assert_eq!(cfg.notify_channel, CONFIG_CHANGED_CHANNEL);
        assert_eq!(cfg.interval_secs, 5);
    }

    #[test]
    fn empty_channel_is_rejected() {
        let cfg = ConfigWatchConfig {
            notify_channel: "  ".to_string(),
            ..ConfigWatchConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[tokio::test]
    async fn fallible_poll_retries_without_advancing_cursor_until_success() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut state = WatchLoopState {
            last_seen: Some(1),
            missing_warned: false,
            initial_fetch_failed: false,
            consecutive_failures: 0,
        };
        let seen_versions = Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
        let attempts = Arc::new(AtomicUsize::new(0));

        let on_change = {
            let seen_versions = Arc::clone(&seen_versions);
            let attempts = Arc::clone(&attempts);
            move |version: i64| {
                let seen_versions = Arc::clone(&seen_versions);
                let attempts = Arc::clone(&attempts);
                async move {
                    seen_versions.lock().expect("lock").push(version);
                    let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    n >= 3
                }
            }
        };

        let next1 =
            apply_poll_outcome(&mut state, Ok(Some(2)), "k", "test", 5, 60, &on_change).await;
        assert_eq!(next1, Some(10));
        assert_eq!(state.last_seen, Some(1));
        assert_eq!(state.consecutive_failures, 1);

        let next2 =
            apply_poll_outcome(&mut state, Ok(Some(2)), "k", "test", 5, 60, &on_change).await;
        assert_eq!(next2, Some(20));
        assert_eq!(state.last_seen, Some(1));
        assert_eq!(state.consecutive_failures, 2);

        let next3 =
            apply_poll_outcome(&mut state, Ok(Some(2)), "k", "test", 5, 60, &on_change).await;
        assert_eq!(next3, Some(5));
        assert_eq!(state.last_seen, Some(2));
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(*seen_versions.lock().expect("lock"), vec![2, 2, 2]);
    }

    #[tokio::test]
    async fn initial_fetch_failure_triggers_reload_on_first_recovered_version() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicI64, Ordering};

        let mut state = WatchLoopState {
            last_seen: None,
            missing_warned: false,
            initial_fetch_failed: true,
            consecutive_failures: 0,
        };
        let reloaded = Arc::new(AtomicI64::new(0));
        let on_change_fail = |v: i64| async move {
            let _ = v;
            false
        };
        let next_retry =
            apply_poll_outcome(&mut state, Ok(Some(7)), "k", "test", 5, 60, &on_change_fail).await;
        assert_eq!(next_retry, Some(10));
        assert_eq!(state.last_seen, None);
        assert!(state.initial_fetch_failed);

        let on_change_ok = {
            let reloaded = Arc::clone(&reloaded);
            move |v: i64| {
                let reloaded = Arc::clone(&reloaded);
                async move {
                    reloaded.store(v, Ordering::SeqCst);
                    true
                }
            }
        };
        let next_ok =
            apply_poll_outcome(&mut state, Ok(Some(7)), "k", "test", 5, 60, &on_change_ok).await;
        assert_eq!(next_ok, Some(5));
        assert_eq!(state.last_seen, Some(7));
        assert!(!state.initial_fetch_failed);
        assert_eq!(reloaded.load(Ordering::SeqCst), 7);
    }
}
