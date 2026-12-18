//! Shared PostgreSQL session-level advisory lock guard for analytics background runners.

use mazbri_core::sqlx::{self, PgConnection, PgPool, Postgres, pool::PoolConnection};

/// 持有 PostgreSQL 会话级咨询锁的单条连接。
///
/// - 正常结束调用 [`PgAdvisoryLockSession::release`] 解锁并归还连接；
/// - 未解锁即被丢弃（`?` 提前返回或 panic）时销毁物理连接，避免将仍持锁的连接归还连接池。
pub struct PgAdvisoryLockSession {
    conn: PoolConnection<Postgres>,
    lock_key: i64,
    label: &'static str,
    released: bool,
}

impl Drop for PgAdvisoryLockSession {
    fn drop(&mut self) {
        if !self.released {
            self.conn.close_on_drop();
        }
    }
}

impl PgAdvisoryLockSession {
    /// 从连接池获取一条连接并尝试非阻塞获取指定咨询锁；未抢到锁时立刻归还连接。
    ///
    /// # Errors
    ///
    /// 连接获取或 `pg_try_advisory_lock` 查询失败时返回错误。
    pub async fn try_acquire(
        pool: &PgPool,
        lock_key: i64,
        label: &'static str,
    ) -> Result<Option<Self>, sqlx::Error> {
        let conn = pool.acquire().await?;
        Self::try_acquire_conn(conn, lock_key, label).await
    }

    /// 在已有连接上尝试非阻塞获取指定咨询锁；未抢到锁时立刻释放连接。
    ///
    /// # Errors
    ///
    /// `pg_try_advisory_lock` 查询失败时返回错误。
    pub async fn try_acquire_conn(
        mut conn: PoolConnection<Postgres>,
        lock_key: i64,
        label: &'static str,
    ) -> Result<Option<Self>, sqlx::Error> {
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(lock_key)
            .fetch_one(&mut *conn)
            .await?;
        if !acquired {
            drop(conn);
            return Ok(None);
        }
        Ok(Some(Self {
            conn,
            lock_key,
            label,
            released: false,
        }))
    }

    /// 借用持锁连接执行同会话 SQL。
    pub fn conn_mut(&mut self) -> &mut PgConnection {
        &mut self.conn
    }

    /// 解锁并归还连接；解锁失败时关闭物理连接以确保锁被 PostgreSQL 回收。
    pub async fn release(mut self) {
        let unlocked: Result<bool, sqlx::Error> =
            sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
                .bind(self.lock_key)
                .fetch_one(&mut *self.conn)
                .await;
        match unlocked {
            Ok(true) => self.released = true,
            Ok(false) => {
                tracing::warn!(
                    lock = self.label,
                    "PG 咨询锁已不在本会话持有，关闭连接"
                );
            }
            Err(error) => {
                tracing::warn!(
                    lock = self.label,
                    %error,
                    "释放 PG 咨询锁失败，关闭连接"
                );
            }
        }
    }
}
