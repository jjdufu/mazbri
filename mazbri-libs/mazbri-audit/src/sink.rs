//! 审计记录写入：有界队列 + 单写线程批量落库 + 重试 + 本地 JSONL 兜底 + 停机排空。

use crate::record::AuditRecord;
use mazbri_core::metrics::{MetricsBuilder, REGISTRY, register_collector_once};
use prometheus::{CounterVec, IntGauge};
use sqlx::{Postgres, QueryBuilder};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// 兜底后台 OS 写线程有界队列容量。
const FALLBACK_CHANNEL_CAPACITY: usize = 256;
/// 单个兜底 JSONL 文件默认体积上限（64 MiB），防止数据库长时间故障打满磁盘。
pub const DEFAULT_FALLBACK_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

fn is_admin_users_fk_constraint(constraint: &str) -> bool {
    let lower = constraint.to_ascii_lowercase();
    lower.contains("user_id") || lower.contains("admin_users")
}

pub static AUDIT_QUEUE_DEPTH: LazyLock<IntGauge> = LazyLock::new(|| {
    MetricsBuilder::new().gauge("audit_queue_depth", "Pending mgmt audit records in queue")
});

/// stage: `batch|sync`
pub static AUDIT_WRITE_FAILED_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "audit_write_failed_total",
        "Failed mgmt audit database write attempts",
        &["stage"],
    )
});

/// reason: `queue_full|queue_closed|db_error`
pub static AUDIT_FALLBACK_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "audit_fallback_total",
        "Mgmt audit records written to the local fallback file",
        &["reason"],
    )
});

/// # Errors
///
/// 指标注册失败时返回错误。
pub fn register_audit_metrics() -> Result<(), prometheus::Error> {
    register_collector_once(&REGISTRY, Box::new(AUDIT_QUEUE_DEPTH.clone()))?;
    register_collector_once(&REGISTRY, Box::new(AUDIT_WRITE_FAILED_TOTAL.clone()))?;
    register_collector_once(&REGISTRY, Box::new(AUDIT_FALLBACK_TOTAL.clone()))?;
    Ok(())
}

/// 落库错误分类。
#[derive(Debug)]
pub enum StoreError {
    /// 外键冲突（操作人账号已被删除）：清空 `user_id` 后可重试。
    ForeignKey,
    Other(String),
}

type StoreFuture<'a> = Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send + 'a>>;
type MissingUsersFuture<'a> = Pin<
    Box<dyn Future<Output = Result<std::collections::HashSet<uuid::Uuid>, StoreError>> + Send + 'a>,
>;

/// 审计存储抽象（生产为 Postgres，测试可替换为内存实现）。
pub trait AuditStore: Send + Sync + 'static {
    fn insert_batch<'a>(&'a self, records: &'a [AuditRecord]) -> StoreFuture<'a>;

    /// 返回 `user_ids` 中在 `admin_users` 表里已不存在的 UUID 集合。
    fn filter_missing_users<'a>(&'a self, user_ids: &'a [uuid::Uuid]) -> MissingUsersFuture<'a> {
        let all: std::collections::HashSet<uuid::Uuid> = user_ids.iter().copied().collect();
        Box::pin(async move { Ok(all) })
    }
}

/// `mazbri_admin.audit_logs` 存储。
pub struct PgAuditStore {
    db: Arc<sqlx::PgPool>,
}

impl PgAuditStore {
    #[must_use]
    pub fn new(db: Arc<sqlx::PgPool>) -> Self {
        Self { db }
    }
}

impl AuditStore for PgAuditStore {
    fn insert_batch<'a>(&'a self, records: &'a [AuditRecord]) -> StoreFuture<'a> {
        Box::pin(async move {
            if records.is_empty() {
                return Ok(());
            }
            let mut builder: QueryBuilder<Postgres> = QueryBuilder::new(
                "INSERT INTO audit_logs (created_at, user_id, actor_type, actor_username, \
                 actor_role, action, resource_type, resource_id, details, status, error_message, \
                 failure_reason, ip_address, user_agent, old_value, new_value, request_id, \
                 method, path, status_code, duration_ms, request_summary, service) ",
            );
            builder.push_values(records, |mut row, record| {
                row.push_bind(record.created_at)
                    .push_bind(record.user_id)
                    .push_bind(&record.actor_type)
                    .push_bind(&record.actor_username)
                    .push_bind(&record.actor_role)
                    .push_bind(&record.action)
                    .push_bind(&record.resource_type)
                    .push_bind(&record.resource_id)
                    .push_bind(&record.details)
                    .push_bind(record.status.as_str())
                    .push_bind(&record.error_message)
                    .push_bind(&record.failure_reason)
                    .push_bind(&record.ip_address)
                    .push_bind(&record.user_agent)
                    .push_bind(&record.old_value)
                    .push_bind(&record.new_value)
                    .push_bind(&record.request_id)
                    .push_bind(&record.method)
                    .push_bind(&record.path)
                    .push_bind(record.status_code)
                    .push_bind(record.duration_ms)
                    .push_bind(&record.request_summary)
                    .push_bind(&record.service);
            });
            builder
                .build()
                .execute(&*self.db)
                .await
                .map(|_| ())
                .map_err(|error| match &error {
                    sqlx::Error::Database(db)
                        if db.code().as_deref() == Some("23503")
                            && db.constraint().is_some_and(is_admin_users_fk_constraint) =>
                    {
                        StoreError::ForeignKey
                    }
                    _ => StoreError::Other(error.to_string()),
                })
        })
    }

    fn filter_missing_users<'a>(&'a self, user_ids: &'a [uuid::Uuid]) -> MissingUsersFuture<'a> {
        Box::pin(async move {
            if user_ids.is_empty() {
                return Ok(std::collections::HashSet::new());
            }
            let existing: Vec<uuid::Uuid> =
                sqlx::query_scalar("SELECT id FROM admin_users WHERE id = ANY($1)")
                    .bind(user_ids)
                    .fetch_all(&*self.db)
                    .await
                    .map_err(|error| StoreError::Other(error.to_string()))?;
            let existing_set: std::collections::HashSet<uuid::Uuid> =
                existing.into_iter().collect();
            Ok(user_ids
                .iter()
                .copied()
                .filter(|id| !existing_set.contains(id))
                .collect())
        })
    }
}

enum FallbackCommand {
    Write {
        records: Vec<AuditRecord>,
        reason: String,
    },
    Flush(std::sync::mpsc::SyncSender<()>),
}

fn log_fallback_records_to_tracing(records: &[AuditRecord], reason: &str, error: &str) {
    for record in records {
        let line = serde_json::to_string(record).unwrap_or_default();
        tracing::error!(
            target: "audit",
            error = %error,
            reason,
            record = %line,
            "审计兜底文件写入失败，记录输出到日志"
        );
    }
}

fn append_records_to_file(
    path: &Path,
    records: &[AuditRecord],
    max_file_bytes: u64,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut open_options = std::fs::OpenOptions::new();
    open_options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_options.mode(0o600);
    }
    let mut file = open_options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    let mut buffer = Vec::new();
    for record in records {
        serde_json::to_writer(&mut buffer, record).map_err(std::io::Error::other)?;
        buffer.push(b'\n');
    }
    let current_len = file.metadata()?.len();
    let incoming_len = u64::try_from(buffer.len()).unwrap_or(u64::MAX);
    if current_len.saturating_add(incoming_len) > max_file_bytes {
        return Err(std::io::Error::other(format!(
            "fallback file size cap exceeded ({current_len} + {incoming_len} > {max_file_bytes})"
        )));
    }
    file.write_all(&buffer)?;
    file.flush()
}

/// 本地 JSONL 兜底文件写入器（独立有界后台 OS 线程 + 单文件体积上限，不阻塞异步工作线程）。
pub struct FallbackWriter {
    tx: Option<std::sync::mpsc::SyncSender<FallbackCommand>>,
}

impl FallbackWriter {
    #[must_use]
    pub fn new(path: Option<PathBuf>) -> Self {
        Self::with_max_file_bytes(path, DEFAULT_FALLBACK_MAX_FILE_BYTES)
    }

    #[must_use]
    pub fn with_max_file_bytes(path: Option<PathBuf>, max_file_bytes: u64) -> Self {
        let Some(path) = path else {
            return Self { tx: None };
        };
        let (tx, rx) = std::sync::mpsc::sync_channel::<FallbackCommand>(FALLBACK_CHANNEL_CAPACITY);
        let spawn_res = std::thread::Builder::new()
            .name("mazbri-audit-fallback".to_string())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        FallbackCommand::Write { records, reason } => {
                            match append_records_to_file(&path, &records, max_file_bytes) {
                                Ok(()) => {
                                    tracing::warn!(
                                        target: "audit",
                                        count = records.len(),
                                        reason = %reason,
                                        "审计记录已写入兜底文件"
                                    );
                                }
                                Err(error) => {
                                    log_fallback_records_to_tracing(
                                        &records,
                                        &reason,
                                        &error.to_string(),
                                    );
                                }
                            }
                        }
                        FallbackCommand::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        match spawn_res {
            Ok(_) => Self { tx: Some(tx) },
            Err(error) => {
                tracing::error!(
                    target: "audit",
                    error = %error,
                    "启动审计兜底后台线程失败，将退化为错误日志输出"
                );
                Self { tx: None }
            }
        }
    }

    pub fn write(&self, records: &[AuditRecord], reason: &str) {
        AUDIT_FALLBACK_TOTAL
            .with_label_values(&[reason])
            .inc_by(f64::from(u32::try_from(records.len()).unwrap_or(u32::MAX)));
        let Some(ref tx) = self.tx else {
            log_fallback_records_to_tracing(records, reason, "fallback file not configured");
            return;
        };
        match tx.try_send(FallbackCommand::Write {
            records: records.to_vec(),
            reason: reason.to_string(),
        }) {
            Err(std::sync::mpsc::TrySendError::Full(FallbackCommand::Write {
                records,
                reason,
            })) => {
                log_fallback_records_to_tracing(&records, &reason, "fallback writer queue full");
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(FallbackCommand::Write {
                records,
                reason,
            })) => {
                log_fallback_records_to_tracing(&records, &reason, "fallback writer thread exited");
            }
            Ok(()) | Err(_) => {}
        }
    }

    /// 等待已提交到后台 OS 写线程的兜底批次全部落盘。
    pub fn flush(&self) {
        let Some(ref tx) = self.tx else {
            return;
        };
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        if tx.send(FallbackCommand::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

/// 写入参数。
#[derive(Debug, Clone)]
pub struct SinkOptions {
    pub queue_capacity: usize,
    pub batch_size: usize,
    pub flush_interval: Duration,
    pub retry_backoff: Duration,
    pub max_attempts: u32,
    pub sync_timeout: Duration,
}

impl Default for SinkOptions {
    fn default() -> Self {
        Self {
            queue_capacity: 10_000,
            batch_size: 100,
            flush_interval: Duration::from_millis(200),
            retry_backoff: Duration::from_millis(100),
            max_attempts: 3,
            sync_timeout: Duration::from_secs(2),
        }
    }
}

/// 审计写入端（可廉价克隆）。
#[derive(Clone)]
pub struct AuditSink {
    tx: mpsc::Sender<AuditRecord>,
    store: Arc<dyn AuditStore>,
    fallback: Arc<FallbackWriter>,
    options: Arc<SinkOptions>,
}

/// 写线程句柄：停机时关闭队列并等待排空。
pub struct AuditWriterHandle {
    shutdown: Option<oneshot::Sender<Duration>>,
    join: JoinHandle<()>,
    fallback: Arc<FallbackWriter>,
}

impl AuditWriterHandle {
    /// 关闭队列、写完已入队记录；超时前由写线程将未提交批次与通道残余刷入兜底文件。
    pub async fn shutdown(mut self, timeout: Duration) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(timeout);
        }
        let join_budget = timeout.saturating_add(Duration::from_millis(500));
        match tokio::time::timeout(join_budget, &mut self.join).await {
            Ok(Ok(())) => tracing::info!("审计写入队列已排空"),
            Ok(Err(error)) => tracing::error!(error = %error, "审计写线程异常退出"),
            Err(_) => {
                tracing::error!(
                    pending = AUDIT_QUEUE_DEPTH.get(),
                    "审计写入队列排空等待超时"
                );
                self.join.abort();
            }
        }
        let fallback = Arc::clone(&self.fallback);
        let _ = tokio::task::spawn_blocking(move || fallback.flush()).await;
    }
}

impl AuditSink {
    /// 启动单写线程（需在 tokio 运行时内调用）。
    #[must_use]
    pub fn start(
        store: Arc<dyn AuditStore>,
        fallback: Arc<FallbackWriter>,
        options: SinkOptions,
    ) -> (Self, AuditWriterHandle) {
        let (tx, rx) = mpsc::channel(options.queue_capacity.max(1));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let options = Arc::new(options);
        let writer = Writer {
            store: Arc::clone(&store),
            fallback: Arc::clone(&fallback),
            options: Arc::clone(&options),
        };
        let join = tokio::spawn(writer.run(rx, shutdown_rx));
        (
            Self {
                tx,
                store,
                fallback: Arc::clone(&fallback),
                options,
            },
            AuditWriterHandle {
                shutdown: Some(shutdown_tx),
                join,
                fallback,
            },
        )
    }

    /// 异步入队；队列满或已关闭时写兜底文件（不阻塞请求）。
    pub fn enqueue(&self, record: AuditRecord) {
        match self.tx.try_send(record) {
            Ok(()) => AUDIT_QUEUE_DEPTH.inc(),
            Err(mpsc::error::TrySendError::Full(record)) => {
                self.fallback.write(&[record], "queue_full");
            }
            Err(mpsc::error::TrySendError::Closed(record)) => {
                self.fallback.write(&[record], "queue_closed");
            }
        }
    }

    /// 关键事件同步落库；失败或超时写兜底文件。返回是否成功落库。
    pub async fn write_now(&self, record: AuditRecord) -> bool {
        let mut records = vec![record];
        let attempt = tokio::time::timeout(
            self.options.sync_timeout,
            insert_fixing_fk(self.store.as_ref(), &mut records),
        )
        .await;
        match attempt {
            Ok(Ok(())) => true,
            Ok(Err((_, error))) => {
                AUDIT_WRITE_FAILED_TOTAL.with_label_values(&["sync"]).inc();
                tracing::error!(target: "audit", error = %error, "关键审计记录同步落库失败");
                self.fallback.write(&records, "db_error");
                false
            }
            Err(_) => {
                AUDIT_WRITE_FAILED_TOTAL.with_label_values(&["sync"]).inc();
                tracing::error!(target: "audit", "关键审计记录同步落库超时");
                self.fallback.write(&records, "db_error");
                false
            }
        }
    }
}

/// 插入；外键冲突时先尝试过滤缺失管理员，若只写角色无权限查 `admin_users` 或仍有并发冲突，
/// 按二分法递归拆分批次，仅将冲突单条置 `user_id = None` 重插（保留其余记录 `user_id` 与 `actor_username`）。
/// 返回 `Err((committed, message))` 标明已成功落库的前缀条数，调用方重试前裁除前缀防重复写入。
async fn insert_fixing_fk(
    store: &dyn AuditStore,
    records: &mut [AuditRecord],
) -> Result<(), (usize, String)> {
    match store.insert_batch(records).await {
        Ok(()) => Ok(()),
        Err(StoreError::ForeignKey) => {
            let mut candidate_ids: Vec<uuid::Uuid> = Vec::new();
            for record in records.iter() {
                if let Some(uid) = record.user_id
                    && !candidate_ids.contains(&uid)
                {
                    candidate_ids.push(uid);
                }
            }
            if !candidate_ids.is_empty()
                && let Ok(missing) = store.filter_missing_users(&candidate_ids).await
                && !missing.is_empty()
            {
                for record in records.iter_mut() {
                    if record.user_id.is_some_and(|uid| missing.contains(&uid)) {
                        record.user_id = None;
                    }
                }
                match store.insert_batch(records).await {
                    Ok(()) => return Ok(()),
                    Err(StoreError::ForeignKey) => {}
                    Err(StoreError::Other(message)) => return Err((0, message)),
                }
            }
            insert_binary_split_fk(store, records).await
        }
        Err(StoreError::Other(message)) => Err((0, message)),
    }
}

type BoxedInsertFuture<'a> = Pin<Box<dyn Future<Output = Result<(), (usize, String)>> + Send + 'a>>;

fn insert_binary_split_fk<'a>(
    store: &'a dyn AuditStore,
    records: &'a mut [AuditRecord],
) -> BoxedInsertFuture<'a> {
    Box::pin(async move {
        if records.is_empty() {
            return Ok(());
        }
        if records.len() == 1 {
            records[0].user_id = None;
            return store
                .insert_batch(records)
                .await
                .map_err(|error| match error {
                    StoreError::ForeignKey => (0, "foreign key violation".to_string()),
                    StoreError::Other(message) => (0, message),
                });
        }
        let mid = records.len() / 2;
        let (left, right) = records.split_at_mut(mid);
        insert_half_fixing_fk(store, left).await?;
        insert_half_fixing_fk(store, right)
            .await
            .map_err(|(committed, msg)| (mid + committed, msg))
    })
}

fn insert_half_fixing_fk<'a>(
    store: &'a dyn AuditStore,
    records: &'a mut [AuditRecord],
) -> BoxedInsertFuture<'a> {
    Box::pin(async move {
        if records.is_empty() {
            return Ok(());
        }
        match store.insert_batch(records).await {
            Ok(()) => Ok(()),
            Err(StoreError::ForeignKey) => insert_binary_split_fk(store, records).await,
            Err(StoreError::Other(message)) => Err((0, message)),
        }
    })
}

struct Writer {
    store: Arc<dyn AuditStore>,
    fallback: Arc<FallbackWriter>,
    options: Arc<SinkOptions>,
}

impl Writer {
    async fn run(self, mut rx: mpsc::Receiver<AuditRecord>, shutdown: oneshot::Receiver<Duration>) {
        let mut shutdown = Some(shutdown);
        let mut shutdown_deadline: Option<tokio::time::Instant> = None;
        let mut batch = Vec::with_capacity(self.options.batch_size);
        loop {
            let first = if let Some(signal) = shutdown.as_mut() {
                tokio::select! {
                    biased;
                    res = signal => {
                        rx.close();
                        shutdown = None;
                        let drain_timeout = res.unwrap_or(Duration::ZERO);
                        shutdown_deadline = Some(tokio::time::Instant::now() + drain_timeout);
                        continue;
                    }
                    record = rx.recv() => record,
                }
            } else {
                rx.recv().await
            };
            let Some(first) = first else {
                break;
            };
            AUDIT_QUEUE_DEPTH.dec();
            batch.push(first);
            let collect_deadline = if let Some(dl) = shutdown_deadline {
                dl.min(tokio::time::Instant::now() + self.options.flush_interval)
            } else {
                tokio::time::Instant::now() + self.options.flush_interval
            };
            while batch.len() < self.options.batch_size {
                if shutdown_deadline.is_some() {
                    match rx.try_recv() {
                        Ok(record) => {
                            AUDIT_QUEUE_DEPTH.dec();
                            batch.push(record);
                        }
                        Err(_) => break,
                    }
                } else {
                    match tokio::time::timeout_at(collect_deadline, rx.recv()).await {
                        Ok(Some(record)) => {
                            AUDIT_QUEUE_DEPTH.dec();
                            batch.push(record);
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
            if self
                .flush(&mut batch, &mut shutdown, &mut shutdown_deadline, &mut rx)
                .await
            {
                self.spill_remaining_to_fallback(&mut batch, &mut rx);
                break;
            }
        }
    }

    fn spill_remaining_to_fallback(
        &self,
        batch: &mut Vec<AuditRecord>,
        rx: &mut mpsc::Receiver<AuditRecord>,
    ) {
        while let Ok(record) = rx.try_recv() {
            AUDIT_QUEUE_DEPTH.dec();
            batch.push(record);
        }
        if !batch.is_empty() {
            self.fallback.write(batch, "shutdown_timeout");
            batch.clear();
        }
    }

    /// 返回 `true` 表示停机截止时间已耗尽，调用方应将剩余记录刷入兜底文件后退出。
    async fn flush(
        &self,
        batch: &mut Vec<AuditRecord>,
        shutdown: &mut Option<oneshot::Receiver<Duration>>,
        shutdown_deadline: &mut Option<tokio::time::Instant>,
        rx: &mut mpsc::Receiver<AuditRecord>,
    ) -> bool {
        let mut backoff = self.options.retry_backoff;
        for attempt in 1..=self.options.max_attempts.max(1) {
            if let Some(dl) = *shutdown_deadline
                && tokio::time::Instant::now() >= dl
            {
                return true;
            }
            let write_outcome = {
                let fut = insert_fixing_fk(self.store.as_ref(), batch);
                tokio::pin!(fut);
                if let Some(dl) = *shutdown_deadline {
                    match tokio::time::timeout_at(dl, &mut fut).await {
                        Ok(res) => res,
                        Err(_) => return true,
                    }
                } else if let Some(sig) = shutdown.as_mut() {
                    tokio::select! {
                        res = &mut fut => res,
                        drain = sig => {
                            rx.close();
                            *shutdown = None;
                            let dl = tokio::time::Instant::now() + drain.unwrap_or(Duration::ZERO);
                            *shutdown_deadline = Some(dl);
                            match tokio::time::timeout_at(dl, &mut fut).await {
                                Ok(res) => res,
                                Err(_) => return true,
                            }
                        }
                    }
                } else {
                    fut.await
                }
            };
            match write_outcome {
                Ok(()) => {
                    batch.clear();
                    return false;
                }
                Err((committed, error)) => {
                    if committed > 0 {
                        let drain_end = committed.min(batch.len());
                        batch.drain(..drain_end);
                    }
                    AUDIT_WRITE_FAILED_TOTAL.with_label_values(&["batch"]).inc();
                    tracing::warn!(
                        target: "audit",
                        attempt,
                        count = batch.len(),
                        error = %error,
                        "审计批量落库失败"
                    );
                    if attempt < self.options.max_attempts {
                        if let Some(dl) = *shutdown_deadline {
                            if tokio::time::timeout_at(dl, tokio::time::sleep(backoff))
                                .await
                                .is_err()
                            {
                                return true;
                            }
                        } else if let Some(sig) = shutdown.as_mut() {
                            tokio::select! {
                                () = tokio::time::sleep(backoff) => {}
                                drain = sig => {
                                    rx.close();
                                    *shutdown = None;
                                    let dl = tokio::time::Instant::now() + drain.unwrap_or(Duration::ZERO);
                                    *shutdown_deadline = Some(dl);
                                    if tokio::time::Instant::now() >= dl {
                                        return true;
                                    }
                                }
                            }
                        } else {
                            tokio::time::sleep(backoff).await;
                        }
                        backoff = backoff.saturating_mul(4);
                    }
                }
            }
        }
        self.fallback.write(batch, "db_error");
        batch.clear();
        false
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::{AuditStore, MissingUsersFuture, StoreError, StoreFuture};
    use crate::record::AuditRecord;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    /// 内存存储：可配置前 N 次失败、外键冲突、已删管理员集合、只写权限或模拟写入延迟。
    #[derive(Default)]
    pub struct MemoryStore {
        pub rows: Mutex<Vec<AuditRecord>>,
        pub fail_times: AtomicU32,
        pub fk_times: AtomicU32,
        pub calls: AtomicU32,
        pub missing_users: Mutex<HashSet<uuid::Uuid>>,
        pub deny_user_lookup: std::sync::atomic::AtomicBool,
        pub write_delay: Mutex<Option<Duration>>,
    }

    impl MemoryStore {
        pub fn rows(&self) -> Vec<AuditRecord> {
            self.rows
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    /// 计数大于 0 时减一并返回 true。
    fn take_one(counter: &AtomicU32) -> bool {
        let mut current = counter.load(Ordering::SeqCst);
        while current > 0 {
            match counter.compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
        false
    }

    impl AuditStore for MemoryStore {
        fn insert_batch<'a>(&'a self, records: &'a [AuditRecord]) -> StoreFuture<'a> {
            Box::pin(async move {
                let delay = *self
                    .write_delay
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                self.calls.fetch_add(1, Ordering::SeqCst);
                let has_missing_fk = {
                    let missing = self
                        .missing_users
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    !missing.is_empty()
                        && records
                            .iter()
                            .any(|r| r.user_id.is_some_and(|uid| missing.contains(&uid)))
                };
                if has_missing_fk || take_one(&self.fk_times) {
                    return Err(StoreError::ForeignKey);
                }
                if take_one(&self.fail_times) {
                    return Err(StoreError::Other("simulated failure".into()));
                }
                self.rows
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(records);
                Ok(())
            })
        }

        fn filter_missing_users<'a>(
            &'a self,
            user_ids: &'a [uuid::Uuid],
        ) -> MissingUsersFuture<'a> {
            if self.deny_user_lookup.load(Ordering::SeqCst) {
                return Box::pin(async {
                    Err(StoreError::Other(
                        "permission denied for table admin_users".to_string(),
                    ))
                });
            }
            let missing = self
                .missing_users
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let result: HashSet<uuid::Uuid> = if missing.is_empty() {
                user_ids.iter().copied().collect()
            } else {
                user_ids
                    .iter()
                    .copied()
                    .filter(|uid| missing.contains(uid))
                    .collect()
            };
            Box::pin(async move { Ok(result) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::MemoryStore;
    use super::{AuditSink, FallbackWriter, SinkOptions};
    use crate::record::{ActorType, AuditRecord};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn record() -> AuditRecord {
        let mut record = AuditRecord::new(
            crate::record::SERVICE_MGMT,
            &ActorType::Admin,
            "user.update",
        );
        record.user_id = Some(uuid::Uuid::new_v4());
        record.resource_type = Some("system".to_string());
        record
    }

    fn options() -> SinkOptions {
        SinkOptions {
            queue_capacity: 4,
            batch_size: 3,
            flush_interval: Duration::from_millis(20),
            retry_backoff: Duration::from_millis(1),
            max_attempts: 3,
            sync_timeout: Duration::from_secs(1),
        }
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mazbri-audit-{name}-{}.jsonl",
            uuid::Uuid::new_v4()
        ))
    }

    fn read_lines(path: &std::path::Path) -> Vec<AuditRecord> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn batches_and_drains_on_shutdown() {
        let store = Arc::new(MemoryStore::default());
        let (sink, handle) = AuditSink::start(
            store.clone(),
            Arc::new(FallbackWriter::new(None)),
            options(),
        );
        for _ in 0..4 {
            sink.enqueue(record());
        }
        handle.shutdown(Duration::from_secs(2)).await;
        assert_eq!(store.rows().len(), 4);
        // 关闭后入队的记录走兜底而不是丢失。
        let path = temp_file("closed");
        let late = AuditSink {
            fallback: Arc::new(FallbackWriter::new(Some(path.clone()))),
            ..sink
        };
        late.enqueue(record());
        late.fallback.flush();
        assert_eq!(read_lines(&path).len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn retries_transient_failures() {
        let store = Arc::new(MemoryStore::default());
        store.fail_times.store(2, Ordering::SeqCst);
        let (sink, handle) = AuditSink::start(
            store.clone(),
            Arc::new(FallbackWriter::new(None)),
            options(),
        );
        sink.enqueue(record());
        handle.shutdown(Duration::from_secs(2)).await;
        assert_eq!(store.rows().len(), 1);
        assert_eq!(store.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn persistent_failure_goes_to_fallback_file() {
        let store = Arc::new(MemoryStore::default());
        store.fail_times.store(100, Ordering::SeqCst);
        let path = temp_file("dbdown");
        let (sink, handle) = AuditSink::start(
            store.clone(),
            Arc::new(FallbackWriter::new(Some(path.clone()))),
            options(),
        );
        sink.enqueue(record());
        sink.enqueue(record());
        handle.shutdown(Duration::from_secs(2)).await;
        assert!(store.rows().is_empty());
        assert_eq!(read_lines(&path).len(), 2);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn full_queue_spills_to_fallback() {
        let store = Arc::new(MemoryStore::default());
        let path = temp_file("full");
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sink = AuditSink {
            tx,
            store: store.clone(),
            fallback: Arc::new(FallbackWriter::new(Some(path.clone()))),
            options: Arc::new(options()),
        };
        sink.enqueue(record());
        sink.enqueue(record());
        sink.fallback.flush();
        assert_eq!(read_lines(&path).len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn sync_write_clears_user_on_fk_violation() {
        let store = Arc::new(MemoryStore::default());
        store.fk_times.store(1, Ordering::SeqCst);
        let (sink, handle) = AuditSink::start(
            store.clone(),
            Arc::new(FallbackWriter::new(None)),
            options(),
        );
        let mut rec = record();
        rec.actor_username = Some("deleted-admin".into());
        assert!(sink.write_now(rec).await);
        let rows = store.rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].user_id.is_none());
        assert_eq!(rows[0].actor_username.as_deref(), Some("deleted-admin"));
        handle.shutdown(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn sync_write_failure_falls_back() {
        let store = Arc::new(MemoryStore::default());
        store.fail_times.store(5, Ordering::SeqCst);
        let path = temp_file("sync");
        let (sink, handle) = AuditSink::start(
            store.clone(),
            Arc::new(FallbackWriter::new(Some(path.clone()))),
            options(),
        );
        assert!(!sink.write_now(record()).await);
        sink.fallback.flush();
        assert_eq!(read_lines(&path).len(), 1);
        handle.shutdown(Duration::from_secs(1)).await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn mixed_batch_fk_conflict_only_clears_deleted_admin_user_id() {
        let store = Arc::new(MemoryStore::default());
        let deleted_admin = uuid::Uuid::new_v4();
        let active_admin_1 = uuid::Uuid::new_v4();
        let active_admin_2 = uuid::Uuid::new_v4();
        store.missing_users.lock().unwrap().insert(deleted_admin);
        let (sink, handle) = AuditSink::start(
            store.clone(),
            Arc::new(FallbackWriter::new(None)),
            options(),
        );
        for (uid, name) in [
            (deleted_admin, "gone"),
            (active_admin_1, "alice"),
            (active_admin_2, "bob"),
        ] {
            let mut rec = record();
            rec.user_id = Some(uid);
            rec.actor_username = Some(name.into());
            sink.enqueue(rec);
        }
        handle.shutdown(Duration::from_secs(2)).await;
        let rows = store.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].user_id, None);
        assert_eq!(rows[0].actor_username.as_deref(), Some("gone"));
        assert_eq!(rows[1].user_id, Some(active_admin_1));
        assert_eq!(rows[2].user_id, Some(active_admin_2));
    }

    #[tokio::test]
    async fn write_only_role_binary_splits_batch_and_preserves_other_user_ids() {
        let store = Arc::new(MemoryStore::default());
        store.deny_user_lookup.store(true, Ordering::SeqCst);
        let deleted_admin = uuid::Uuid::new_v4();
        let active_1 = uuid::Uuid::new_v4();
        let active_2 = uuid::Uuid::new_v4();
        let active_3 = uuid::Uuid::new_v4();
        store.missing_users.lock().unwrap().insert(deleted_admin);
        let opts = SinkOptions {
            batch_size: 4,
            ..options()
        };
        let (sink, handle) =
            AuditSink::start(store.clone(), Arc::new(FallbackWriter::new(None)), opts);
        for (uid, name) in [
            (active_1, "alice"),
            (deleted_admin, "gone"),
            (active_2, "bob"),
            (active_3, "carol"),
        ] {
            let mut rec = record();
            rec.user_id = Some(uid);
            rec.actor_username = Some(name.into());
            sink.enqueue(rec);
        }
        handle.shutdown(Duration::from_secs(2)).await;
        let rows = store.rows();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].user_id, Some(active_1));
        assert_eq!(rows[1].user_id, None);
        assert_eq!(rows[1].actor_username.as_deref(), Some("gone"));
        assert_eq!(rows[2].user_id, Some(active_2));
        assert_eq!(rows[3].user_id, Some(active_3));
    }

    #[test]
    fn fallback_writer_respects_max_file_size_cap() {
        let path = temp_file("cap");
        let writer = FallbackWriter::with_max_file_bytes(Some(path.clone()), 1024);
        for _ in 0..10 {
            writer.write(&[record()], "db_error");
        }
        writer.flush();
        let len = std::fs::metadata(&path).expect("meta").len();
        assert!(len <= 1024, "fallback file exceeded cap: {len}");
        assert!(!read_lines(&path).is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn shutdown_timeout_spills_pending_records_to_0600_fallback() {
        let store = Arc::new(MemoryStore::default());
        *store.write_delay.lock().unwrap() = Some(Duration::from_secs(5));
        let path = temp_file("shutdown-spill");
        let opts = SinkOptions {
            queue_capacity: 16,
            batch_size: 2,
            flush_interval: Duration::from_millis(5),
            retry_backoff: Duration::from_millis(50),
            max_attempts: 3,
            sync_timeout: Duration::from_secs(1),
        };
        let (sink, handle) = AuditSink::start(
            store.clone(),
            Arc::new(FallbackWriter::new(Some(path.clone()))),
            opts,
        );
        for _ in 0..5 {
            sink.enqueue(record());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle.shutdown(Duration::from_millis(60)).await;
        let spilled = read_lines(&path);
        assert_eq!(spilled.len(), 5);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn shutdown_during_inflight_insert_awaits_same_future_without_duplicate_rows() {
        let store = Arc::new(MemoryStore::default());
        *store.write_delay.lock().unwrap() = Some(Duration::from_millis(80));
        let opts = SinkOptions {
            queue_capacity: 16,
            batch_size: 2,
            flush_interval: Duration::from_millis(5),
            retry_backoff: Duration::from_millis(20),
            max_attempts: 3,
            sync_timeout: Duration::from_secs(1),
        };
        let (sink, handle) =
            AuditSink::start(store.clone(), Arc::new(FallbackWriter::new(None)), opts);
        sink.enqueue(record());
        sink.enqueue(record());
        tokio::time::sleep(Duration::from_millis(25)).await;
        // Shutdown fires while insert_batch is in-flight; drain budget allows it to finish.
        handle.shutdown(Duration::from_secs(1)).await;
        assert_eq!(
            store.rows().len(),
            2,
            "in-flight insert must complete once without replay duplication"
        );
    }
}
